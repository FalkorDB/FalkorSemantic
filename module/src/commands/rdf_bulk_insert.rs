//! `RDF.BULK_INSERT` Command Implementation
//!
//! Bulk inserts RDF data from files with streaming, batch processing,
//! progress reporting, and partial failure recovery.
//!
//! ## Security
//!
//! File paths are validated to prevent path traversal attacks:
//! - Paths are canonicalized to resolve symlinks and relative components
//! - Optional allowed directory restriction via `RDF_BULK_INSERT_ALLOWED_DIR` env var
//! - Paths containing `..` are rejected before canonicalization for defense in depth

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use valkey_module::{Context, ValkeyError, ValkeyResult, ValkeyString, ValkeyValue};

use falkorsemantic_mapper::Mapper;
use falkorsemantic_parser::formats::{NTriplesReader, TriGReader};
use falkorsemantic_parser::rdf::Triple;
use falkorsemantic_parser::TurtleParser;

use super::rdf_insert::{execute_statements, Execution, RdfFormat};

/// Default number of triples grouped, counted and checked for errors together
const DEFAULT_BATCH_SIZE: usize = 1000;

/// Environment variable for allowed directory restriction
const ALLOWED_DIR_ENV: &str = "RDF_BULK_INSERT_ALLOWED_DIR";

/// Validate and sanitize a file path to prevent path traversal attacks.
///
/// # Security checks performed:
/// 1. Reject paths containing `..` components (defense in depth)
/// 2. Canonicalize the path to resolve symlinks and relative components
/// 3. Verify the canonical path is within allowed directory (if configured)
///
/// # Arguments
/// * `path` - The user-provided file path
///
/// # Returns
/// * `Ok(PathBuf)` - The validated, canonicalized path
/// * `Err(String)` - Error message if validation fails
fn validate_file_path(path: &str) -> Result<PathBuf, String> {
    // Defense in depth: reject paths with .. before canonicalization
    if path.contains("..") {
        return Err("Path traversal detected: '..' is not allowed in file paths".into());
    }

    let path = Path::new(path);

    // Check if path exists before canonicalization
    if !path.exists() {
        return Err(format!("File not found: {}", path.display()));
    }

    // Canonicalize to resolve symlinks and get absolute path
    let canonical = path
        .canonicalize()
        .map_err(|e| format!("Failed to resolve path: {e}"))?;

    // Check if path is within allowed directory (if configured)
    if let Ok(allowed_dir) = std::env::var(ALLOWED_DIR_ENV) {
        let allowed_path = Path::new(&allowed_dir)
            .canonicalize()
            .map_err(|e| format!("Invalid allowed directory '{allowed_dir}': {e}"))?;

        if !canonical.starts_with(&allowed_path) {
            return Err(format!(
                "Access denied: file must be within allowed directory '{}'",
                allowed_path.display()
            ));
        }
    }

    // Verify it's a regular file, not a directory or special file
    if !canonical.is_file() {
        return Err(format!(
            "Path is not a regular file: {}",
            canonical.display()
        ));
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
    /// Number of batches in which every statement succeeded
    pub batches_processed: usize,
    /// Triples that failed (for recovery)
    pub failed_triples: Vec<usize>,
    /// Error messages
    pub error_messages: Vec<String>,
    /// Last line of the latest batch without errors. Earlier batches may have failed. Stays 0 for
    /// formats that are not read line by line.
    pub last_successful_line: usize,
}

impl BulkInsertStats {
    /// Record the result of one batch of `triples` triples, returning whether all of it is stored
    fn record_batch(&mut self, result: Result<Execution, String>, triples: usize) -> bool {
        let batch = result.unwrap_or_else(|message| Execution {
            errors: triples,
            first_error: Some(message),
            ..Default::default()
        });

        self.statements_executed += batch.executed;
        self.errors += batch.errors;
        self.error_messages.extend(batch.first_error);

        let committed = batch.errors == 0;
        if committed {
            self.batches_processed += 1;
        }
        committed
    }

    /// Whether the errors so far end the load. Checked after each batch, and after each line when
    /// streaming, where a line that cannot be parsed is an error too.
    const fn should_stop(&self, args: &BulkInsertArgs) -> bool {
        self.errors > 0 && (!args.continue_on_error || self.errors >= args.max_errors)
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
    continue_on_error: bool,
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
        let mut continue_on_error = true;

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
                    continue_on_error = false;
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
            max_errors,
            continue_on_error,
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

/// Stream and parse N-Triples file in batches
fn stream_ntriples<F>(
    reader: BufReader<File>,
    args: &BulkInsertArgs,
    mut process_batch: F,
) -> Result<BulkInsertStats, String>
where
    F: FnMut(&[Triple]) -> Result<Execution, String>,
{
    let mut stats = BulkInsertStats::default();
    let ntriples_reader = NTriplesReader::new();
    let mut batch: Vec<Triple> = Vec::with_capacity(args.batch_size);
    let mut line_number = 0;
    let mut batch_end_line = 0;

    for line_result in reader.lines() {
        line_number += 1;

        // Skip initial lines if requested (for recovery)
        if line_number <= args.skip_lines {
            continue;
        }

        let line = line_result.map_err(|e| format!("IO error at line {line_number}: {e}"))?;
        let trimmed = line.trim();

        // Skip empty lines and comments
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        // Parse the line
        match ntriples_reader.parse_all_str(trimmed) {
            Ok(triples) => {
                for triple in triples {
                    batch.push(triple);
                    batch_end_line = line_number;
                    stats.triples_parsed += 1;

                    // Process batch when full
                    if batch.len() >= args.batch_size {
                        if stats.record_batch(process_batch(&batch), batch.len()) {
                            stats.last_successful_line = batch_end_line;
                        }
                        batch.clear();

                        // Report progress
                        if stats.triples_parsed % PROGRESS_INTERVAL == 0 {
                            log::info!(
                                "Progress: {} triples parsed, {} executed, {} errors",
                                stats.triples_parsed,
                                stats.statements_executed,
                                stats.errors
                            );
                        }
                    }
                }
            }
            Err(e) => {
                stats.errors += 1;
                stats.failed_triples.push(line_number);
                stats
                    .error_messages
                    .push(format!("Parse error at line {line_number}: {e}"));
            }
        }

        if stats.should_stop(args) {
            break;
        }
    }

    // Process remaining batch
    if !batch.is_empty() && stats.record_batch(process_batch(&batch), batch.len()) {
        stats.last_successful_line = batch_end_line;
    }

    Ok(stats)
}

/// Process a batch of triples - execute against `FalkorDB`
fn process_batch(ctx: &Context, graph_key: &str, triples: &[Triple]) -> Result<Execution, String> {
    let statements = Mapper::new()
        .map_triples(triples)
        .map_err(|e| format!("Mapping error: {e}"))?;
    Ok(execute_statements(ctx, graph_key, &statements))
}

/// Load entire file for formats that require complete parsing (Turtle, JSON-LD)
fn load_complete_file<F>(
    file_path: &Path,
    format: RdfFormat,
    args: &BulkInsertArgs,
    mut process_batch: F,
) -> Result<BulkInsertStats, String>
where
    F: FnMut(&[Triple]) -> Result<Execution, String>,
{
    let content =
        std::fs::read_to_string(file_path).map_err(|e| format!("Failed to read file: {e}"))?;

    let triples = match format {
        RdfFormat::Turtle => {
            let mut parser = TurtleParser::new();
            parser.parse(&content).map_err(|e| e.to_string())?
        }
        RdfFormat::TriG => {
            let reader = TriGReader::new();
            let quads = reader.parse_all_str(&content).map_err(|e| e.to_string())?;
            if quads.iter().any(|q| !q.is_default_graph()) {
                log::warn!("TriG input contains named graphs; all triples will be inserted into the default graph.");
            }
            quads.into_iter().map(|q| q.triple).collect()
        }
        RdfFormat::JsonLd => {
            return Err("JSON-LD parsing not yet implemented".into());
        }
        _ => {
            return Err(format!("Format {format:?} should use streaming"));
        }
    };

    let mut stats = BulkInsertStats {
        triples_parsed: triples.len(),
        ..Default::default()
    };

    // Process in batches
    for chunk in triples.chunks(args.batch_size) {
        stats.record_batch(process_batch(chunk), chunk.len());
        if stats.should_stop(args) {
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

    Ok(stats)
}

/// `RDF.BULK_INSERT` command handler
///
/// Syntax: `RDF.BULK_INSERT` <`graph_key`> <`file_path`> [FORMAT turtle|ntriples|nquads|jsonld]
///         [BATCH size] [SKIP lines] [MAXERRORS count] [STOPONERROR]
///
/// Arguments:
/// - `graph_key`: The `FalkorDB` graph name to insert into
/// - `file_path`: Path to the RDF file to load
/// - FORMAT: Optional format specifier (auto-detected from extension if not provided)
/// - BATCH: Triples to group, count and check for errors together (default: 1000). A batch is not a
///   transaction: when a statement in it fails, the others stay.
/// - SKIP: Number of lines to skip in line-based formats
/// - MAXERRORS: Start no new batch once there are this many errors (default: unlimited)
/// - STOPONERROR: Start no new batch after an error
///
/// Returns: Array with [`triples_parsed`, `statements_executed`, errors, `batches_processed`, `last_line`]
pub fn rdf_bulk_insert(ctx: &Context, args: Vec<ValkeyString>) -> ValkeyResult {
    let parsed_args = BulkInsertArgs::parse(&args)?;

    log::info!(
        "RDF.BULK_INSERT graph={} file={} batch_size={} skip={}",
        parsed_args.graph_key,
        parsed_args.file_path,
        parsed_args.batch_size,
        parsed_args.skip_lines
    );

    // Validate and sanitize file path (prevents path traversal attacks)
    let validated_path = validate_file_path(parsed_args.file_path).map_err(ValkeyError::String)?;

    // Detect format from validated path
    let format = parsed_args
        .format
        .or_else(|| detect_format_from_path(&validated_path))
        .unwrap_or(RdfFormat::NTriples);

    log::info!("Using format: {format:?}");

    // Process based on format
    let run_batch = |triples: &[Triple]| process_batch(ctx, parsed_args.graph_key, triples);
    let stats = match format {
        RdfFormat::NTriples | RdfFormat::NQuads => {
            // Stream-based processing for line-based formats
            let file = File::open(&validated_path)
                .map_err(|e| ValkeyError::String(format!("Failed to open file: {e}")))?;
            let reader = BufReader::with_capacity(64 * 1024, file);
            stream_ntriples(reader, &parsed_args, run_batch)
        }
        RdfFormat::Turtle | RdfFormat::TriG | RdfFormat::JsonLd => {
            // Load complete file for formats requiring full context
            if parsed_args.skip_lines > 0 {
                return Err(ValkeyError::Str("SKIP requires a line-based RDF format"));
            }
            load_complete_file(&validated_path, format, &parsed_args, run_batch)
        }
    }
    .map_err(ValkeyError::String)?;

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

    const fn bulk_args(batch_size: usize) -> BulkInsertArgs<'static> {
        BulkInsertArgs {
            graph_key: "g",
            file_path: "",
            format: None,
            batch_size,
            skip_lines: 0,
            max_errors: usize::MAX,
            continue_on_error: true,
        }
    }

    fn all_executed(triples: &[Triple]) -> Result<Execution, String> {
        Ok(Execution {
            executed: triples.len(),
            ..Default::default()
        })
    }

    /// Load ten one-triple subjects in batches of two through both paths. In every batch from the
    /// second on, one statement fails.
    fn load_with_failures(args: &BulkInsertArgs) -> [BulkInsertStats; 2] {
        let mut file = NamedTempFile::new().unwrap();
        for i in 0..10 {
            writeln!(
                file,
                "<http://e.org/s{i}> <http://e.org/p> <http://e.org/o> ."
            )
            .unwrap();
        }
        file.flush().unwrap();

        let failing = || {
            let mut batches = 0;
            move |_: &[Triple]| {
                batches += 1;
                Ok(if batches == 1 {
                    Execution {
                        executed: 2,
                        ..Default::default()
                    }
                } else {
                    Execution {
                        executed: 1,
                        errors: 1,
                        first_error: Some("failed".into()),
                    }
                })
            }
        };
        let reader = BufReader::new(File::open(file.path()).unwrap());
        [
            stream_ntriples(reader, args, failing()).unwrap(),
            load_complete_file(file.path(), RdfFormat::Turtle, args, failing()).unwrap(),
        ]
    }

    #[test]
    fn test_batch_with_errors_is_not_counted_as_processed() {
        let [streamed, complete] = load_with_failures(&bulk_args(2));
        for stats in [&streamed, &complete] {
            assert_eq!(stats.statements_executed, 6);
            assert_eq!(stats.errors, 4);
            assert_eq!(stats.batches_processed, 1);
        }
        assert_eq!(streamed.last_successful_line, 2);
        assert_eq!(complete.last_successful_line, 0);
    }

    #[test]
    fn test_stop_options_end_the_load_and_keep_counts() {
        let stop_on_error = BulkInsertArgs {
            continue_on_error: false,
            ..bulk_args(2)
        };
        let max_two_errors = BulkInsertArgs {
            max_errors: 2,
            ..bulk_args(2)
        };
        for (args, executed, errors) in [(stop_on_error, 3, 1), (max_two_errors, 4, 2)] {
            for stats in load_with_failures(&args) {
                assert_eq!(stats.statements_executed, executed);
                assert_eq!(stats.errors, errors);
                assert_eq!(stats.batches_processed, 1);
            }
        }
    }

    #[test]
    fn test_parse_error_stops_the_stream() {
        let mut file = NamedTempFile::new().unwrap();
        for line in ["<s:0>", "<s:1>", "malformed", "<s:2>", "<s:3>"] {
            writeln!(file, "{line} <http://e.org/p> <http://e.org/o> .").unwrap();
        }
        file.flush().unwrap();

        // The malformed line comes after a written batch of 2, or during a batch of 10.
        for batch_size in [2, 10] {
            let stop_on_error = BulkInsertArgs {
                continue_on_error: false,
                ..bulk_args(batch_size)
            };
            let max_one_error = BulkInsertArgs {
                max_errors: 1,
                ..bulk_args(batch_size)
            };
            for args in [stop_on_error, max_one_error] {
                let reader = BufReader::new(File::open(file.path()).unwrap());
                let stats = stream_ntriples(reader, &args, all_executed).unwrap();
                assert_eq!(stats.triples_parsed, 2);
                assert_eq!(stats.statements_executed, 2);
                assert_eq!(stats.errors, 1);
                assert_eq!(stats.batches_processed, 1);
                assert_eq!(stats.last_successful_line, 2);
            }
        }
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

        let stats = stream_ntriples(reader, &bulk_args(2), |triples| {
            batches_received += 1;
            triples_in_batches += triples.len();
            all_executed(triples)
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

        let args = BulkInsertArgs {
            skip_lines: 1,
            ..bulk_args(10)
        };
        let stats = stream_ntriples(reader, &args, all_executed).unwrap();

        // Should skip first line
        assert_eq!(stats.triples_parsed, 2);
    }

    // Path validation security tests

    #[test]
    fn test_validate_file_path_rejects_path_traversal() {
        let result = validate_file_path("../../../etc/passwd");
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Path traversal detected"));
    }

    #[test]
    fn test_validate_file_path_rejects_hidden_traversal() {
        let result = validate_file_path("/tmp/../etc/passwd");
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Path traversal detected"));
    }

    #[test]
    fn test_validate_file_path_rejects_nonexistent() {
        let result = validate_file_path("/nonexistent/path/file.nt");
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("File not found"));
    }

    #[test]
    fn test_validate_file_path_rejects_directory() {
        let dir = TempDir::new().unwrap();
        let result = validate_file_path(dir.path().to_str().unwrap());
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("not a regular file"));
    }

    #[test]
    fn test_validate_file_path_accepts_valid_file() {
        let file = NamedTempFile::new().unwrap();
        let result = validate_file_path(file.path().to_str().unwrap());
        assert!(result.is_ok());
    }

    #[test]
    fn test_validate_file_path_with_allowed_dir() {
        // Create a temp directory and file
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("test.nt");
        std::fs::write(&file_path, "").unwrap();

        // Set allowed directory
        std::env::set_var(ALLOWED_DIR_ENV, dir.path().to_str().unwrap());

        // File within allowed directory should work
        let result = validate_file_path(file_path.to_str().unwrap());
        assert!(result.is_ok());

        // File outside allowed directory should fail
        let other_file = NamedTempFile::new().unwrap();
        let result = validate_file_path(other_file.path().to_str().unwrap());
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Access denied"));

        // Clean up env var
        std::env::remove_var(ALLOWED_DIR_ENV);
    }
}
