//! RDF.INSERT Command Implementation
//!
//! Inserts RDF data into a `FalkorDB` graph with support for multiple formats,
//! batch processing, and atomic transactions.

use valkey_module::{Context, ValkeyError, ValkeyResult, ValkeyString, ValkeyValue};

use super::rdf_graph::{check_registration_permissions, is_registered, register_graph};
use super::utils::validate_graph_key;

use falkorsemantic_mapper::Mapper;
use falkorsemantic_parser::formats::{NTriplesReader, TriGReader};
use falkorsemantic_parser::rdf::Triple;
use falkorsemantic_parser::TurtleParser;

/// Supported RDF formats
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RdfFormat {
    /// Turtle format
    Turtle,
    /// N-Triples format
    NTriples,
    /// N-Quads format
    NQuads,
    /// TriG format (Turtle with named graphs)
    TriG,
    /// JSON-LD format (not yet implemented)
    JsonLd,
}

impl RdfFormat {
    /// Parse format from string
    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "turtle" | "ttl" => Some(Self::Turtle),
            "ntriples" | "nt" => Some(Self::NTriples),
            "nquads" | "nq" => Some(Self::NQuads),
            "trig" => Some(Self::TriG),
            "jsonld" | "json-ld" => Some(Self::JsonLd),
            _ => None,
        }
    }

    /// Detect format from content
    fn detect(content: &str) -> Self {
        let trimmed = content.trim();

        // Check for JSON-LD (starts with { or [)
        if trimmed.starts_with('{') || trimmed.starts_with('[') {
            return Self::JsonLd;
        }

        // Check for TriG (GRAPH keyword with braces indicates named graphs)
        for line in trimmed.lines() {
            let line_trimmed = line.trim();
            if line_trimmed.is_empty() || line_trimmed.starts_with('#') {
                continue;
            }
            if line_trimmed.len() > 5 && line_trimmed[..5].eq_ignore_ascii_case("GRAPH") {
                match line_trimmed.as_bytes().get(5) {
                    Some(b' ') | Some(b'\t') => return Self::TriG,
                    _ => {}
                }
            }
        }

        // First pass: scan ALL lines for Turtle-specific indicators
        // This is important because @prefix can appear anywhere in Turtle files
        for line in trimmed.lines() {
            let line = line.trim();

            // Skip empty lines and comments
            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            // Check for Turtle-specific directives anywhere in the file
            if line.starts_with("@prefix")
                || line.starts_with("@base")
                || line.starts_with("PREFIX")
                || line.starts_with("BASE")
            {
                return Self::Turtle;
            }

            // Semicolon or comma syntax is Turtle-specific
            if line.contains(';') || (line.contains(',') && !line.starts_with('<')) {
                return Self::Turtle;
            }

            // Prefixed names (prefix:local) indicate Turtle
            // But exclude N-Triples lines and blank nodes
            if !line.starts_with('<') && !line.starts_with('_') {
                for word in line.split_whitespace() {
                    if word.contains(':')
                        && !word.starts_with('<')
                        && !word.starts_with('"')
                        && !word.starts_with("_:")
                        && !word.starts_with("^^")
                    {
                        return Self::Turtle;
                    }
                }
            }
        }

        // Second pass: check for N-Quads (need 4 components with graph)
        for line in trimmed.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            // N-Quads have 4 components: subject, predicate, object, graph
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 4 && line.ends_with('.') {
                // Check if 4th element looks like a graph (IRI or blank node)
                let fourth = parts.get(3).unwrap_or(&"");
                if fourth.starts_with('<') || fourth.starts_with("_:") {
                    return Self::NQuads;
                }
            }
            break; // Only check first non-empty line for N-Quads
        }

        // Default to N-Triples (simplest format)
        Self::NTriples
    }
}

/// Statistics from an RDF insert operation
#[derive(Debug, Default)]
struct InsertStats {
    /// Number of triples parsed
    triples_parsed: usize,
    /// Number of Cypher statements generated
    statements_generated: usize,
    /// Number of statements executed successfully
    statements_executed: usize,
    /// Number of errors encountered
    errors: usize,
    /// Error messages (if any)
    error_messages: Vec<String>,
}

/// Parse command arguments
struct InsertArgs<'a> {
    graph_key: &'a str,
    data: &'a str,
    format: Option<RdfFormat>,
    atomic: bool,
}

impl<'a> InsertArgs<'a> {
    fn parse(args: &'a [ValkeyString]) -> Result<Self, ValkeyError> {
        // args[0] is the command name
        if args.len() < 3 {
            return Err(ValkeyError::WrongArity);
        }

        let graph_key = args[1]
            .try_as_str()
            .map_err(|_| ValkeyError::String("Invalid graph key".into()))?;
        let data = args[2]
            .try_as_str()
            .map_err(|_| ValkeyError::String("Invalid data".into()))?;

        let mut format = None;
        let mut atomic = false;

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
                "ATOMIC" => {
                    atomic = true;
                }
                _ => {
                    return Err(ValkeyError::String(format!("Unknown argument: {arg}")));
                }
            }
            i += 1;
        }

        Ok(InsertArgs {
            graph_key,
            data,
            format,
            atomic,
        })
    }
}

/// Parse RDF data into triples
fn parse_rdf(data: &str, format: RdfFormat) -> Result<Vec<Triple>, String> {
    match format {
        RdfFormat::Turtle => {
            let mut parser = TurtleParser::new();
            parser.parse(data).map_err(|e| e.to_string())
        }
        RdfFormat::NTriples => {
            let reader = NTriplesReader::new();
            reader.parse_all_str(data).map_err(|e| e.to_string())
        }
        RdfFormat::NQuads => {
            // For now, parse as triples (ignoring graph component)
            // TODO: Implement proper N-Quads support with named graphs
            let reader = NTriplesReader::new();
            reader.parse_all_str(data).map_err(|e| e.to_string())
        }
        RdfFormat::TriG => {
            let reader = TriGReader::new();
            let quads = reader.parse_all_str(data).map_err(|e| e.to_string())?;
            if quads.iter().any(|q| !q.is_default_graph()) {
                log::warn!("Input contains named graphs, which are not yet fully supported. All triples will be inserted into the default graph.");
            }
            Ok(quads.into_iter().map(|q| q.triple).collect())
        }
        RdfFormat::JsonLd => Err("JSON-LD parsing not yet implemented".into()),
    }
}

/// Execute Cypher statements against `FalkorDB`
fn execute_cypher(
    ctx: &Context,
    graph_key: &str,
    statements: &[String],
    atomic: bool,
    triples_parsed: usize,
) -> InsertStats {
    let mut stats = InsertStats {
        triples_parsed,
        statements_generated: statements.len(),
        ..Default::default()
    };

    if statements.is_empty() {
        return stats;
    }

    // Build combined query for atomic execution or individual queries
    let queries: Vec<String> = if atomic {
        // Combine all statements into a single transaction
        let combined = statements.join("\n");
        vec![combined]
    } else {
        statements.to_vec()
    };

    for query in &queries {
        // Execute GRAPH.QUERY command
        let result =
            super::utils::call_replicated(ctx, "GRAPH.QUERY", &[graph_key, query.as_str()]);

        match result {
            Ok(_) => {
                if atomic {
                    stats.statements_executed = statements.len();
                } else {
                    stats.statements_executed += 1;
                }
            }
            Err(e) => {
                stats.errors += 1;
                stats.error_messages.push(format!("Query error: {e:?}"));
                if atomic {
                    // Stop on first error in atomic mode
                    break;
                }
            }
        }
    }

    stats
}

/// RDF.INSERT command handler
///
/// Syntax: RDF.INSERT <`graph_key`> <data> [FORMAT turtle|ntriples|nquads|trig|jsonld] [ATOMIC]
///
/// Arguments:
/// - `graph_key`: The `FalkorDB` graph name to insert into
/// - data: RDF data as a string
/// - FORMAT: Optional format specifier (auto-detected if not provided)
/// - ATOMIC: Optional flag to execute all inserts as a single transaction
///
/// Returns: Array with [`triples_parsed`, `statements_executed`, errors]
pub fn rdf_insert(ctx: &Context, args: Vec<ValkeyString>) -> ValkeyResult {
    // Parse arguments
    let parsed_args = InsertArgs::parse(&args)?;
    validate_graph_key(parsed_args.graph_key)?;

    log::debug!(
        "RDF.INSERT graph={} format={:?} atomic={}",
        parsed_args.graph_key,
        parsed_args.format,
        parsed_args.atomic
    );

    // Detect or use specified format
    let format = parsed_args
        .format
        .unwrap_or_else(|| RdfFormat::detect(parsed_args.data));

    log::debug!("Using format: {format:?}");

    // Parse RDF data
    let triples = match parse_rdf(parsed_args.data, format) {
        Ok(t) => t,
        Err(e) => {
            return Err(ValkeyError::String(format!("Parse error: {e}")));
        }
    };

    let triples_count = triples.len();
    log::debug!("Parsed {triples_count} triples");

    if triples.is_empty() {
        // Return early if no triples
        return Ok(ValkeyValue::Array(vec![
            ValkeyValue::Integer(0),
            ValkeyValue::Integer(0),
            ValkeyValue::Integer(0),
        ]));
    }

    // Map triples to Cypher statements
    let mapper = Mapper::new();
    let statements = match mapper.map_triples(&triples) {
        Ok(s) => s,
        Err(e) => {
            return Err(ValkeyError::String(format!("Mapping error: {e}")));
        }
    };

    log::debug!("Generated {} Cypher statements", statements.len());

    let needs_registration = !statements.is_empty() && !is_registered(ctx, parsed_args.graph_key)?;
    if needs_registration {
        check_registration_permissions(ctx, parsed_args.graph_key)?;
    }

    // Execute Cypher against FalkorDB
    let stats = execute_cypher(
        ctx,
        parsed_args.graph_key,
        &statements,
        parsed_args.atomic,
        triples_count,
    );

    if needs_registration && stats.statements_executed > 0 {
        register_graph(ctx, parsed_args.graph_key).map_err(|error| {
            ValkeyError::String(format!(
                "Graph data was written but registration failed: {error}"
            ))
        })?;
    }

    log::debug!(
        "Insert complete: parsed={}, generated={}, executed={}, errors={}",
        stats.triples_parsed,
        stats.statements_generated,
        stats.statements_executed,
        stats.errors
    );

    // Return statistics as array [triples_parsed, statements_executed, errors]
    Ok(ValkeyValue::Array(vec![
        ValkeyValue::Integer(triples_count as i64),
        ValkeyValue::Integer(stats.statements_executed as i64),
        ValkeyValue::Integer(stats.errors as i64),
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_from_str() {
        assert_eq!(RdfFormat::from_str("turtle"), Some(RdfFormat::Turtle));
        assert_eq!(RdfFormat::from_str("TTL"), Some(RdfFormat::Turtle));
        assert_eq!(RdfFormat::from_str("ntriples"), Some(RdfFormat::NTriples));
        assert_eq!(RdfFormat::from_str("NT"), Some(RdfFormat::NTriples));
        assert_eq!(RdfFormat::from_str("nquads"), Some(RdfFormat::NQuads));
        assert_eq!(RdfFormat::from_str("jsonld"), Some(RdfFormat::JsonLd));
        assert_eq!(RdfFormat::from_str("json-ld"), Some(RdfFormat::JsonLd));
        assert_eq!(RdfFormat::from_str("unknown"), None);
    }

    #[test]
    fn test_format_detection_turtle() {
        let turtle = "@prefix ex: <http://example.org/> .\nex:s ex:p ex:o .";
        assert_eq!(RdfFormat::detect(turtle), RdfFormat::Turtle);

        let turtle2 = "PREFIX ex: <http://example.org/>\nex:s ex:p ex:o .";
        assert_eq!(RdfFormat::detect(turtle2), RdfFormat::Turtle);
    }

    #[test]
    fn test_format_detection_ntriples() {
        let nt = "<http://example.org/s> <http://example.org/p> <http://example.org/o> .";
        assert_eq!(RdfFormat::detect(nt), RdfFormat::NTriples);
    }

    #[test]
    fn test_format_detection_jsonld() {
        let jsonld = r#"{"@context": {}, "@id": "http://example.org/s"}"#;
        assert_eq!(RdfFormat::detect(jsonld), RdfFormat::JsonLd);

        let jsonld_array = r#"[{"@id": "http://example.org/s"}]"#;
        assert_eq!(RdfFormat::detect(jsonld_array), RdfFormat::JsonLd);
    }

    #[test]
    fn test_format_detection_turtle_with_comments() {
        // Turtle file starting with comments, @prefix comes later
        let turtle = r#"
# This is a comment
# Another comment

@prefix ex: <http://example.org/> .
ex:s ex:p ex:o .
"#;
        assert_eq!(RdfFormat::detect(turtle), RdfFormat::Turtle);
    }

    #[test]
    fn test_format_detection_turtle_with_ntriples_style_first() {
        // File starts with N-Triples style but has @prefix later
        let turtle = r#"
# Comment line
<http://example.com/emp134> <http://example.com/hireDate> "2022-11-12" .
<http://example.com/emp134> <http://example.com/familyName> "Smith" .

@prefix ex: <http://example.com/> .
ex:emp134 ex:hireDate "2022-11-12" .
"#;
        assert_eq!(RdfFormat::detect(turtle), RdfFormat::Turtle);
    }

    #[test]
    fn test_format_detection_turtle_semicolon_syntax() {
        // Turtle with semicolon syntax (predicate-object lists)
        let turtle = r#"
<http://example.org/s> <http://example.org/p1> "value1" ;
                       <http://example.org/p2> "value2" .
"#;
        assert_eq!(RdfFormat::detect(turtle), RdfFormat::Turtle);
    }

    #[test]
    fn test_format_detection_turtle_comma_syntax() {
        // Turtle with comma syntax (object lists)
        let turtle = r#"
ex:s ex:p "value1", "value2", "value3" .
"#;
        assert_eq!(RdfFormat::detect(turtle), RdfFormat::Turtle);
    }

    #[test]
    fn test_format_detection_turtle_prefixed_names() {
        // Turtle with prefixed names but no explicit @prefix in content
        let turtle = "ex:subject ex:predicate ex:object .";
        assert_eq!(RdfFormat::detect(turtle), RdfFormat::Turtle);
    }

    #[test]
    fn test_format_detection_turtle_base_directive() {
        let turtle = "@base <http://example.org/> .\n<s> <p> <o> .";
        assert_eq!(RdfFormat::detect(turtle), RdfFormat::Turtle);

        let turtle2 = "BASE <http://example.org/>\n<s> <p> <o> .";
        assert_eq!(RdfFormat::detect(turtle2), RdfFormat::Turtle);
    }

    #[test]
    fn test_format_detection_nquads() {
        // N-Quads with named graph
        let nq = "<http://example.org/s> <http://example.org/p> <http://example.org/o> <http://example.org/graph> .";
        assert_eq!(RdfFormat::detect(nq), RdfFormat::NQuads);

        // N-Quads with blank node graph
        let nq2 = "<http://example.org/s> <http://example.org/p> \"value\" _:graph .";
        assert_eq!(RdfFormat::detect(nq2), RdfFormat::NQuads);
    }

    #[test]
    fn test_format_detection_pure_ntriples() {
        // Pure N-Triples without any Turtle features
        let nt = r#"
<http://example.org/s1> <http://example.org/p> <http://example.org/o1> .
<http://example.org/s2> <http://example.org/p> <http://example.org/o2> .
<http://example.org/s3> <http://example.org/p> "literal value" .
"#;
        assert_eq!(RdfFormat::detect(nt), RdfFormat::NTriples);
    }

    #[test]
    fn test_format_detection_empty_and_comments_only() {
        // Empty content defaults to N-Triples
        assert_eq!(RdfFormat::detect(""), RdfFormat::NTriples);

        // Comments only defaults to N-Triples
        let comments = "# Just a comment\n# Another comment\n";
        assert_eq!(RdfFormat::detect(comments), RdfFormat::NTriples);
    }

    #[test]
    fn test_parse_turtle() {
        let turtle = r#"
            @prefix ex: <http://example.org/> .
            ex:subject ex:predicate ex:object .
        "#;
        let triples = parse_rdf(turtle, RdfFormat::Turtle).unwrap();
        assert_eq!(triples.len(), 1);
    }

    #[test]
    fn test_parse_ntriples() {
        let nt = "<http://example.org/s> <http://example.org/p> <http://example.org/o> .";
        let triples = parse_rdf(nt, RdfFormat::NTriples).unwrap();
        assert_eq!(triples.len(), 1);
    }

    #[test]
    fn test_parse_turtle_with_late_prefix() {
        // This is the problematic case from learnrdf.ttl
        let turtle = r#"
# Comments at the start

<http://example.com/emp134> <http://example.com/hireDate> "2022-11-12" .

@prefix ex: <http://example.com/> .
ex:emp134 ex:familyName "Smith" .
"#;
        // Should detect as Turtle and parse successfully
        let format = RdfFormat::detect(turtle);
        assert_eq!(format, RdfFormat::Turtle);

        let triples = parse_rdf(turtle, format).unwrap();
        assert_eq!(triples.len(), 2);
    }
}
