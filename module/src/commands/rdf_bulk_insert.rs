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

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use valkey_module::{Context, ValkeyError, ValkeyResult, ValkeyString, ValkeyValue};

use falkorsemantic_mapper::graph::{is_reserved_property, sanitize_identifier, GroupedQuery};
use falkorsemantic_mapper::Mapper;
use falkorsemantic_parser::formats::{NQuadsReader, NTriplesReader};
use falkorsemantic_parser::rdf::{GraphName, Object, Quad, Subject, Triple};

use super::indexes::{ensure_indexes, wait_for_indexes};
use super::jsonld_contexts::{Contexts, FETCH_TIMEOUT};
use super::rdf_insert::{
    blank_node_scope, default_triples, detect_format_from_path, execute_grouped, map_quads,
    parse_base_option, parse_dataset, parse_format_option, parse_rdf, Execution, RdfFormat,
    REMOTE_CONTEXT,
};
use super::remote::Downloads;
use super::scheduling::{
    can_block, run_in_thread, run_remote, with_slot, MainThread, Server, Slot,
};

/// Default number of triples grouped, counted and checked for errors together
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
    /// Number of batches in which every statement succeeded
    pub batches_processed: usize,
    /// Triples that failed (for recovery)
    pub failed_triples: Vec<usize>,
    /// Error messages
    pub error_messages: Vec<String>,
    /// How many statements of N3 are left out
    pub left_out: Option<usize>,
    /// Last line before any uncommitted input (for streaming recovery)
    pub last_successful_line: usize,
}

impl BulkInsertStats {
    fn record_batch(
        &mut self,
        result: Result<Execution, String>,
        triples: usize,
        last_line: usize,
    ) {
        let batch = result.unwrap_or_else(|message| {
            log::error!("Batch mapping failed: {message}");
            Execution {
                errors: triples,
                first_error: Some(message),
                ..Default::default()
            }
        });

        self.statements_executed += batch.executed;
        self.errors += batch.errors;
        self.error_messages.extend(batch.first_error);

        if batch.errors == 0 {
            self.batches_processed += 1;
            if self.errors == 0 {
                self.last_successful_line = last_line;
            }
        }
    }

    /// Whether the errors so far end the load. Checked after each batch, and after each line when
    /// streaming, where a line that cannot be parsed is an error too.
    const fn should_stop(&self, args: &BulkInsertArgs) -> bool {
        self.errors > 0 && self.errors >= args.max_errors
    }
}

/// Bulk insert arguments
struct BulkInsertArgs<'a> {
    graph_key: &'a str,
    file_path: &'a str,
    format: Option<RdfFormat>,
    batch_size: usize,
    skip_lines: usize,
    max_errors: usize,
    base: Option<&'a str>,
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
        let mut base = None;

        // Parse optional arguments
        let mut options = args[3..].iter();
        while let Some(arg) = options.next() {
            let arg = arg
                .try_as_str()
                .map_err(|_| ValkeyError::String("Invalid argument".into()))?;

            match arg.to_uppercase().as_str() {
                "FORMAT" => {
                    format = Some(parse_format_option(options.next())?);
                }
                "BATCH" => {
                    let size_str = options
                        .next()
                        .ok_or(ValkeyError::Str("BATCH requires a size value"))?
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
                    let skip_str = options
                        .next()
                        .ok_or(ValkeyError::Str("SKIP requires a line count"))?
                        .try_as_str()
                        .map_err(|_| ValkeyError::String("Invalid skip count".into()))?;
                    skip_lines = skip_str.parse().map_err(|_| {
                        ValkeyError::String(format!("Invalid skip count: {skip_str}"))
                    })?;
                }
                "MAXERRORS" => {
                    let max_str = options
                        .next()
                        .ok_or(ValkeyError::Str("MAXERRORS requires a count"))?
                        .try_as_str()
                        .map_err(|_| ValkeyError::String("Invalid max errors".into()))?;
                    max_errors = max_str.parse().map_err(|_| {
                        ValkeyError::String(format!("Invalid max errors: {max_str}"))
                    })?;
                }
                "BASE" => {
                    base = Some(parse_base_option(options.next())?);
                }
                "STOPONERROR" => {
                    stop_on_error = true;
                }
                _ => {
                    return Err(ValkeyError::String(format!("Unknown argument: {arg}")));
                }
            }
        }

        Ok(BulkInsertArgs {
            graph_key,
            file_path,
            format,
            batch_size,
            skip_lines,
            max_errors: if stop_on_error { 1 } else { max_errors },
            base,
        })
    }
}

/// Stream and parse N-Triples file in batches
fn stream_ntriples<F>(
    reader: BufReader<File>,
    args: &BulkInsertArgs,
    process_batch: F,
) -> Result<BulkInsertStats, String>
where
    F: FnMut(&[Triple]) -> Result<Execution, String>,
{
    let parser = NTriplesReader::new();
    stream_lines(
        reader,
        args,
        |line| parser.parse_all_str(line),
        process_batch,
    )
}

/// Stream and parse a line-based RDF file in batches
fn stream_lines<T, E: std::fmt::Display>(
    reader: BufReader<File>,
    args: &BulkInsertArgs,
    parse_line: impl Fn(&str) -> Result<Vec<T>, E>,
    mut process_batch: impl FnMut(&[T]) -> Result<Execution, String>,
) -> Result<BulkInsertStats, String> {
    let mut stats = BulkInsertStats::default();
    let mut batch: Vec<T> = Vec::with_capacity(args.batch_size);
    let mut batch_last_line = 0;

    for (index, line_result) in reader.lines().enumerate() {
        let line_number = index + 1;

        // Skip initial lines if requested (for recovery)
        if line_number <= args.skip_lines {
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

                if batch.len() >= args.batch_size {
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

        if stats.should_stop(args) {
            break;
        }
    }

    // Any buffered triples precede the line that triggered a parse error.
    if !batch.is_empty() {
        stats.record_batch(process_batch(&batch), batch.len(), batch_last_line);
    }

    Ok(stats)
}

/// Where the batches of an import go
struct Writer<'a> {
    server: Server<'a>,
    graph_key: &'a str,
    mapper: Mapper,
    has_indexes: Cell<bool>,
    /// Whether the import has a place among the commands that contact other servers
    is_remote: bool,
}

impl<'a> Writer<'a> {
    fn new(server: Server<'a>, graph_key: &'a str) -> Self {
        Self {
            server,
            graph_key,
            mapper: Mapper::new(),
            has_indexes: Cell::new(false),
            is_remote: false,
        }
    }

    fn write_triples(&self, triples: &[Triple]) -> Result<Execution, String> {
        let statements = self
            .mapper
            .map_triples(triples)
            .map_err(|e| format!("Mapping error: {e}"))?;
        let grouped = self.mapper.map_grouped(triples, &HashSet::new(), []);
        self.write(grouped, statements)
    }

    fn write_quads(&self, quads: &[Quad], keep: &HashSet<String>) -> Result<Execution, String> {
        let statements =
            map_quads(&self.mapper, quads, keep).map_err(|e| format!("Mapping error: {e}"))?;
        let (defaults, kept) = default_triples(quads, keep);
        let grouped = self.mapper.map_grouped(&defaults, &kept, quads);
        self.write(grouped, statements)
    }

    /// Other clients can work before and after each batch.
    fn write(
        &self,
        grouped: Option<Vec<GroupedQuery>>,
        statements: Vec<String>,
    ) -> Result<Execution, String> {
        if !self.has_indexes.replace(true) {
            // The batch reports an error itself.
            if let Err(error) = self.prepare_indexes() {
                log::warn!("The import does not wait for its indexes: {error}");
            }
        }
        let key = self.graph_key.to_owned();
        self.server
            .run(move |ctx| execute_grouped(ctx, &key, grouped.as_deref(), &statements))
            .map_err(|error| error.to_string())
    }

    fn prepare_indexes(&self) -> Result<(), ValkeyError> {
        let Server::MainThread(main) = &self.server else {
            return Ok(());
        };
        let key = self.graph_key.to_owned();
        if main.run(move |ctx| ensure_indexes(ctx, &key))?? {
            wait_for_indexes(main, self.graph_key)?;
        }
        Ok(())
    }
}

/// Load entire file for formats that require complete parsing (Turtle, RDF/XML, RDFa)
fn load_complete_file<F>(
    file_path: &Path,
    format: RdfFormat,
    args: &BulkInsertArgs,
    process_batch: F,
) -> Result<BulkInsertStats, String>
where
    F: FnMut(&[Triple]) -> Result<Execution, String>,
{
    let content =
        std::fs::read_to_string(file_path).map_err(|e| format!("Failed to read file: {e}"))?;

    let triples = parse_rdf(&content, format, args.base)?;
    Ok(write_chunks(&triples, args, process_batch))
}

/// Write parsed statements in batches
fn write_chunks<T>(
    items: &[T],
    args: &BulkInsertArgs,
    process_batch: impl FnMut(&[T]) -> Result<Execution, String>,
) -> BulkInsertStats {
    write_batches(
        items.len(),
        items.chunks(args.batch_size),
        args,
        process_batch,
    )
}

/// Write pre-split batches
fn write_batches<'t, T: 't>(
    parsed: usize,
    batches: impl IntoIterator<Item = &'t [T]>,
    args: &BulkInsertArgs,
    mut process_batch: impl FnMut(&[T]) -> Result<Execution, String>,
) -> BulkInsertStats {
    let mut stats = BulkInsertStats {
        triples_parsed: parsed,
        ..Default::default()
    };

    for chunk in batches {
        stats.record_batch(process_batch(chunk), chunk.len(), 0);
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

    stats
}

const RDF_FIRST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#first";
const RDF_REST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#rest";
const RDF_NIL: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#nil";

/// Split quads into the same `batch_size` chunks as other formats, except that each default-graph
/// RDF list the mapper projects to an array moves into the chunk of the statement that refers to
/// it, so a small `BATCH` does not lose the array. Only a list that becomes exactly one array
/// statement moves: one reference to its head, every node with one literal or IRI `rdf:first` and
/// one `rdf:rest` to the next node or `rdf:nil`, no other use of its blank nodes, an ordinary
/// property name, and no other list for the same subject and property. Every other quad stays in
/// its original chunk, so shared, cyclic or irregular structures are batched exactly as before
/// and a chunk gains at most one array write per moved list.
///
/// Also returns the list nodes (`_:label`, nodes with `rdf:first` or `rdf:rest`) that did not move. Map each batch with
/// these kept as triples, so a list whose other uses fall in another batch is never flattened.
fn batch_quads_keeping_lists(
    quads: Vec<Quad>,
    batch_size: usize,
) -> (Vec<Vec<Quad>>, HashSet<String>) {
    use std::collections::HashMap;

    #[derive(Default)]
    struct ListNode {
        first: Vec<usize>,
        rest: Vec<usize>,
        uses: usize,
    }

    // A repeated quad is one RDF statement: count only its first copy, and move all copies.
    let mut copies: HashMap<&Quad, Vec<usize>> = HashMap::new();
    for (i, quad) in quads.iter().enumerate() {
        copies.entry(quad).or_default().push(i);
    }
    let distinct: Vec<usize> = (0..quads.len())
        .filter(|&i| copies[&quads[i]][0] == i)
        .collect();

    let mut nodes: HashMap<&str, ListNode> = HashMap::new();
    let mut use_node = |label| nodes.entry(label).or_default().uses += 1;
    for quad in distinct.iter().map(|&i| &quads[i]) {
        for node in quad.triple.blank_nodes() {
            use_node(node.label());
        }
        if let Some(GraphName::BlankNode(node)) = &quad.graph {
            use_node(node.label());
        }
    }
    for &i in &distinct {
        let quad = &quads[i];
        let (Subject::BlankNode(node), true) = (&quad.triple.subject, quad.is_default_graph())
        else {
            continue;
        };
        let entry = nodes.get_mut(node.label()).expect("counted above");
        match quad.triple.predicate.as_str() {
            RDF_FIRST => entry.first.push(i),
            RDF_REST => entry.rest.push(i),
            _ => {}
        }
    }

    // The list statements of the projectable list headed by `head`, in chain order.
    let projectable = |head: &str| -> Option<Vec<usize>> {
        let mut statements = Vec::new();
        let mut seen = HashSet::new();
        let mut label = head;
        loop {
            let node = nodes.get(label)?;
            // Its own rdf:first and rdf:rest, and the one statement that points to it.
            if !seen.insert(label)
                || node.first.len() != 1
                || node.rest.len() != 1
                || node.uses != 3
            {
                return None;
            }
            let (first, rest) = (node.first[0], node.rest[0]);
            if matches!(quads[first].triple.object, Object::BlankNode(_)) {
                return None;
            }
            statements.extend([first, rest]);
            match &quads[rest].triple.object {
                Object::BlankNode(next) => label = next.label(),
                Object::Iri(iri) if iri.as_str() == RDF_NIL => return Some(statements),
                _ => return None,
            }
        }
    };

    // Default-graph references to possible list heads, keyed like the mapper's array properties.
    let mut references: Vec<(usize, &str, (String, String))> = Vec::new();
    let mut keys: HashMap<(String, String), usize> = HashMap::new();
    for &i in &distinct {
        let quad = &quads[i];
        let predicate = quad.triple.predicate.as_str();
        let structural = predicate == RDF_FIRST || predicate == RDF_REST;
        if !quad.is_default_graph() {
            continue;
        }
        let head = match &quad.triple.object {
            Object::BlankNode(_) if structural => continue,
            Object::BlankNode(head)
                if nodes.get(head.label()).is_some_and(|n| !n.first.is_empty()) =>
            {
                Some(head.label())
            }
            // Any literal, rdf:first included, sets the same property and competes with a list.
            Object::Literal(_) => None,
            _ => continue,
        };
        let subject = match &quad.triple.subject {
            Subject::Iri(iri) => iri.as_str().to_string(),
            Subject::BlankNode(node) => format!("_:{}", node.label()),
        };
        let key = (
            subject,
            sanitize_identifier(quad.triple.predicate.local_name()),
        );
        *keys.entry(key.clone()).or_default() += 1;
        if let Some(head) = head {
            references.push((i, head, key));
        }
    }

    let mut moved = vec![false; quads.len()];
    let mut list_of: HashMap<usize, Vec<usize>> = HashMap::new();
    for (i, head, key) in references {
        if keys[&key] != 1 || is_reserved_property(&key.1) {
            continue;
        }
        if let Some(statements) = projectable(head) {
            // The first copy of the reference stays; every other copy joins it.
            let statements: Vec<usize> = statements
                .iter()
                .flat_map(|&statement| copies[&quads[statement]].iter().copied())
                .chain(copies[&quads[i]][1..].iter().copied())
                .collect();
            for &statement in &statements {
                moved[statement] = true;
            }
            list_of.insert(i, statements);
        }
    }

    let flattened: HashSet<&str> = list_of
        .values()
        .flatten()
        .filter_map(
            |&i| match (&quads[i].triple.subject, quads[i].triple.predicate.as_str()) {
                (Subject::BlankNode(node), RDF_FIRST | RDF_REST) => Some(node.label()),
                _ => None,
            },
        )
        .collect();
    let keep: HashSet<String> = nodes
        .iter()
        .filter(|(label, node)| {
            (!node.first.is_empty() || !node.rest.is_empty()) && !flattened.contains(*label)
        })
        .map(|(label, _)| label)
        .map(|label| format!("_:{label}"))
        .collect();

    let mut chunks: Vec<Vec<usize>> = vec![Vec::new(); quads.len().div_ceil(batch_size)];
    for (i, _) in moved.iter().enumerate().filter(|(_, moved)| !**moved) {
        let chunk = &mut chunks[i / batch_size];
        chunk.push(i);
        chunk.extend(list_of.remove(&i).unwrap_or_default());
    }
    let mut slots: Vec<Option<Quad>> = quads.into_iter().map(Some).collect();
    let batches = chunks
        .into_iter()
        .filter(|chunk| !chunk.is_empty())
        .map(|chunk| {
            chunk
                .into_iter()
                .filter_map(|index| slots[index].take())
                .collect()
        })
        .collect();
    (batches, keep)
}

/// Blank-node identifiers are scoped to one N-Quads import, so a resumed import cannot refer to
/// blank nodes an earlier attempt stored. Refuse `SKIP` before writing when the rest of the file
/// has any blank node.
fn check_resumable_nquads(
    reader: BufReader<File>,
    skip_lines: usize,
    parser: &NQuadsReader,
) -> Result<(), String> {
    for (index, line) in reader.lines().enumerate().skip(skip_lines) {
        let line_number = index + 1;
        let line = line.map_err(|e| format!("IO error at line {line_number}: {e}"))?;
        // Lines that cannot be parsed are reported by the import itself.
        let Ok(quads) = parser.parse_all_str(line.trim()) else {
            continue;
        };
        if quads.iter().any(has_blank_node) {
            return Err(format!(
                "Cannot resume N-Quads with SKIP: line {line_number} has a blank node, and blank \
                 node identifiers are scoped to one import. Load the whole file into a fresh graph"
            ));
        }
    }
    Ok(())
}

fn has_blank_node(quad: &Quad) -> bool {
    !quad.triple.blank_nodes().is_empty() || matches!(quad.graph, Some(GraphName::BlankNode(_)))
}

fn open_reader(path: &Path) -> Result<BufReader<File>, String> {
    File::open(path)
        .map(|file| BufReader::with_capacity(64 * 1024, file))
        .map_err(|e| format!("Failed to open file: {e}"))
}

fn load_nquads(
    path: &Path,
    args: &BulkInsertArgs,
    process_batch: impl FnMut(&[Quad]) -> Result<Execution, String>,
) -> Result<BulkInsertStats, String> {
    let parser = NQuadsReader::new().with_blank_node_prefix(blank_node_scope()?);
    if args.skip_lines > 0 {
        check_resumable_nquads(open_reader(path)?, args.skip_lines, &parser)?;
    }
    stream_lines(
        open_reader(path)?,
        args,
        |line| parser.parse_all_str(line),
        process_batch,
    )
}

/// The statements of a file, and how many statements of N3 are left out
type Dataset = (Vec<Quad>, Option<usize>);

fn read_dataset(
    path: &Path,
    format: RdfFormat,
    base: Option<&str>,
    contexts: &Contexts,
) -> Result<Dataset, String> {
    let content = std::fs::read_to_string(path).map_err(|e| format!("Failed to read file: {e}"))?;
    let scope = blank_node_scope()?;
    parse_dataset(&content, format, base, &scope, contexts).map_err(|e| format!("Parse error: {e}"))
}

fn write_dataset(
    writer: &Writer,
    (quads, left_out): Dataset,
    args: &BulkInsertArgs,
) -> BulkInsertStats {
    let parsed = quads.len();
    let (batches, keep) = batch_quads_keeping_lists(quads, args.batch_size);
    let stats = write_batches(parsed, batches.iter().map(Vec::as_slice), args, |quads| {
        writer.write_quads(quads, &keep)
    });
    BulkInsertStats { left_out, ..stats }
}

fn load_file(
    writer: &Writer,
    path: &Path,
    format: RdfFormat,
    args: &BulkInsertArgs,
) -> Result<BulkInsertStats, ValkeyError> {
    let run_triples = |triples: &[Triple]| writer.write_triples(triples);
    match format {
        RdfFormat::NTriples => stream_ntriples(
            open_reader(path).map_err(ValkeyError::String)?,
            args,
            run_triples,
        ),
        RdfFormat::NQuads => load_nquads(path, args, |quads| {
            writer.write_quads(quads, &HashSet::new())
        }),
        RdfFormat::TriG | RdfFormat::JsonLd | RdfFormat::N3 => {
            let contexts = Contexts::available();
            let mut dataset = read_dataset(path, format, args.base, &contexts);
            if dataset.is_err() && contexts.needs_download() {
                dataset = read_with_downloads(writer, path, args.base)?;
            }
            dataset.map(|dataset| write_dataset(writer, dataset, args))
        }
        RdfFormat::Turtle | RdfFormat::RdfXml | RdfFormat::Rdfa => {
            load_complete_file(path, format, args, run_triples)
        }
    }
    .map_err(ValkeyError::String)
}

/// Read a JSON-LD file and fetch its contexts, which only a thread may do.
fn read_with_downloads(
    writer: &Writer,
    path: &Path,
    base: Option<&str>,
) -> Result<Result<Dataset, String>, ValkeyError> {
    let read = || {
        let downloads = RefCell::new(Downloads::new(Some(FETCH_TIMEOUT)));
        let contexts = Contexts::with_downloads(&downloads);
        read_dataset(path, RdfFormat::JsonLd, base, &contexts)
    };
    if writer.is_remote {
        Ok(read())
    } else {
        with_slot(&REMOTE_CONTEXT, read)
    }
}

/// `RDF.BULK_INSERT` command handler
///
/// Syntax: `RDF.BULK_INSERT` <`graph_key`> <`file_path`> [FORMAT turtle|ntriples|nquads|trig|rdfxml|jsonld|n3|rdfa]
///         [BASE iri] [BATCH size] [SKIP lines] [MAXERRORS count] [STOPONERROR]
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
/// Returns: Array with [`triples_parsed`, `statements_executed`, errors, `batches_processed`, `last_line`],
/// and for N3 also the number of statements that are left out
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

    if parsed_args.skip_lines > 0 && !matches!(format, RdfFormat::NTriples | RdfFormat::NQuads) {
        return Err(ValkeyError::Str("SKIP requires a line-based RDF format"));
    }
    if can_block(ctx) {
        if let Some(slot) = Slot::for_import() {
            let work = load_in_thread(validated_path, format, &parsed_args, false);
            return run_in_thread(ctx, "RDF.BULK_INSERT", slot, work);
        }
    }
    let writer = Writer::new(Server::Here(ctx), parsed_args.graph_key);
    if format == RdfFormat::JsonLd {
        let contexts = Contexts::available();
        return match read_dataset(&validated_path, format, parsed_args.base, &contexts) {
            Ok(dataset) => Ok(reply(&write_dataset(&writer, dataset, &parsed_args))),
            // The main thread cannot wait for another server.
            Err(_) if contexts.needs_download() => {
                let work = load_in_thread(validated_path, format, &parsed_args, true);
                run_remote(ctx, &REMOTE_CONTEXT, work)
            }
            Err(error) => Err(ValkeyError::String(error)),
        };
    }
    load_file(&writer, &validated_path, format, &parsed_args).map(|stats| reply(&stats))
}

/// The work of a thread that loads a file. `is_remote` is whether it already has a place among the
/// commands that contact other servers.
fn load_in_thread(
    path: PathBuf,
    format: RdfFormat,
    args: &BulkInsertArgs,
    is_remote: bool,
) -> impl FnOnce(&MainThread) -> ValkeyResult + Send + 'static {
    let key = args.graph_key.to_owned();
    let base = args.base.map(str::to_owned);
    let &BulkInsertArgs {
        batch_size,
        skip_lines,
        max_errors,
        ..
    } = args;
    move |main| {
        let args = BulkInsertArgs {
            graph_key: &key,
            file_path: "",
            format: Some(format),
            batch_size,
            skip_lines,
            max_errors,
            base: base.as_deref(),
        };
        let writer = Writer {
            is_remote,
            ..Writer::new(Server::MainThread(main), &key)
        };
        load_file(&writer, &path, format, &args).map(|stats| reply(&stats))
    }
}

/// Statistics as an array
fn reply(stats: &BulkInsertStats) -> ValkeyValue {
    log::info!(
        "Bulk insert complete: parsed={}, executed={}, errors={}, batches={}",
        stats.triples_parsed,
        stats.statements_executed,
        stats.errors,
        stats.batches_processed
    );

    // Return detailed statistics
    let numbers = [
        stats.triples_parsed,
        stats.statements_executed,
        stats.errors,
        stats.batches_processed,
        stats.last_successful_line,
    ];
    let numbers = numbers.into_iter().chain(stats.left_out);
    let numbers = numbers.map(|number| ValkeyValue::Integer(number as i64));
    ValkeyValue::Array(numbers.collect())
}

#[cfg(test)]
mod tests {
    use super::super::rdf_insert::parse_quads;
    use super::*;
    use std::io::Write;
    use tempfile::{NamedTempFile, TempDir};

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
            base: None,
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
            max_errors: 1,
            base: None,
            ..bulk_args(2)
        };
        let max_two_errors = BulkInsertArgs {
            max_errors: 2,
            base: None,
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
        for (batch_size, checkpoint) in [(2, 2), (10, 0)] {
            let args = BulkInsertArgs {
                max_errors: 1,
                base: None,
                ..bulk_args(batch_size)
            };
            let reader = BufReader::new(File::open(file.path()).unwrap());
            let stats = stream_ntriples(reader, &args, all_executed).unwrap();
            assert_eq!(stats.triples_parsed, 2);
            assert_eq!(stats.statements_executed, 2);
            assert_eq!(stats.errors, 1);
            assert_eq!(stats.batches_processed, 1);
            assert_eq!(stats.last_successful_line, checkpoint);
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

    fn trig_batches(data: &str, batch_size: usize) -> Vec<Vec<String>> {
        let quads = parse_quads(data, RdfFormat::TriG, None, "t", &Contexts::available()).unwrap();
        batch_quads_keeping_lists(quads, batch_size)
            .0
            .iter()
            .map(|batch| {
                batch
                    .iter()
                    .map(|quad| {
                        let object = match &quad.triple.object {
                            Object::Literal(lit) => lit.value().to_string(),
                            Object::Iri(iri) => iri.local_name().to_string(),
                            Object::BlankNode(_) | Object::Triple(_) => "_".into(),
                        };
                        format!("{}={object}", quad.triple.predicate.local_name())
                    })
                    .collect()
            })
            .collect()
    }

    #[test]
    fn test_trig_batches_keep_default_lists_whole() {
        let data = "@prefix ex: <http://e.org/> .\n\
                    ex:a ex:p 1 .\n\
                    ex:s ex:items (\"x\" \"y\" \"z\") .\n\
                    ex:b ex:p 2 .\n\
                    ex:g { ex:t ex:items (\"n\") . }\n";
        let batches = trig_batches(data, 1);
        // The default list (head + 3 rdf:first + 3 rdf:rest) stays in one batch, longer than
        // BATCH. The named list is not projected, so its statements stay one per batch.
        let sizes: Vec<usize> = batches.iter().map(Vec::len).collect();
        assert_eq!(sizes, [1, 7, 1, 1, 1, 1], "{batches:?}");
        assert_eq!(batches[0], ["p=1"]);
        assert_eq!(batches[1][0], "items=_");
        assert_eq!(
            batches[1]
                .iter()
                .filter(|q| q.starts_with("first="))
                .count(),
            3
        );
        assert_eq!(batches[2], ["p=2"]);

        let total: usize = trig_batches(data, 4).iter().map(Vec::len).sum();
        assert_eq!(total, 12);
        // The batch with the reference to the list also gets the rest of the list. The others keep
        // their statements.
        let batches = trig_batches(data, 4);
        let sizes: Vec<usize> = batches.iter().map(Vec::len).collect();
        assert_eq!(sizes, [8, 4], "{batches:?}");
        for value in ["p=1", "items=_", "first=x", "first=y", "first=z"] {
            assert!(
                batches[0].iter().any(|q| q == value),
                "{value}: {batches:?}"
            );
        }
    }

    #[test]
    fn test_trig_batches_keep_only_unmoved_list_nodes() {
        let rdf = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
        let data = format!(
            "<urn:s> <http://e.org/items> _:h .\n\
             _:h <{rdf}first> \"x\" .\n_:h <{rdf}rest> <{rdf}nil> .\n\
             <urn:s> <http://e.org/p> _:b .\n_:b <http://e.org/q> \"y\" .\n\
             <urn:s> <http://e.org/r> _:c .\n<urn:s> <http://e.org/r2> _:c .\n\
             _:c <{rdf}first> \"z\" .\n_:c <{rdf}rest> <{rdf}nil> .\n"
        );
        let quads = parse_quads(&data, RdfFormat::TriG, None, "t", &Contexts::available()).unwrap();
        let (_, keep) = batch_quads_keeping_lists(quads, 1);
        // Moved _:h and the ordinary blank node _:b are not kept; the shared list _:c is.
        assert_eq!(keep, HashSet::from(["_:t_c".to_string()]));
    }

    #[test]
    fn test_trig_batches_move_repeated_list_statements_together() {
        let rdf = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
        let data = format!(
            "<urn:s> <http://e.org/items> _:h .\n\
             _:h <{rdf}first> \"x\" .\n_:h <{rdf}rest> <{rdf}nil> .\n\
             <urn:a> <http://e.org/p> \"1\" .\n\
             _:h <{rdf}first> \"x\" .\n\
             <urn:s> <http://e.org/items> _:h .\n"
        );
        let batches = trig_batches(&data, 1);
        let sizes: Vec<usize> = batches.iter().map(Vec::len).collect();
        // Both copies of the reference and of rdf:first move with the list; urn:a stays alone.
        assert_eq!(sizes, [5, 1], "{batches:?}");
        assert_eq!(batches[1], ["p=1"]);
    }

    #[test]
    fn test_trig_batches_keep_irregular_lists_in_ordinary_batches() {
        let list = |node: &str, value: &str, rest: &str| {
            format!(
                "{node} <http://www.w3.org/1999/02/22-rdf-syntax-ns#first> {value} .\n\
                 {node} <http://www.w3.org/1999/02/22-rdf-syntax-ns#rest> {rest} .\n"
            )
        };
        let nil = "<http://www.w3.org/1999/02/22-rdf-syntax-ns#nil>";
        let rdf = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
        let cases = [
            // Two references to one head: the mapper keeps only one of them as an array.
            (
                "shared head",
                format!(
                    "<urn:s> <urn:p> _:h .\n<urn:s> <urn:q> _:h .\n{}",
                    list("_:h", "\"x\"", nil)
                ),
            ),
            // References to successive nodes would project overlapping arrays.
            (
                "shared tail",
                format!(
                    "<urn:s> <urn:p> _:a .\n<urn:t> <urn:p> _:b .\n{}{}",
                    list("_:a", "\"1\"", "_:b"),
                    list("_:b", "\"2\"", nil)
                ),
            ),
            (
                "cycle",
                format!(
                    "<urn:s> <urn:p> _:a .\n{}{}",
                    list("_:a", "\"1\"", "_:b"),
                    list("_:b", "\"2\"", "_:a")
                ),
            ),
            (
                "extra predicate on a list node",
                format!(
                    "<urn:s> <urn:p> _:a .\n_:a <urn:label> \"l\" .\n{}",
                    list("_:a", "\"1\"", nil)
                ),
            ),
            (
                "blank rdf:first",
                format!("<urn:s> <urn:p> _:a .\n{}", list("_:a", "_:v", nil)),
            ),
            (
                "reserved property",
                format!(
                    "<urn:s> <http://e.org/uri> _:a .\n{}",
                    list("_:a", "\"1\"", nil)
                ),
            ),
            (
                "two lists for one subject and property name",
                format!(
                    "<urn:s> <http://a.org/p> _:a .\n<urn:s> <http://b.org#p> _:b .\n{}{}",
                    list("_:a", "\"1\"", nil),
                    list("_:b", "\"2\"", nil)
                ),
            ),
            (
                "literal on the same property",
                format!(
                    "<urn:s> <http://e.org/p> _:a .\n<urn:s> <http://e.org/p> \"later\" .\n{}",
                    list("_:a", "\"1\"", nil)
                ),
            ),
            (
                "rdf:first literal on the same property",
                format!(
                    "<urn:s> <http://e.org/first> _:a .\n<urn:s> <{rdf}first> \"later\" .\n{}",
                    list("_:a", "\"1\"", nil)
                ),
            ),
            (
                "list node used in a named graph",
                format!(
                    "<urn:s> <urn:p> _:a .\n<urn:g> {{ <urn:t> <urn:p> _:a . }}\n{}",
                    list("_:a", "\"1\"", nil)
                ),
            ),
        ];
        for (name, data) in cases {
            let batches = trig_batches(&data, 1);
            assert!(batches.iter().all(|b| b.len() == 1), "{name}: {batches:?}");
            // The mapper must keep these lists as triples in whichever batch it sees them.
            let quads =
                parse_quads(&data, RdfFormat::TriG, None, "t", &Contexts::available()).unwrap();
            let (_, keep) = batch_quads_keeping_lists(quads, 1);
            assert!(
                keep.contains("_:t_a") || keep.contains("_:t_h"),
                "{name}: {keep:?}"
            );
        }
    }

    #[test]
    fn test_trig_batches_keep_other_quads_in_their_original_chunks() {
        let rdf = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
        // A moved five-quad list must not shift the shared-head references into one batch.
        let data = format!(
            "<urn:t> <urn:items> _:a .\n\
             _:a <{rdf}first> \"1\" .\n_:a <{rdf}rest> _:b .\n\
             _:b <{rdf}first> \"2\" .\n_:b <{rdf}rest> <{rdf}nil> .\n\
             <urn:s> <http://e.org/p> _:h .\n\
             _:h <{rdf}first> \"x\" .\n_:h <{rdf}rest> <{rdf}nil> .\n\
             <urn:s> <http://e.org/q> _:h .\n"
        );
        let batches = trig_batches(&data, 4);
        let sizes: Vec<usize> = batches.iter().map(Vec::len).collect();
        assert_eq!(sizes, [5, 3, 1], "{batches:?}");
        assert!(batches[1].contains(&"p=_".to_string()), "{batches:?}");
        assert_eq!(batches[2], ["q=_"]);
    }

    #[test]
    fn test_nquads_skip_refuses_blank_nodes_after_the_checkpoint() {
        let check = |lines: &[&str], skip| {
            let mut file = NamedTempFile::new().unwrap();
            for line in lines {
                writeln!(file, "{line}").unwrap();
            }
            file.flush().unwrap();
            let reader = BufReader::new(File::open(file.path()).unwrap());
            check_resumable_nquads(
                reader,
                skip,
                &NQuadsReader::new().with_blank_node_prefix("x"),
            )
        };
        let iri = "<urn:s> <urn:p> <urn:o> <urn:g> .";
        // Blank nodes before the checkpoint, comments and unparsable lines do not matter.
        assert!(check(&["_:b <urn:p> <urn:o> .", "# _:c", "_:bad", iri], 1).is_ok());
        for (line, position) in [
            ("<urn:s> <urn:p> _:b .", 3),
            ("_:b <urn:p> <urn:o> <urn:g> .", 3),
            ("<urn:s> <urn:p> <urn:o> _:g .", 3),
        ] {
            let error = check(&[iri, iri, line], 1).unwrap_err();
            assert!(error.contains(&format!("line {position}")), "{error}");
        }
    }

    #[test]
    fn test_stream_keeps_checkpoint_before_first_failed_batch() {
        let mut file = NamedTempFile::new().unwrap();
        for line in 1..=4 {
            writeln!(file, "<urn:s{line}> <urn:p> <urn:o> .").unwrap();
        }
        for (max_errors, expected_batches) in [(1, 2), (usize::MAX, 4)] {
            let reader = BufReader::new(File::open(file.path()).unwrap());
            let args = BulkInsertArgs {
                max_errors,
                ..bulk_args(1)
            };
            let mut batches = 0;
            let stats = stream_ntriples(reader, &args, |triples| {
                batches += 1;
                if batches == 2 {
                    Err("test write failure".into())
                } else {
                    all_executed(triples)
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
