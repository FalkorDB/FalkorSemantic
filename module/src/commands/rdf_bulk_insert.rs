//! `RDF.BULK_INSERT` Command Implementation
//!
//! Bulk inserts RDF data from files with streaming, batch processing,
//! progress reporting, and partial failure recovery.
//!
//! ## Security
//!
//! File paths are validated to prevent path traversal attacks:
//! - Paths are canonicalized to resolve symlinks and relative components
//! - Require an allowed directory configured by `RDF_BULK_INSERT_ALLOWED_DIR` env var
//! - Paths containing `..` are rejected before canonicalization for defense in depth

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use valkey_module::{Context, ValkeyError, ValkeyResult, ValkeyString, ValkeyValue};

use falkorsemantic_mapper::Mapper;
use falkorsemantic_parser::formats::{NQuadsReader, NTriplesReader};
use falkorsemantic_parser::TurtleParser;

use super::rdf_insert::{
    blank_node_scope, map_quads, parse_quads, RdfFormat, QUAD_BATCH_SEPARATOR,
};

/// Default batch size for processing
const DEFAULT_BATCH_SIZE: usize = 1000;

/// Environment variable for allowed directory restriction
const ALLOWED_DIR_ENV: &str = "RDF_BULK_INSERT_ALLOWED_DIR";

/// Resolve the import file inside the operator-configured directory.
fn validate_file_path(path: &str, allowed_dir: Option<&Path>) -> Result<PathBuf, String> {
    let allowed_dir = allowed_dir
        .filter(|directory| !directory.as_os_str().is_empty())
        .ok_or_else(|| format!("RDF.BULK_INSERT requires {ALLOWED_DIR_ENV} to be configured"))?;
    let allowed_path = allowed_dir
        .canonicalize()
        .map_err(|error| format!("Invalid {ALLOWED_DIR_ENV}: {error}"))?;
    if !allowed_path.is_dir() {
        return Err(format!("{ALLOWED_DIR_ENV} must refer to a directory"));
    }

    if path.contains("..") {
        return Err("Path traversal detected: '..' is not allowed in file paths".into());
    }
    let canonical = Path::new(path)
        .canonicalize()
        .ok()
        .filter(|resolved| resolved.starts_with(&allowed_path))
        .ok_or("File unavailable in the configured import directory")?;
    if !canonical.is_file() {
        return Err("Path is not a regular file".into());
    }
    Ok(canonical)
}

/// Progress reporting interval (number of triples)
const PROGRESS_INTERVAL: usize = 10000;

/// Bulk insert statistics
#[derive(Debug, Default)]
pub struct BulkInsertStats {
    /// Total triples parsed
    pub triples_parsed: usize,
    /// Total statements executed
    pub statements_executed: usize,
    /// Total errors encountered
    pub errors: usize,
    /// Number of batches processed
    pub batches_processed: usize,
    /// Triples that failed (for recovery)
    pub failed_triples: Vec<usize>,
    /// Error messages
    pub error_messages: Vec<String>,
    /// Last line before any uncommitted input (for streaming recovery)
    pub last_successful_line: usize,
}

impl BulkInsertStats {
    fn record_batch(&mut self, result: Result<usize, String>, size: usize, last_line: usize) {
        match result {
            Ok(executed) => {
                self.statements_executed += executed;
                self.batches_processed += 1;
                if self.errors == 0 {
                    self.last_successful_line = last_line;
                }
            }
            Err(error) => {
                self.errors += size;
                log::error!("Batch execution failed: {error}");
                self.error_messages.push(error);
            }
        }
    }

    fn reached_error_limit(&self, max_errors: usize) -> bool {
        self.errors > 0 && self.errors >= max_errors
    }
}

/// Progress callback type (for future use with async progress reporting)
#[allow(dead_code)]
pub type ProgressCallback = Box<dyn Fn(usize, usize) + Send>;

/// Bulk insert arguments
struct BulkInsertArgs<'a> {
    graph_key: &'a str,
    file_path: &'a str,
    format: Option<RdfFormat>,
    batch_size: usize,
    skip_lines: usize,
    max_errors: usize,
}

impl<'a> BulkInsertArgs<'a> {
    fn parse(args: &'a [ValkeyString]) -> Result<Self, ValkeyError> {
        // args[0] is the command name
        if args.len() < 3 {
            return Err(ValkeyError::WrongArity);
        }

        let graph_key = args[1]
            .try_as_str()
            .map_err(|_| ValkeyError::String("Invalid graph key".into()))?;
        let file_path = args[2]
            .try_as_str()
            .map_err(|_| ValkeyError::String("Invalid file path".into()))?;

        let mut format = None;
        let mut batch_size = DEFAULT_BATCH_SIZE;
        let mut skip_lines = 0;
        let mut max_errors = usize::MAX;
        let mut stop_on_error = false;

        // Parse optional arguments
        let mut i = 3;
        while i < args.len() {
            let arg = args[i]
                .try_as_str()
                .map_err(|_| ValkeyError::String("Invalid argument".into()))?;

            match arg.to_uppercase().as_str() {
                "FORMAT" => {
                    i += 1;
                    if i >= args.len() {
                        return Err(ValkeyError::String(
                            "FORMAT requires a value (turtle, ntriples, nquads, trig, jsonld)"
                                .into(),
                        ));
                    }
                    let fmt_str = args[i]
                        .try_as_str()
                        .map_err(|_| ValkeyError::String("Invalid format value".into()))?;
                    format = Some(RdfFormat::from_str(fmt_str).ok_or_else(|| {
                        ValkeyError::String(format!(
                            "Unknown format '{fmt_str}'. Use: turtle, ntriples, nquads, trig, jsonld"
                        ))
                    })?);
                }
                "BATCH" => {
                    i += 1;
                    if i >= args.len() {
                        return Err(ValkeyError::String("BATCH requires a size value".into()));
                    }
                    let size_str = args[i]
                        .try_as_str()
                        .map_err(|_| ValkeyError::String("Invalid batch size".into()))?;
                    batch_size = size_str.parse().map_err(|_| {
                        ValkeyError::String(format!("Invalid batch size: {size_str}"))
                    })?;
                    if batch_size == 0 {
                        return Err(ValkeyError::String("Batch size must be > 0".into()));
                    }
                }
                "SKIP" => {
                    i += 1;
                    if i >= args.len() {
                        return Err(ValkeyError::String("SKIP requires a line count".into()));
                    }
                    let skip_str = args[i]
                        .try_as_str()
                        .map_err(|_| ValkeyError::String("Invalid skip count".into()))?;
                    skip_lines = skip_str.parse().map_err(|_| {
                        ValkeyError::String(format!("Invalid skip count: {skip_str}"))
                    })?;
                }
                "MAXERRORS" => {
                    i += 1;
                    if i >= args.len() {
                        return Err(ValkeyError::String("MAXERRORS requires a count".into()));
                    }
                    let max_str = args[i]
                        .try_as_str()
                        .map_err(|_| ValkeyError::String("Invalid max errors".into()))?;
                    max_errors = max_str.parse().map_err(|_| {
                        ValkeyError::String(format!("Invalid max errors: {max_str}"))
                    })?;
                }
                "STOPONERROR" => {
                    stop_on_error = true;
                }
                _ => {
                    return Err(ValkeyError::String(format!("Unknown argument: {arg}")));
                }
            }
            i += 1;
        }

        Ok(BulkInsertArgs {
            graph_key,
            file_path,
            format,
            batch_size,
            skip_lines,
            max_errors: if stop_on_error { 1 } else { max_errors },
        })
    }
}

/// Detect format from file extension
fn detect_format_from_path(path: &Path) -> Option<RdfFormat> {
    path.extension()
        .and_then(|ext| ext.to_str())
        .and_then(|ext| match ext.to_lowercase().as_str() {
            "ttl" | "turtle" => Some(RdfFormat::Turtle),
            "nt" | "ntriples" => Some(RdfFormat::NTriples),
            "nq" | "nquads" => Some(RdfFormat::NQuads),
            "trig" => Some(RdfFormat::TriG),
            "jsonld" | "json" => Some(RdfFormat::JsonLd),
            _ => None,
        })
}

/// Stream and parse a line-based RDF file in batches
fn stream_lines<T, E: std::fmt::Display>(
    reader: BufReader<File>,
    skip_lines: usize,
    batch_size: usize,
    max_errors: usize,
    parse_line: impl Fn(&str) -> Result<Vec<T>, E>,
    mut process_batch: impl FnMut(&[T]) -> Result<usize, String>,
) -> Result<BulkInsertStats, String> {
    let mut stats = BulkInsertStats::default();
    let mut batch = Vec::with_capacity(batch_size);
    let mut batch_last_line = 0;

    for (index, line_result) in reader.lines().enumerate() {
        let line_number = index + 1;

        // Skip initial lines if requested (for recovery)
        if line_number <= skip_lines {
            stats.last_successful_line = line_number;
            continue;
        }

        let line = line_result.map_err(|e| format!("IO error at line {line_number}: {e}"))?;
        let trimmed = line.trim();

        // Skip empty lines and comments
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        // Parse the line
        match parse_line(trimmed) {
            Ok(triples) if !triples.is_empty() => {
                stats.triples_parsed += triples.len();
                batch.extend(triples);
                batch_last_line = line_number;

                if batch.len() >= batch_size {
                    stats.record_batch(process_batch(&batch), batch.len(), batch_last_line);
                    batch.clear();

                    if stats.triples_parsed.is_multiple_of(PROGRESS_INTERVAL) {
                        log::info!(
                            "Progress: {} triples parsed, {} executed, {} errors",
                            stats.triples_parsed,
                            stats.statements_executed,
                            stats.errors
                        );
                    }
                }
            }
            Ok(_) => {}
            Err(e) => {
                let error = format!("Parse error at line {line_number}: {e}");
                log::error!("{error}");
                stats.errors += 1;
                stats.failed_triples.push(line_number);
                stats.error_messages.push(error);
            }
        }

        if stats.reached_error_limit(max_errors) {
            break;
        }
    }

    // Any buffered triples precede the line that triggered a parse error.
    if !batch.is_empty() {
        stats.record_batch(process_batch(&batch), batch.len(), batch_last_line);
    }

    Ok(stats)
}

fn execute_batch(
    ctx: &Context,
    graph_key: &str,
    statements: Vec<String>,
    separator: &str,
) -> Result<usize, String> {
    if statements.is_empty() {
        return Ok(0);
    }
    let combined = statements.join(separator);
    super::utils::call(ctx, "GRAPH.QUERY", &[graph_key, combined.as_str()])
        .map(|_| statements.len())
        .map_err(|e| format!("GRAPH.QUERY failed: {e}"))
}

fn write_chunks<T>(
    items: &[T],
    batch_size: usize,
    max_errors: usize,
    mut write_batch: impl FnMut(&[T]) -> Result<usize, String>,
) -> BulkInsertStats {
    let mut stats = BulkInsertStats {
        triples_parsed: items.len(),
        ..Default::default()
    };

    // Process in batches
    for chunk in items.chunks(batch_size) {
        stats.record_batch(write_batch(chunk), chunk.len(), 0);
        if stats.reached_error_limit(max_errors) {
            break;
        }

        // Progress reporting
        if stats.statements_executed.is_multiple_of(PROGRESS_INTERVAL) {
            log::info!(
                "Progress: {} statements executed, {} errors",
                stats.statements_executed,
                stats.errors
            );
        }
    }

    stats
}

/// `RDF.BULK_INSERT` command handler
///
/// Syntax: `RDF.BULK_INSERT` <`graph_key`> <`file_path`> [FORMAT turtle|ntriples|nquads|trig|jsonld]
///         [BATCH size] [SKIP lines] [MAXERRORS count] [STOPONERROR]
///
/// Arguments:
/// - `graph_key`: The `FalkorDB` graph name to insert into
/// - `file_path`: Path to the RDF file to load
/// - FORMAT: Optional format specifier (auto-detected from extension if not provided)
/// - BATCH: Batch size for processing (default: 1000)
/// - SKIP: Number of lines to skip (for recovery from partial failures)
/// - MAXERRORS: Maximum errors before stopping (default: unlimited)
/// - STOPONERROR: Stop on first error instead of continuing
///
/// Returns: Array with [`triples_parsed`, `statements_executed`, errors, `batches_processed`, `last_line`]
pub fn rdf_bulk_insert(ctx: &Context, args: Vec<ValkeyString>) -> ValkeyResult {
    let parsed_args = BulkInsertArgs::parse(&args)?;
    super::utils::validate_graph_key(parsed_args.graph_key)?;
    // GRAPH.QUERY authorizes the dataset key, not the Cypher text.
    super::utils::check_command_permissions(ctx, "GRAPH.QUERY", &[parsed_args.graph_key, ""])?;

    log::info!(
        "RDF.BULK_INSERT graph={} file={} batch_size={} skip={}",
        parsed_args.graph_key,
        parsed_args.file_path,
        parsed_args.batch_size,
        parsed_args.skip_lines
    );

    let allowed_dir = std::env::var_os(ALLOWED_DIR_ENV);
    let validated_path =
        validate_file_path(parsed_args.file_path, allowed_dir.as_deref().map(Path::new))
            .map_err(ValkeyError::String)?;

    // Detect format from validated path
    let format = parsed_args
        .format
        .or_else(|| detect_format_from_path(&validated_path))
        .unwrap_or(RdfFormat::NTriples);

    log::info!("Using format: {format:?}");

    let graph_key = parsed_args.graph_key;
    let mapper = Mapper::new();
    let write_triples = |triples: &[_]| {
        let statements = mapper
            .map_triples(triples)
            .map_err(|e| format!("Mapping error: {e}"))?;
        execute_batch(ctx, graph_key, statements, "\n")
    };
    let write_quads = |quads: &[_]| {
        let statements = map_quads(&mapper, quads).map_err(|e| format!("Mapping error: {e}"))?;
        execute_batch(ctx, graph_key, statements, QUAD_BATCH_SEPARATOR)
    };

    // Process based on format
    let stats = match format {
        RdfFormat::NTriples | RdfFormat::NQuads => {
            // Stream-based processing for line-based formats
            let file = File::open(&validated_path)
                .map_err(|e| ValkeyError::String(format!("Failed to open file: {e}")))?;
            let reader = BufReader::with_capacity(64 * 1024, file);

            if format == RdfFormat::NQuads {
                let parser = NQuadsReader::new()
                    .with_blank_node_prefix(blank_node_scope().map_err(ValkeyError::String)?);
                stream_lines(
                    reader,
                    parsed_args.skip_lines,
                    parsed_args.batch_size,
                    parsed_args.max_errors,
                    |line| parser.parse_all_str(line),
                    write_quads,
                )
            } else {
                let parser = NTriplesReader::new();
                stream_lines(
                    reader,
                    parsed_args.skip_lines,
                    parsed_args.batch_size,
                    parsed_args.max_errors,
                    |line| parser.parse_all_str(line),
                    write_triples,
                )
            }
            .map_err(ValkeyError::String)?
        }
        RdfFormat::Turtle | RdfFormat::TriG => {
            if format == RdfFormat::TriG && parsed_args.skip_lines > 0 {
                return Err(ValkeyError::Str("SKIP is not supported for TriG"));
            }
            let content = std::fs::read_to_string(&validated_path)
                .map_err(|e| ValkeyError::String(format!("Failed to read file: {e}")))?;
            let batch_size = parsed_args.batch_size;
            let max_errors = parsed_args.max_errors;
            if format == RdfFormat::TriG {
                let scope = blank_node_scope().map_err(ValkeyError::String)?;
                let quads = parse_quads(&content, format, &scope)
                    .map_err(|e| ValkeyError::String(format!("Parse error: {e}")))?;
                write_chunks(&quads, batch_size, max_errors, write_quads)
            } else {
                let triples = TurtleParser::new()
                    .parse(&content)
                    .map_err(|e| ValkeyError::String(e.to_string()))?;
                write_chunks(&triples, batch_size, max_errors, write_triples)
            }
        }
        RdfFormat::JsonLd => {
            return Err(ValkeyError::Str("JSON-LD parsing not yet implemented"));
        }
    };

    log::info!(
        "Bulk insert complete: parsed={}, executed={}, errors={}, batches={}",
        stats.triples_parsed,
        stats.statements_executed,
        stats.errors,
        stats.batches_processed
    );

    // Return detailed statistics
    Ok(ValkeyValue::Array(vec![
        ValkeyValue::Integer(stats.triples_parsed as i64),
        ValkeyValue::Integer(stats.statements_executed as i64),
        ValkeyValue::Integer(stats.errors as i64),
        ValkeyValue::Integer(stats.batches_processed as i64),
        ValkeyValue::Integer(stats.last_successful_line as i64),
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream_ntriples(
        reader: BufReader<File>,
        skip_lines: usize,
        batch_size: usize,
        max_errors: usize,
        process_batch: impl FnMut(&[falkorsemantic_parser::rdf::Triple]) -> Result<usize, String>,
    ) -> Result<BulkInsertStats, String> {
        let parser = NTriplesReader::new();
        stream_lines(
            reader,
            skip_lines,
            batch_size,
            max_errors,
            |line| parser.parse_all_str(line),
            process_batch,
        )
    }
    use std::io::Write;
    use tempfile::{NamedTempFile, TempDir};

    #[test]
    fn test_detect_format_from_path() {
        assert_eq!(
            detect_format_from_path(Path::new("data.ttl")),
            Some(RdfFormat::Turtle)
        );
        assert_eq!(
            detect_format_from_path(Path::new("data.nt")),
            Some(RdfFormat::NTriples)
        );
        assert_eq!(
            detect_format_from_path(Path::new("data.nq")),
            Some(RdfFormat::NQuads)
        );
        assert_eq!(
            detect_format_from_path(Path::new("data.jsonld")),
            Some(RdfFormat::JsonLd)
        );
        assert_eq!(
            detect_format_from_path(Path::new("data.trig")),
            Some(RdfFormat::TriG)
        );
        assert_eq!(detect_format_from_path(Path::new("data.txt")), None);
    }

    #[test]
    fn test_bulk_insert_stats_default() {
        let stats = BulkInsertStats::default();
        assert_eq!(stats.triples_parsed, 0);
        assert_eq!(stats.statements_executed, 0);
        assert_eq!(stats.errors, 0);
        assert_eq!(stats.batches_processed, 0);
    }

    #[test]
    fn test_stream_ntriples_parsing() {
        // Create a temp file with N-Triples
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            "<http://example.org/s1> <http://example.org/p> <http://example.org/o1> ."
        )
        .unwrap();
        writeln!(
            file,
            "<http://example.org/s2> <http://example.org/p> <http://example.org/o2> ."
        )
        .unwrap();
        writeln!(file, "# This is a comment").unwrap();
        writeln!(
            file,
            "<http://example.org/s3> <http://example.org/p> <http://example.org/o3> ."
        )
        .unwrap();
        file.flush().unwrap();

        let reader = BufReader::new(File::open(file.path()).unwrap());
        let mut batches_received = 0;
        let mut triples_in_batches = 0;

        let stats = stream_ntriples(reader, 0, 2, usize::MAX, |triples| {
            batches_received += 1;
            triples_in_batches += triples.len();
            Ok(triples.len())
        })
        .unwrap();

        assert_eq!(stats.triples_parsed, 3);
        assert_eq!(batches_received, 2); // 2 + 1
        assert_eq!(triples_in_batches, 3);
    }

    #[test]
    fn test_stream_with_skip_lines() {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            "<http://example.org/s1> <http://example.org/p> <http://example.org/o1> ."
        )
        .unwrap();
        writeln!(
            file,
            "<http://example.org/s2> <http://example.org/p> <http://example.org/o2> ."
        )
        .unwrap();
        writeln!(
            file,
            "<http://example.org/s3> <http://example.org/p> <http://example.org/o3> ."
        )
        .unwrap();
        file.flush().unwrap();

        let reader = BufReader::new(File::open(file.path()).unwrap());

        let stats =
            stream_ntriples(reader, 1, 10, usize::MAX, |triples| Ok(triples.len())).unwrap();

        // Should skip first line
        assert_eq!(stats.triples_parsed, 2);
    }

    #[test]
    fn test_stream_keeps_checkpoint_before_first_failed_batch() {
        let mut file = NamedTempFile::new().unwrap();
        for line in 1..=4 {
            writeln!(file, "<urn:s{line}> <urn:p> <urn:o> .").unwrap();
        }
        for (max_errors, expected_batches) in [(1, 2), (usize::MAX, 4)] {
            let reader = BufReader::new(File::open(file.path()).unwrap());
            let mut batches = 0;
            let stats = stream_ntriples(reader, 0, 1, max_errors, |_| {
                batches += 1;
                if batches == 2 {
                    Err("test write failure".into())
                } else {
                    Ok(1)
                }
            })
            .unwrap();
            assert_eq!(stats.triples_parsed, expected_batches);
            assert_eq!(stats.batches_processed, expected_batches - 1);
            assert_eq!(stats.statements_executed, expected_batches - 1);
            assert_eq!(stats.errors, 1);
            assert_eq!(stats.last_successful_line, 1);
        }
    }

    #[test]
    fn test_validate_file_path_requires_configured_directory() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("data.nt");
        std::fs::write(&path, "").unwrap();

        for allowed_dir in [None, Some(Path::new(""))] {
            let error = validate_file_path(path.to_str().unwrap(), allowed_dir).unwrap_err();
            assert!(error.contains(ALLOWED_DIR_ENV), "{error}");
        }
        let error = validate_file_path(path.to_str().unwrap(), Some(&path)).unwrap_err();
        assert!(error.contains("must refer to a directory"), "{error}");
    }

    #[test]
    fn test_validate_file_path_rejects_traversal_and_non_files() {
        let dir = TempDir::new().unwrap();
        for path in ["../fixture.nt", "subdir/../fixture.nt"] {
            let error = validate_file_path(path, Some(dir.path())).unwrap_err();
            assert!(error.contains("Path traversal detected"), "{error}");
        }

        let missing = dir.path().join("missing.nt");
        let error = validate_file_path(missing.to_str().unwrap(), Some(dir.path())).unwrap_err();
        assert!(error.contains("File unavailable"), "{error}");
        let error = validate_file_path(dir.path().to_str().unwrap(), Some(dir.path())).unwrap_err();
        assert!(error.contains("not a regular file"), "{error}");
    }

    #[test]
    fn test_validate_file_path_accepts_only_files_in_allowed_dir() {
        let root = TempDir::new().unwrap();
        let allowed = root.path().join("imports");
        let adjacent = root.path().join("imports-other");
        std::fs::create_dir(&allowed).unwrap();
        std::fs::create_dir(&adjacent).unwrap();
        let inside = allowed.join("inside.nt");
        let outside = adjacent.join("outside.nt");
        std::fs::write(&inside, "").unwrap();
        std::fs::write(&outside, "").unwrap();

        let actual = validate_file_path(inside.to_str().unwrap(), Some(&allowed)).unwrap();
        assert_eq!(actual, inside.canonicalize().unwrap());
        let error = validate_file_path(outside.to_str().unwrap(), Some(&allowed)).unwrap_err();
        let missing = adjacent.join("missing.nt");
        assert_eq!(
            error,
            validate_file_path(missing.to_str().unwrap(), Some(&allowed)).unwrap_err()
        );

        #[cfg(unix)]
        {
            let link = allowed.join("link.nt");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert_eq!(
                error,
                validate_file_path(link.to_str().unwrap(), Some(&allowed)).unwrap_err()
            );
        }
    }
}
