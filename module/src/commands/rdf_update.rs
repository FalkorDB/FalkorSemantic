//! RDF.UPDATE Command Implementation
//!
//! Executes SPARQL Update requests against a `FalkorDB` graph.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write;
use std::time::Duration;

use falkorsemantic_mapper::graph::{
    escape_cypher_identifier, escape_cypher_literal, sanitize_identifier, Writes,
    MAX_INDEXED_BYTES, NAMED_STATEMENT_TYPE,
};
use falkorsemantic_mapper::query::{
    id_set, is_in_ids, CypherQuery, QueryConfig, QueryExecutor, QueryResult, SparqlToCypher,
};
use falkorsemantic_mapper::Mapper;
use falkorsemantic_parser::formats::{with_limits, DocumentLimits};
use falkorsemantic_parser::rdf::{
    BlankNode, GraphName, Iri, Literal, Object, Quad, Subject, Triple, MAX_TERM_DEPTH,
};
use falkorsemantic_parser::results::{Binding, Term};
use falkorsemantic_parser::sparql::{
    QuadTemplate, Query, TermPattern, TriplePattern, UpdateOperation, UpdateTarget,
};
use falkorsemantic_parser::SparqlParser;
use valkey_module::{Context, ValkeyError, ValkeyResult, ValkeyString, ValkeyValue};

use super::indexes::ensure_indexes;
use super::jsonld_contexts::Contexts;
use super::rdf_delete::{
    delete_matched, list_owners, remove_arrays, reply_rows, statistic, Cleanup, RDF_FIRST, RDF_REST,
};
use super::rdf_graph::{check_registration_permissions, is_registered, register_graph};
use super::rdf_insert::{blank_node_scope, parse_document, quad_writes, write_joined};
use super::rdf_query::RedisCypherExecutor;
use super::remote::{Allowed, Downloads, Purpose};
use super::scheduling::{run_in_background, Task};
use super::service::Failure;
use super::utils::{
    call, call_replicated, check_command_permissions, is_falkordb_timeout, remove_empty_graph,
    validate_graph_key, WorkingCopy,
};

/// The statements that one operation can delete or insert, which are all kept in memory. All `LOAD`
/// operations of a request share this.
const MAX_STATEMENTS: usize = 1_000_000;
/// The size of the terms in these statements. All data and documents of a request share this, as they
/// are kept until the first operation runs.
const MAX_STATEMENT_BYTES: usize = 256 * 1024 * 1024;
/// The statements to delete in one query.
const DELETE_BATCH: usize = 1_000;
/// The statements of one subject to delete by comparing them in Cypher.
const MAX_COMPARED: usize = 32;
/// The types of relationships to name in one query.
const MAX_TYPES: usize = 32;
/// The statements of one subject to insert in one query, whose size the mapper limits.
const MAX_SUBJECT_STATEMENTS: usize = 200;
/// Whether the relationship `r` is an RDF statement, and not one of another application
pub(super) const IS_STATEMENT: &str = "typeOf(r.predicate) = 'String'";
/// The Cypher that returns a statement `r` with its object `o` in the form of [`statement_key`]
const RETURNED_STATEMENT: &str = "r.predicate, coalesce(r.graph, ''), \
    coalesce(CASE WHEN o:Literal THEN o.value ELSE o.uri END, ''), \
    CASE WHEN o:Literal THEN coalesce(o.datatype, '') ELSE '' END, \
    CASE WHEN o:Literal THEN toLower(coalesce(o.language, '')) ELSE '' END";

/// An operation that is ready to run, so that no error of the request is left.
pub(super) enum Step {
    /// New statements without stored nodes
    Insert(Writes),
    Delete(Vec<Quad>),
    Modify {
        delete: Vec<QuadTemplate>,
        insert: Vec<QuadTemplate>,
        solutions: Box<CypherQuery>,
    },
    Clear {
        target: UpdateTarget,
        before_copy: bool,
    },
    Create {
        graph: String,
        silent: bool,
    },
    /// `LOAD` before the download, which gives a [`Step::Insert`]
    Load {
        source: String,
        graph: Option<String>,
        silent: bool,
    },
    /// `LOAD SILENT` that failed
    Nothing,
}

struct UpdateArgs {
    graph_key: String,
    update: String,
    timeout: Option<Duration>,
    atomic: bool,
    create: bool,
    using: Vec<String>,
    using_named: Vec<String>,
}

impl UpdateArgs {
    fn parse(args: &[ValkeyString]) -> Result<Self, ValkeyError> {
        let text = |index: usize| -> Result<String, ValkeyError> {
            Ok(args[index].try_as_str()?.to_string())
        };
        if args.len() < 3 {
            return Err(ValkeyError::WrongArity);
        }
        let mut timeout = None;
        let mut atomic = false;
        let mut create = false;
        let (mut using, mut using_named) = (Vec::new(), Vec::new());
        let mut index = 3;
        while index < args.len() {
            let option = text(index)?;
            if option.eq_ignore_ascii_case("ATOMIC") {
                atomic = true;
            } else if option.eq_ignore_ascii_case("CREATE") {
                create = true;
            } else if option.eq_ignore_ascii_case("TIMEOUT") && index + 1 < args.len() {
                index += 1;
                let value = text(index)?;
                let millis = value.parse().map_err(|_| {
                    ValkeyError::String(format!(
                        "Invalid timeout value '{value}'. Must be integer milliseconds"
                    ))
                })?;
                timeout = Some(Duration::from_millis(millis));
            } else if option.eq_ignore_ascii_case("USING") && index + 1 < args.len() {
                index += 1;
                using.push(text(index)?);
            } else if option.eq_ignore_ascii_case("USING_NAMED") && index + 1 < args.len() {
                index += 1;
                using_named.push(text(index)?);
            } else {
                return Err(ValkeyError::Str(
                    "Usage: RDF.UPDATE <graph> <sparql_update> [TIMEOUT <ms>] [ATOMIC] [CREATE] \
                     [USING <iri> ...] [USING_NAMED <iri> ...]",
                ));
            }
            index += 1;
        }
        Ok(Self {
            graph_key: text(1)?,
            update: text(2)?,
            timeout,
            atomic,
            create,
            using,
            using_named,
        })
    }
}

/// Also returns how many bytes the statements of `LOAD` can have.
pub(super) fn prepare(
    update: &str,
    using: &[String],
    using_named: &[String],
) -> Result<(Vec<Step>, usize), ValkeyError> {
    let parser = SparqlParser::new();
    let operations = if using.is_empty() && using_named.is_empty() {
        parser.parse_update(update)
    } else {
        parser.parse_update_using(update, using, using_named)
    };
    let operations =
        operations.map_err(|e| ValkeyError::String(format!("SPARQL parse error: {e}")))?;
    let mut steps = Vec::new();
    let mut free_bytes = MAX_STATEMENT_BYTES;
    for operation in operations {
        steps.push(match operation {
            UpdateOperation::InsertData(quads) => {
                let scope = blank_node_scope().map_err(ValkeyError::String)?;
                let quads = instantiate(&quads, &[Binding::new()], &scope, &mut free_bytes)?;
                Step::Insert(map_insert(&quads, &HashSet::new())?)
            }
            UpdateOperation::DeleteData(quads) => {
                Step::Delete(instantiate(&quads, &[Binding::new()], "", &mut free_bytes)?)
            }
            UpdateOperation::Modify {
                delete,
                insert,
                solutions,
            } => {
                let solutions = SparqlToCypher::new()
                    .translate(&Query::Select(*solutions))
                    .map_err(|e| ValkeyError::String(format!("Translation error: {e}")))?;
                Step::Modify {
                    delete,
                    insert,
                    solutions: Box::new(solutions),
                }
            }
            UpdateOperation::Clear {
                target,
                before_copy,
            } => Step::Clear {
                target,
                before_copy,
            },
            UpdateOperation::Create { graph, silent } => Step::Create {
                graph: graph.iri,
                silent,
            },
            UpdateOperation::Load {
                source,
                graph,
                silent,
            } => match Allowed::from_env().check(&source.iri) {
                Ok(()) => Step::Load {
                    source: source.iri,
                    graph: graph.map(|graph| graph.iri),
                    silent,
                },
                Err(_) if silent => Step::Nothing,
                Err(error) => return Err(ValkeyError::String(format!("LOAD error: {error}"))),
            },
        });
    }
    Ok((steps, free_bytes))
}

/// Get and parse the document of each `LOAD`. Must run without the server's lock.
fn load_documents(
    steps: Vec<Step>,
    mut free_bytes: usize,
    timeout: Option<Duration>,
) -> Result<Vec<Step>, ValkeyError> {
    let mut free_statements = MAX_STATEMENTS;
    let downloads = RefCell::new(Downloads::new(timeout));
    let contexts = Contexts::with_downloads(&downloads);
    let mut load = |source: &str, graph: Option<String>| -> Result<Step, Failure> {
        let document = downloads.borrow_mut().get(source, Purpose::Data)?;
        let scope = blank_node_scope().map_err(Failure::Other)?;
        let limits = DocumentLimits {
            term_bytes: free_bytes,
            statements: free_statements,
        };
        let quads = with_limits(limits, || {
            parse_document(&document, &scope, &contexts, free_bytes)
        });
        // The time can also end for a context of the document.
        let (mut quads, left_out) = quads.map_err(|error| {
            if error.ends_with(&String::from(Failure::Timeout)) {
                Failure::Timeout
            } else {
                Failure::Other(error)
            }
        })?;
        // Each statement gets a copy of the name of the graph.
        let names = graph.as_ref().map_or(0, String::len);
        let bytes = quads.iter().map(quad_bytes).sum::<usize>();
        let bytes = bytes.saturating_add(names.saturating_mul(quads.len()));
        let (Some(bytes_left), Some(statements_left)) = (
            free_bytes.checked_sub(bytes),
            free_statements.checked_sub(quads.len() + left_out),
        ) else {
            return Err(Failure::Other(format!(
                "the documents and data of a request can have at most {} MiB with the names of \
                 their graphs, and its documents {MAX_STATEMENTS} statements",
                MAX_STATEMENT_BYTES / (1024 * 1024)
            )));
        };
        if let Some(graph) = graph {
            for quad in &mut quads {
                if !quad.is_default_graph() {
                    return Err(Failure::Other(
                        "the document has named graphs, so INTO GRAPH cannot be used".into(),
                    ));
                }
                quad.graph = Some(GraphName::Iri(Iri::new_unchecked(graph.clone())));
            }
        }
        let mut seen = HashSet::new();
        let is_new: Vec<_> = quads.iter().map(|quad| seen.insert(quad)).collect();
        let mut is_new = is_new.into_iter();
        quads.retain(|_| is_new.next().unwrap_or(true));
        let writes = map_insert(&quads, &HashSet::new());
        let writes = writes.map_err(|error| Failure::Other(error.to_string()))?;
        (free_bytes, free_statements) = (bytes_left, statements_left);
        Ok(Step::Insert(writes))
    };
    steps
        .into_iter()
        .map(|step| {
            let Step::Load {
                source,
                graph,
                silent,
            } = step
            else {
                return Ok(step);
            };
            match load(&source, graph) {
                Ok(step) => Ok(step),
                Err(_) if silent => Ok(Step::Nothing),
                Err(Failure::Timeout) => Err(ValkeyError::String(format!(
                    "TIMEOUT LOAD <{source}> did not get the document in time"
                ))),
                Err(Failure::Other(error)) => Err(ValkeyError::String(format!(
                    "LOAD error: <{source}>: {error}"
                ))),
            }
        })
        .collect()
}

/// The statements of templates for each solution, without those that have an unbound variable
/// or a term that RDF does not allow in its place. Their size is taken from `free_bytes`.
fn instantiate(
    templates: &[QuadTemplate],
    solutions: &[Binding],
    scope: &str,
    free_bytes: &mut usize,
) -> Result<Vec<Quad>, ValkeyError> {
    // Also bounds the work for templates that give no statement.
    if templates.len().saturating_mul(solutions.len()) > MAX_STATEMENTS {
        return Err(ValkeyError::String(format!(
            "An operation can use its templates at most {MAX_STATEMENTS} times. Limit the results \
             of WHERE, or use fewer templates"
        )));
    }
    let mut seen = HashSet::new();
    let mut quads = Vec::new();
    for (row, solution) in solutions.iter().enumerate() {
        for template in templates {
            let blank = |label: &str| BlankNode::new(format!("{scope}_{row}_{label}"));
            let quad = || {
                let graph = match &template.graph {
                    None => None,
                    Some(graph) => Some(match instantiate_term(graph, solution, &blank)? {
                        Term::Iri(iri) => GraphName::Iri(iri),
                        Term::BlankNode(node) => GraphName::BlankNode(node),
                        Term::Literal(_) | Term::Triple(_) => return None,
                    }),
                };
                let triple = instantiate_triple(&template.triple, solution, &blank)?;
                Some(Quad::new(triple, graph))
            };
            if let Some(quad) = quad() {
                if seen.contains(&quad) {
                    continue;
                }
                if quad.triple.nesting() > MAX_TERM_DEPTH {
                    return Err(ValkeyError::String(format!(
                        "Triple terms are nested more than {MAX_TERM_DEPTH} levels deep"
                    )));
                }
                *free_bytes = free_bytes.checked_sub(quad_bytes(&quad)).ok_or_else(|| {
                    ValkeyError::String(format!(
                        "The statements of an operation, and all data of a request, can have at \
                         most {} MiB",
                        MAX_STATEMENT_BYTES / (1024 * 1024)
                    ))
                })?;
                seen.insert(quad.clone());
                quads.push(quad);
            }
        }
    }
    Ok(quads)
}

fn instantiate_triple(
    template: &TriplePattern,
    solution: &Binding,
    blank: &dyn Fn(&str) -> BlankNode,
) -> Option<Triple> {
    let subject = match instantiate_term(&template.subject, solution, blank)? {
        Term::Iri(iri) => Subject::Iri(iri),
        Term::BlankNode(node) => Subject::BlankNode(node),
        Term::Literal(_) | Term::Triple(_) => return None,
    };
    let Term::Iri(predicate) = instantiate_term(&template.predicate, solution, blank)? else {
        return None;
    };
    let object: Object = instantiate_term(&template.object, solution, blank)?.into();
    Some(Triple::new(subject, predicate, object))
}

/// The term of a template for a solution, or `None` if a variable is unbound or a triple term
/// has a part that RDF does not allow
fn instantiate_term(
    template: &TermPattern,
    solution: &Binding,
    blank: &dyn Fn(&str) -> BlankNode,
) -> Option<Term> {
    Some(match template {
        TermPattern::Variable(variable) => solution.get(&variable.name)?.clone(),
        TermPattern::NamedNode(node) => Term::Iri(Iri::new_unchecked(node.iri.clone())),
        TermPattern::BlankNode(label) => Term::BlankNode(blank(label)),
        TermPattern::Triple(triple) => {
            Term::Triple(Box::new(instantiate_triple(triple, solution, blank)?))
        }
        TermPattern::Literal(literal) => {
            let value = literal.value.as_str();
            Term::Literal(match (&literal.language, &literal.datatype) {
                (Some(language), _) => Literal::with_language(value, language.clone()).ok()?,
                (None, Some(datatype)) => {
                    Literal::with_datatype(value, Iri::new_unchecked(datatype.clone()))
                }
                (None, None) => Literal::new(value),
            })
        }
    })
}

/// The size of the text in a statement.
fn quad_bytes(quad: &Quad) -> usize {
    let graph = match &quad.graph {
        None => 0,
        Some(GraphName::Iri(iri)) => iri.as_str().len(),
        Some(GraphName::BlankNode(node)) => node.label().len(),
    };
    quad.triple.text_len() + graph
}

fn blank_uri(node: &BlankNode) -> String {
    format!("_:{}", node.label())
}

pub(super) fn quoted(text: &str) -> String {
    format!("'{}'", escape_cypher_literal(text))
}

fn object_key(object: &Object) -> [String; 3] {
    match object {
        Object::Iri(iri) => [iri.as_str().into(), String::new(), String::new()],
        Object::BlankNode(node) => [blank_uri(node), String::new(), String::new()],
        Object::Triple(triple) => [triple.term_key(), String::new(), String::new()],
        Object::Literal(literal) => [
            literal.value().into(),
            literal.datatype().as_str().into(),
            literal
                .language_tag()
                .unwrap_or_default()
                .to_ascii_lowercase(),
        ],
    }
}

/// The predicate, graph and object of a statement. The default graph is an empty text, and
/// so is the datatype of an object that is no literal.
fn statement_key(quad: &Quad) -> [String; 5] {
    let [value, datatype, language] = object_key(&quad.triple.object);
    let graph = match &quad.graph {
        None => String::new(),
        Some(GraphName::Iri(iri)) => iri.as_str().into(),
        Some(GraphName::BlankNode(node)) => blank_uri(node),
    };
    let predicate = quad.triple.predicate.as_str().into();
    [predicate, graph, value, datatype, language]
}

fn texts<const N: usize>(row: &[ValkeyValue]) -> Option<[String; N]> {
    let texts: Option<Vec<_>> = row
        .iter()
        .map(|text| match text {
            ValkeyValue::SimpleString(text) | ValkeyValue::BulkString(text) => Some(text.clone()),
            _ => None,
        })
        .collect();
    texts?.try_into().ok()
}

fn changes_lists(quads: &[&Quad]) -> bool {
    quads.iter().any(|quad| {
        quad.graph.is_none() && [RDF_FIRST, RDF_REST].contains(&quad.triple.predicate.as_str())
    })
}

/// The types of the relationships of these statements. To follow relationships of all types takes
/// `FalkorDB` far longer, but it has to compile a query for each combination of types.
fn relationship_types<'a>(quads: impl Iterator<Item = &'a Quad>) -> String {
    let mut types = BTreeSet::new();
    for quad in quads {
        // Old relationships of named graphs also have the type of their predicate.
        types.insert(sanitize_identifier(quad.triple.predicate.local_name()));
        if quad.graph.is_some() {
            types.insert(NAMED_STATEMENT_TYPE.into());
        }
    }
    if types.len() > MAX_TYPES {
        return String::new();
    }
    let types: Vec<_> = types
        .iter()
        .map(|name| escape_cypher_identifier(name))
        .collect();
    format!(":{}", types.join("|"))
}

fn delete_quads(ctx: &Context, key: &str, quads: &[Quad]) -> Result<i64, ValkeyError> {
    let mut deleted = 0;
    // A label for the subject lets FalkorDB use an index.
    for label in ["Resource", "BlankNode"] {
        let mut subjects: BTreeMap<String, Vec<&Quad>> = BTreeMap::new();
        for quad in quads {
            let (subject, of_label) = match &quad.triple.subject {
                Subject::Iri(iri) => (iri.as_str().to_string(), "Resource"),
                Subject::BlankNode(node) => (blank_uri(node), "BlankNode"),
            };
            if label == of_label {
                subjects.entry(subject).or_default().push(quad);
            }
        }
        let (many, few): (Vec<_>, Vec<_>) = subjects.into_iter().partition(|(subject, quads)| {
            quads.len() > MAX_COMPARED || subject.len() > MAX_INDEXED_BYTES
        });
        for (subject, quads) in many {
            deleted += delete_from_subject(ctx, key, label, &subject, &quads)?;
        }
        let few: Vec<_> = few
            .iter()
            .flat_map(|(subject, quads)| quads.iter().map(move |quad| (subject, *quad)))
            .collect();
        for batch in few.chunks(DELETE_BATCH) {
            let rows: Vec<_> = batch
                .iter()
                .map(|(subject, quad)| {
                    let key = statement_key(quad).map(|text| quoted(&text));
                    format!("[{},{}]", quoted(subject), key.join(","))
                })
                .collect();
            let params = format!("CYPHER quads=[{}] ", rows.join(","));
            let types = relationship_types(batch.iter().map(|(_, quad)| *quad));
            let matched = format!(
                "UNWIND $quads AS quad MATCH (s:{label} {{uri: quad[0]}})-[r{types}]->(o) \
                 WHERE r.predicate = quad[1] AND coalesce(r.graph, '') = quad[2] \
                 AND CASE WHEN quad[4] = '' THEN NOT o:Literal AND o.uri = quad[3] \
                 ELSE o:Literal AND o.value = quad[3] AND o.datatype = quad[4] \
                 AND toLower(coalesce(o.language, '')) = quad[5] END \
                 WITH DISTINCT s, r, o"
            );
            let quads: Vec<_> = batch.iter().map(|(_, quad)| *quad).collect();
            let lists = changes_lists(&quads);
            deleted += delete_matched(ctx, key, &params, &matched, lists, Cleanup::Endpoints)?.0;
        }
    }
    Ok(deleted)
}

/// What to add to a property that is compared with a long text. An index cannot find that, and the
/// expression prevents its use.
const fn without_index(is_long: bool) -> &'static str {
    if is_long {
        " + ''"
    } else {
        ""
    }
}

/// Delete many statements of one subject, or those of one with a long IRI. Cypher would compare each with all statements that
/// the subject has, so read these once and find the ones to delete here.
fn delete_from_subject(
    ctx: &Context,
    key: &str,
    label: &str,
    subject: &str,
    quads: &[&Quad],
) -> Result<i64, ValkeyError> {
    let wanted: HashSet<_> = quads.iter().map(|quad| statement_key(quad)).collect();
    let predicates: BTreeSet<_> = quads
        .iter()
        .map(|quad| quoted(quad.triple.predicate.as_str()))
        .collect();
    let predicates: Vec<_> = predicates.into_iter().collect();
    // Comparing every statement with many predicates takes longer than returning it.
    let (params, condition) = if predicates.len() > MAX_COMPARED {
        (String::new(), IS_STATEMENT)
    } else {
        let params = format!("predicates=[{}]", predicates.join(","));
        (params, "r.predicate IN $predicates")
    };
    let no_index = without_index(subject.len() > MAX_INDEXED_BYTES);
    let query = format!(
        "CYPHER subject={} {params} MATCH (s:{label})-[r]->(o) \
         WHERE s.uri{no_index} = $subject AND {condition} RETURN id(s), id(r), {RETURNED_STATEMENT}",
        quoted(subject)
    );
    let rows = reply_rows(call(ctx, "GRAPH.RO_QUERY", &[key, &query])?, |row| {
        let [ValkeyValue::Integer(subject), ValkeyValue::Integer(edge), statement @ ..] = row
        else {
            return None;
        };
        Some((*subject, *edge, texts::<5>(statement)?))
    })?;
    let mut subjects = BTreeSet::new();
    let mut edges = Vec::new();
    for (subject, edge, statement) in rows {
        if wanted.contains(&statement) {
            subjects.insert(subject);
            edges.push(edge);
        }
    }
    if edges.is_empty() {
        return Ok(0);
    }
    let subjects: Vec<_> = subjects.iter().map(ToString::to_string).collect();
    let params = format!(
        "CYPHER subjects=[{}] edges={} ",
        subjects.join(","),
        id_set(edges)
    );
    let matched = format!(
        "UNWIND $subjects AS subject MATCH (s)-[r]->(o) WHERE id(s) = subject AND {} \
         WITH DISTINCT s, r, o",
        is_in_ids("r", "$edges")
    );
    let lists = changes_lists(quads);
    Ok(delete_matched(ctx, key, &params, &matched, lists, Cleanup::Endpoints)?.0)
}

/// The writes that insert `quads`. `stored` has the blank nodes of the graph, whose
/// lists can have more statements than these.
fn map_insert(quads: &[Quad], stored: &HashSet<String>) -> Result<Writes, ValkeyError> {
    let mapper = Mapper::with_max_subject_triples(MAX_SUBJECT_STATEMENTS);
    quad_writes(&mapper, quads, stored).map_err(ValkeyError::String)
}

/// The blank nodes in `quads` that are stored in the graph, as they are not from `scope`.
fn stored_nodes(quads: &[Quad], scope: &str) -> HashSet<String> {
    let mut stored = HashSet::new();
    let mut add = |node: &BlankNode| {
        if !node.label().starts_with(scope) {
            stored.insert(blank_uri(node));
        }
    };
    for quad in quads {
        quad.triple.blank_nodes().into_iter().for_each(&mut add);
    }
    stored
}

/// Remove the arrays of stored lists that `quads` add a statement to.
fn remove_changed_arrays(
    ctx: &Context,
    key: &str,
    quads: &[Quad],
    stored: &HashSet<String>,
) -> Result<(), ValkeyError> {
    let mut added: HashSet<(String, [String; 5])> = quads
        .iter()
        .filter(|quad| changes_lists(&[quad]))
        .filter_map(|quad| match &quad.triple.subject {
            Subject::BlankNode(node) => Some((blank_uri(node), statement_key(quad))),
            Subject::Iri(_) => None,
        })
        .filter(|(node, _)| stored.contains(node))
        .collect();
    let nodes_of = |statements: &HashSet<(String, [String; 5])>| -> String {
        let nodes: BTreeSet<_> = statements.iter().map(|(node, _)| quoted(node)).collect();
        let is_long = nodes.iter().any(|node| node.len() > MAX_INDEXED_BYTES);
        let no_index = without_index(is_long);
        let nodes: Vec<_> = nodes.into_iter().collect();
        format!(
            "UNWIND [{}] AS node MATCH (s:BlankNode) WHERE s.uri{no_index} = node \
             WITH s MATCH (s)-[r]->(o)",
            nodes.join(",")
        )
    };
    if added.is_empty() {
        return Ok(());
    }
    // A statement that is already there changes nothing.
    let query = format!(
        "{} WHERE r.predicate IN ['{RDF_FIRST}', '{RDF_REST}'] RETURN s.uri, {RETURNED_STATEMENT}",
        nodes_of(&added)
    );
    let rows = reply_rows(call(ctx, "GRAPH.RO_QUERY", &[key, &query])?, |row| {
        Some((texts::<1>(row.get(..1)?)?, texts::<5>(row.get(1..)?)?))
    })?;
    for ([node], statement) in rows {
        added.remove(&(node, statement));
    }
    if added.is_empty() {
        return Ok(());
    }
    let owners = list_owners(ctx, key, &nodes_of(&added))?;
    if !owners.is_empty() {
        let query = format!("{}RETURN removed", remove_arrays(&owners));
        call_replicated(ctx, "GRAPH.QUERY", &[key, &query])?;
    }
    Ok(())
}

fn insert(ctx: &Context, key: &str, writes: &Writes) -> Result<i64, ValkeyError> {
    if let Some(inserted) = write_joined(ctx, key, writes) {
        return Ok(inserted);
    }
    let mut inserted = 0;
    if !writes.statements.is_empty() {
        ensure_indexes(ctx, key)?;
    }
    for statement in &writes.statements {
        let reply = call_replicated(ctx, "GRAPH.QUERY", &[key, statement])?;
        inserted += statistic(&reply, "Relationships created:");
    }
    Ok(inserted)
}

pub(super) fn clear(ctx: &Context, key: &str, target: &UpdateTarget) -> Result<i64, ValkeyError> {
    let mut params = String::new();
    // Queries tell named graphs by the type too. Without it, this would read the default graph.
    let not_named = format!(" AND type(r) <> '{NAMED_STATEMENT_TYPE}'");
    let (relationship, condition) = match target {
        UpdateTarget::Graph(graph) => {
            write!(params, "CYPHER graph={} ", quoted(&graph.iri)).unwrap();
            (named_relationship(), " AND r.graph = $graph")
        }
        UpdateTarget::Default => ("r".to_owned(), &*not_named),
        UpdateTarget::Named => (named_relationship(), ""),
        UpdateTarget::All => ("r".to_owned(), ""),
    };
    let matched = format!("MATCH (s)-[{relationship}]->(o) WHERE {IS_STATEMENT}{condition}");
    let lists = matches!(target, UpdateTarget::Default | UpdateTarget::All);
    Ok(delete_matched(ctx, key, &params, &matched, lists, Cleanup::Endpoints)?.0)
}

/// The relationship `r` of a statement in a named graph
pub(super) fn named_relationship() -> String {
    format!("r:`{NAMED_STATEMENT_TYPE}`")
}

/// Whether the graph has a statement, or its named graph `name` if there is one.
fn has_statements(ctx: &Context, key: &str, name: Option<&str>) -> Result<bool, ValkeyError> {
    let (params, relationship, condition) = name.map_or_else(
        || (String::new(), "r".to_owned(), ""),
        |name| {
            let params = format!("CYPHER graph={} ", quoted(name));
            (params, named_relationship(), " AND r.graph = $graph")
        },
    );
    let query = format!(
        "{params}MATCH ()-[{relationship}]->() WHERE {IS_STATEMENT}{condition} RETURN 1 LIMIT 1"
    );
    // Every user of this command can run `GRAPH.QUERY`, but not always `GRAPH.RO_QUERY`.
    let rows = reply_rows(call(ctx, "GRAPH.QUERY", &[key, &query])?, |_| Some(()))?;
    Ok(!rows.is_empty())
}

/// The changes of a [`Step::Modify`].
struct Changes {
    delete: Vec<Quad>,
    insert: Vec<Quad>,
    /// The nodes of `insert` that the graph has
    stored: HashSet<String>,
    /// How to write `insert`
    writes: Writes,
}

impl Changes {
    /// Read the solutions of a step. All errors that this module can find come from here, before
    /// the first write.
    fn of(
        ctx: &Context,
        key: &str,
        step: &Step,
        timeout: Option<Duration>,
    ) -> Result<Option<Self>, ValkeyError> {
        let Step::Modify {
            delete,
            insert,
            solutions,
        } = step
        else {
            return Ok(None);
        };
        let mut config = QueryConfig::default();
        if let Some(timeout) = timeout {
            config = config.with_timeout(timeout);
        }
        let executor = QueryExecutor::with_config(RedisCypherExecutor::new(ctx, key), config);
        let solutions = match executor.execute(solutions) {
            QueryResult::Select(results) => results.bindings,
            QueryResult::Error(error) => {
                return Err(ValkeyError::String(format!("Query error: {error}")))
            }
            _ => return Err(ValkeyError::Str("Unexpected result of an update pattern")),
        };
        let scope = blank_node_scope().map_err(ValkeyError::String)?;
        // Both use the solutions from before the operation.
        let insert = instantiate(insert, &solutions, &scope, &mut { MAX_STATEMENT_BYTES })?;
        let delete = instantiate(delete, &solutions, "", &mut { MAX_STATEMENT_BYTES })?;
        let stored = stored_nodes(&insert, &scope);
        let writes = map_insert(&insert, &stored)?;
        Ok(Some(Self {
            delete,
            insert,
            stored,
            writes,
        }))
    }

    fn apply(&self, ctx: &Context, key: &str) -> Result<(i64, i64), ValkeyError> {
        let deleted = delete_quads(ctx, key, &self.delete)?;
        remove_changed_arrays(ctx, key, &self.insert, &self.stored)?;
        Ok((deleted, insert(ctx, key, &self.writes)?))
    }
}

/// Run one step that has no [`Changes`]. Returns the numbers of statements deleted and inserted.
fn run(ctx: &Context, key: &str, step: &Step) -> Result<(i64, i64), ValkeyError> {
    match step {
        Step::Nothing | Step::Modify { .. } => Ok((0, 0)),
        Step::Load { source, .. } => Err(ValkeyError::String(format!(
            "<{source}> was not downloaded"
        ))),
        Step::Insert(writes) => Ok((0, insert(ctx, key, writes)?)),
        Step::Delete(quads) => Ok((delete_quads(ctx, key, quads)?, 0)),
        Step::Clear { target, .. } => Ok((clear(ctx, key, target)?, 0)),
        Step::Create { graph, silent } => {
            if !silent && has_statements(ctx, key, Some(graph))? {
                return Err(ValkeyError::String(format!(
                    "Graph <{graph}> already exists"
                )));
            }
            Ok((0, 0))
        }
    }
}

/// What an error of a step means for the changes
pub(super) enum Effect {
    /// The changes until then stay.
    Partial,
    /// There is no change, in the words for the client.
    Unchanged(String),
}

impl Effect {
    /// The error of an update after the error of a step. Its first word is a code that clients can
    /// rely on. After `PARTIAL`, the error of the step starts after the first `: ` and has its own code.
    fn error(&self, step: usize, steps: usize, error: &ValkeyError) -> ValkeyError {
        let timeout = if is_falkordb_timeout(error) {
            "TIMEOUT "
        } else {
            ""
        };
        let error = format!("{timeout}{error}");
        let (code, effect) = match self {
            Self::Partial => ("PARTIAL ", "changes before the failure stay"),
            Self::Unchanged(effect) if error.starts_with("TIMEOUT ") => ("TIMEOUT ", &**effect),
            Self::Unchanged(effect) => ("", &**effect),
        };
        let error = error.strip_prefix(code).unwrap_or(&error);
        ValkeyError::String(format!(
            "{code}Step {step} of {steps} failed, and {effect}: {error}"
        ))
    }
}

/// Run the steps until one fails. Returns the numbers of statements that the complete steps
/// deleted and inserted. `effect` tells the client what an error means for the changes.
pub(super) fn run_all(
    ctx: &Context,
    key: &str,
    steps: &[Step],
    timeout: Option<Duration>,
    effect: &Effect,
) -> ((i64, i64), Result<(), ValkeyError>) {
    let mut total = (0, 0);
    let mut copied = None;
    for (index, step) in steps.iter().enumerate() {
        let mut run_step = || {
            let changes = match copied.take() {
                Some(changes) => Some(changes),
                None => Changes::of(ctx, key, step, timeout)?,
            };
            if let Step::Clear {
                before_copy: true, ..
            } = step
            {
                // `COPY` must not empty its target if it cannot copy the source.
                copied = Changes::of(ctx, key, &steps[index + 1], timeout)?;
            }
            changes.map_or_else(|| run(ctx, key, step), |changes| changes.apply(ctx, key))
        };
        match run_step() {
            Ok((deleted, inserted)) => total = (total.0 + deleted, total.1 + inserted),
            Err(error) => {
                return (total, Err(effect.error(index + 1, steps.len(), &error)));
            }
        }
    }
    (total, Ok(()))
}

/// Add a new graph to the list of RDF graphs. Like `RDF.INSERT`, an update without a new
/// statement creates no graph, except with `CREATE`.
fn register_or_remove(
    ctx: &Context,
    key: &str,
    inserted: i64,
    created: bool,
) -> Result<(), ValkeyError> {
    // A step that fails can have inserted some statements, and a graph that cannot be read is listed.
    if inserted > 0 || has_statements(ctx, key, None).unwrap_or(true) {
        register_graph(ctx, key)
    } else if created {
        remove_empty_graph(ctx, key)
    } else {
        Ok(())
    }
}

/// RDF.UPDATE command handler
///
/// Syntax: RDF.UPDATE <`graph_key`> <`sparql_update`> [TIMEOUT <ms>] [ATOMIC] [CREATE]
/// [USING <iri> ...] [`USING_NAMED` <iri> ...]
///
/// Errors of the request are found before the first write, and so are those of `LOAD`: a thread
/// gets all documents first, while other clients can work. Each operation sees the changes of
/// those before it. If an operation fails, the changes before the failure stay, except with
/// ATOMIC, which works on a copy of the graph. With CREATE, a graph that does not exist is
/// created even if the update inserts nothing.
///
/// Returns: Array with [`operations`, `statements_deleted`, `statements_inserted`]
pub fn rdf_update(ctx: &Context, args: Vec<ValkeyString>) -> ValkeyResult {
    let args = UpdateArgs::parse(&args)?;
    validate_graph_key(&args.graph_key)?;
    let (steps, free_bytes) = prepare(&args.update, &args.using, &args.using_named)?;
    if !steps.iter().any(|step| matches!(step, Step::Load { .. })) {
        return execute(ctx, &args, &steps);
    }

    // Find errors before another server has work. They are checked again after the download.
    check_target(ctx, &args, &steps)?;
    check_command_permissions(ctx, "GRAPH.QUERY", &[&args.graph_key, ""])?;
    let timeout = args.timeout.or(QueryConfig::default().timeout);
    run_in_background(
        ctx,
        &Task {
            name: "LOAD",
            writes: true,
        },
        move || load_documents(steps, free_bytes, timeout),
        move |ctx, steps| execute(ctx, &args, &steps),
        |reply| reply,
    )
}

/// Whether the graph is registered. If not, the steps must be able to create it.
fn check_target(ctx: &Context, args: &UpdateArgs, steps: &[Step]) -> Result<bool, ValkeyError> {
    let key = args.graph_key.as_str();
    let registered = is_registered(ctx, key)?;
    if !registered {
        let inserts = steps.iter().any(|step| match step {
            Step::Insert(writes) => !writes.statements.is_empty(),
            Step::Modify { insert, .. } => !insert.is_empty(),
            Step::Load { .. } => true,
            Step::Delete(_) | Step::Clear { .. } | Step::Create { .. } | Step::Nothing => false,
        });
        if !inserts && !args.create {
            return Err(ValkeyError::String(format!("Graph '{key}' does not exist")));
        }
        check_registration_permissions(ctx, key)?;
    }
    Ok(registered)
}

fn execute(ctx: &Context, args: &UpdateArgs, steps: &[Step]) -> ValkeyResult {
    let key = args.graph_key.as_str();
    let registered = check_target(ctx, args, steps)?;
    let exists = || !ctx.open_key(&ctx.create_string(key)).is_null();
    let mut created = false;
    let total = if args.atomic {
        let copy = WorkingCopy::new(ctx, key)?;
        let effect = Effect::Unchanged("nothing is changed".into());
        let (total, result) = run_all(ctx, copy.key(), steps, args.timeout, &effect);
        result?;
        // Inserting a statement again can change the property of its subject, which is not counted.
        if total != (0, 0) || args.create || exists() {
            copy.commit()?;
        }
        total
    } else {
        if !registered || (args.create && !exists()) {
            created = !exists();
            // Reading a key that does not exist is an error, and this creates it.
            call_replicated(ctx, "GRAPH.QUERY", &[key, "RETURN 1"])?;
        }
        let (total, result) = run_all(ctx, key, steps, args.timeout, &Effect::Partial);
        if result.is_err() && !registered {
            register_or_remove(ctx, key, total.1, created)?;
        }
        result?;
        total
    };
    if !registered && args.create {
        register_graph(ctx, key)?;
    } else if !registered && exists() {
        register_or_remove(ctx, key, total.1, created)?;
    }
    Ok(ValkeyValue::Array(vec![
        ValkeyValue::Integer(steps.len() as i64),
        ValkeyValue::Integer(total.0),
        ValkeyValue::Integer(total.1),
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_of_steps_have_codes() {
        let unchanged = Effect::Unchanged("nothing is changed".into());
        for (effect, error, expected) in [
            (
                &Effect::Partial,
                "Graph <urn:g> already exists",
                "PARTIAL Step 2 of 3 failed, and changes before the failure stay: \
                 Graph <urn:g> already exists",
            ),
            (
                &Effect::Partial,
                "Query timed out",
                "PARTIAL Step 2 of 3 failed, and changes before the failure stay: \
                 TIMEOUT Query timed out",
            ),
            (
                &unchanged,
                "TIMEOUT Query timeout before execution",
                "TIMEOUT Step 2 of 3 failed, and nothing is changed: Query timeout before execution",
            ),
            (
                &unchanged,
                "Query error: x",
                "Step 2 of 3 failed, and nothing is changed: Query error: x",
            ),
        ] {
            let error = effect.error(2, 3, &ValkeyError::String(error.into()));
            assert_eq!(error.to_string(), expected);
        }
    }
}
