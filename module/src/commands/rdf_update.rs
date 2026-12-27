//! RDF.UPDATE Command Implementation
//!
//! Executes SPARQL Update requests against a `FalkorDB` graph.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write;
use std::time::Duration;

use falkorsemantic_mapper::graph::escape_cypher_literal;
use falkorsemantic_mapper::query::{
    id_set, is_in_ids, CypherQuery, QueryConfig, QueryExecutor, QueryResult, SparqlToCypher,
};
use falkorsemantic_mapper::Mapper;
use falkorsemantic_parser::rdf::{
    BlankNode, GraphName, Iri, Literal, Object, Quad, Subject, Triple,
};
use falkorsemantic_parser::results::{Binding, Term};
use falkorsemantic_parser::sparql::{
    QuadTemplate, Query, TermPattern, UpdateOperation, UpdateTarget,
};
use falkorsemantic_parser::SparqlParser;
use valkey_module::{Context, ValkeyError, ValkeyResult, ValkeyString, ValkeyValue};

use super::rdf_delete::{
    delete_matched, list_owners, remove_arrays, reply_rows, statistic, Cleanup, RDF_FIRST, RDF_REST,
};
use super::rdf_graph::{check_registration_permissions, is_registered, register_graph};
use super::rdf_insert::{blank_node_scope, map_quads};
use super::rdf_query::RedisCypherExecutor;
use super::utils::{call, call_replicated, validate_graph_key};

/// The statements that one operation can delete or insert, which are all kept in memory.
const MAX_STATEMENTS: usize = 1_000_000;
/// The statements to delete in one query.
const DELETE_BATCH: usize = 1_000;
/// The statements of one subject to delete by comparing them in Cypher.
const MAX_COMPARED: usize = 32;

/// An operation that is ready to run, so that no error of the request is left.
enum Step {
    Insert(Vec<QuadTemplate>),
    Delete(Vec<QuadTemplate>),
    Modify {
        delete: Vec<QuadTemplate>,
        insert: Vec<QuadTemplate>,
        solutions: Box<CypherQuery>,
    },
    Clear(UpdateTarget),
    Create {
        graph: String,
        silent: bool,
    },
}

struct UpdateArgs {
    graph_key: String,
    update: String,
    timeout: Option<Duration>,
}

impl UpdateArgs {
    fn parse(args: &[ValkeyString]) -> Result<Self, ValkeyError> {
        let text = |index: usize| -> Result<String, ValkeyError> {
            Ok(args[index].try_as_str()?.to_string())
        };
        let timeout = match args.len() {
            3 => None,
            5 if text(3)?.eq_ignore_ascii_case("TIMEOUT") => {
                let value = text(4)?;
                let timeout = value.parse().map_err(|_| {
                    ValkeyError::String(format!(
                        "Invalid timeout value '{value}'. Must be integer milliseconds"
                    ))
                })?;
                Some(Duration::from_millis(timeout))
            }
            0..=2 => return Err(ValkeyError::WrongArity),
            _ => {
                return Err(ValkeyError::Str(
                    "Usage: RDF.UPDATE <graph> <sparql_update> [TIMEOUT <ms>]",
                ))
            }
        };
        Ok(Self {
            graph_key: text(1)?,
            update: text(2)?,
            timeout,
        })
    }
}

fn prepare(update: &str) -> Result<Vec<Step>, ValkeyError> {
    let operations = SparqlParser::new()
        .parse_update(update)
        .map_err(|e| ValkeyError::String(format!("SPARQL parse error: {e}")))?;
    let mut steps = Vec::new();
    for operation in operations {
        steps.push(match operation {
            UpdateOperation::InsertData(quads) => Step::Insert(quads),
            UpdateOperation::DeleteData(quads) => Step::Delete(quads),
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
            UpdateOperation::Clear(target) => Step::Clear(target),
            UpdateOperation::Create { graph, silent } => Step::Create {
                graph: graph.iri,
                silent,
            },
            // A failure of `LOAD SILENT` is a success without an effect.
            UpdateOperation::Load { silent: true } => continue,
            UpdateOperation::Load { silent: false } => {
                return Err(ValkeyError::Str(
                    "LOAD is not supported. Use RDF.BULK_INSERT for files",
                ))
            }
        });
    }
    Ok(steps)
}

/// The statements of templates for each solution, without those that have an unbound variable
/// or a term that RDF does not allow in its place.
fn instantiate(
    templates: &[QuadTemplate],
    solutions: &[Binding],
    scope: &str,
) -> Result<Vec<Quad>, ValkeyError> {
    let mut seen = HashSet::new();
    let mut quads = Vec::new();
    for (row, solution) in solutions.iter().enumerate() {
        for template in templates {
            let term = |term: &TermPattern| -> Option<Term> {
                Some(match term {
                    TermPattern::Variable(variable) => solution.get(&variable.name)?.clone(),
                    TermPattern::NamedNode(node) => Term::Iri(Iri::new_unchecked(node.iri.clone())),
                    TermPattern::BlankNode(label) => {
                        Term::BlankNode(BlankNode::new(format!("{scope}_{row}_{label}")))
                    }
                    TermPattern::Literal(literal) => {
                        Term::Literal(match (&literal.language, &literal.datatype) {
                            (Some(language), _) => {
                                Literal::with_language(literal.value.as_str(), language.clone())
                                    .ok()?
                            }
                            (None, Some(datatype)) => Literal::with_datatype(
                                literal.value.as_str(),
                                Iri::new_unchecked(datatype.clone()),
                            ),
                            (None, None) => Literal::new(literal.value.as_str()),
                        })
                    }
                })
            };
            let quad = || {
                let subject = match term(&template.triple.subject)? {
                    Term::Iri(iri) => Subject::Iri(iri),
                    Term::BlankNode(node) => Subject::BlankNode(node),
                    Term::Literal(_) => return None,
                };
                let Term::Iri(predicate) = term(&template.triple.predicate)? else {
                    return None;
                };
                let object = match term(&template.triple.object)? {
                    Term::Iri(iri) => Object::Iri(iri),
                    Term::BlankNode(node) => Object::BlankNode(node),
                    Term::Literal(literal) => Object::Literal(literal),
                };
                let graph = match &template.graph {
                    None => None,
                    Some(graph) => Some(match term(graph)? {
                        Term::Iri(iri) => GraphName::Iri(iri),
                        Term::BlankNode(node) => GraphName::BlankNode(node),
                        Term::Literal(_) => return None,
                    }),
                };
                Some(Quad::new(Triple::new(subject, predicate, object), graph))
            };
            if let Some(quad) = quad() {
                if seen.insert(quad.clone()) {
                    quads.push(quad);
                }
                if quads.len() > MAX_STATEMENTS {
                    return Err(ValkeyError::String(format!(
                        "An operation can change at most {MAX_STATEMENTS} statements"
                    )));
                }
            }
        }
    }
    Ok(quads)
}

fn blank_uri(node: &BlankNode) -> String {
    format!("_:{}", node.label())
}

fn quoted(text: &str) -> String {
    format!("'{}'", escape_cypher_literal(text))
}

fn object_key(object: &Object) -> [String; 3] {
    match object {
        Object::Iri(iri) => [iri.as_str().into(), String::new(), String::new()],
        Object::BlankNode(node) => [blank_uri(node), String::new(), String::new()],
        Object::Literal(literal) => [
            literal.value().into(),
            literal.datatype().as_str().into(),
            literal.language().unwrap_or_default().to_ascii_lowercase(),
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

fn changes_lists(quads: &[&Quad]) -> bool {
    quads.iter().any(|quad| {
        quad.graph.is_none() && [RDF_FIRST, RDF_REST].contains(&quad.triple.predicate.as_str())
    })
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
        let (many, few): (Vec<_>, Vec<_>) = subjects
            .into_iter()
            .partition(|(_, quads)| quads.len() > MAX_COMPARED);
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
            let matched = format!(
                "UNWIND $quads AS quad MATCH (s:{label} {{uri: quad[0]}})-[r]->(o) \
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

/// Delete many statements of one subject. Cypher would compare each with all statements that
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
    let query = format!(
        "CYPHER subject={} predicates=[{}] MATCH (s:{label} {{uri: $subject}})-[r]->(o) \
         WHERE r.predicate IN $predicates RETURN id(s), id(r), r.predicate, \
         coalesce(r.graph, ''), coalesce(CASE WHEN o:Literal THEN o.value ELSE o.uri END, ''), \
         CASE WHEN o:Literal THEN coalesce(o.datatype, '') ELSE '' END, \
         toLower(coalesce(o.language, ''))",
        quoted(subject),
        predicates.join(",")
    );
    let rows = reply_rows(call(ctx, "GRAPH.RO_QUERY", &[key, &query])?, |row| {
        let [ValkeyValue::Integer(subject), ValkeyValue::Integer(edge), texts @ ..] = row else {
            return None;
        };
        let texts: Option<Vec<_>> = texts
            .iter()
            .map(|text| match text {
                ValkeyValue::SimpleString(text) | ValkeyValue::BulkString(text) => {
                    Some(text.clone())
                }
                _ => None,
            })
            .collect();
        let statement: [String; 5] = texts?.try_into().ok()?;
        Some((*subject, *edge, statement))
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

fn insert_quads(ctx: &Context, key: &str, quads: &[Quad], scope: &str) -> Result<i64, ValkeyError> {
    // Lists with stored nodes can have more statements than these.
    let mut stored = HashSet::new();
    let mut changed_lists = HashSet::new();
    let fresh = |node: &BlankNode| node.label().starts_with(scope);
    for quad in quads {
        if let Subject::BlankNode(node) = &quad.triple.subject {
            if !fresh(node) {
                stored.insert(blank_uri(node));
                if quad.graph.is_none()
                    && [RDF_FIRST, RDF_REST].contains(&quad.triple.predicate.as_str())
                {
                    changed_lists.insert(quoted(&blank_uri(node)));
                }
            }
        }
        if let Object::BlankNode(node) = &quad.triple.object {
            if !fresh(node) {
                stored.insert(blank_uri(node));
            }
        }
    }
    if !changed_lists.is_empty() {
        let nodes: Vec<_> = changed_lists.into_iter().collect();
        let matched = format!(
            "UNWIND [{}] AS node MATCH (s:BlankNode {{uri: node}})-[r]->(o)",
            nodes.join(",")
        );
        let owners = list_owners(ctx, key, &matched)?;
        if !owners.is_empty() {
            let query = format!("{}RETURN removed", remove_arrays(&owners));
            call_replicated(ctx, "GRAPH.QUERY", &[key, &query])?;
        }
    }

    let statements = map_quads(&Mapper::new(), quads, &stored)
        .map_err(|e| ValkeyError::String(format!("Mapping error: {e}")))?;
    let mut inserted = 0;
    for statement in &statements {
        let reply = call_replicated(ctx, "GRAPH.QUERY", &[key, statement])?;
        inserted += statistic(&reply, "Relationships created:");
    }
    Ok(inserted)
}

fn clear(ctx: &Context, key: &str, target: &UpdateTarget) -> Result<i64, ValkeyError> {
    let mut params = String::new();
    let condition = match target {
        UpdateTarget::Graph(graph) => {
            write!(params, "CYPHER graph={} ", quoted(&graph.iri)).unwrap();
            " AND r.graph = $graph"
        }
        UpdateTarget::Default => " AND r.graph IS NULL",
        UpdateTarget::Named => " AND r.graph IS NOT NULL",
        UpdateTarget::All => "",
    };
    // Relationships without a predicate are not RDF statements.
    let matched = format!("MATCH (s)-[r]->(o) WHERE r.predicate IS NOT NULL{condition}");
    let lists = matches!(target, UpdateTarget::Default | UpdateTarget::All);
    Ok(delete_matched(ctx, key, &params, &matched, lists, Cleanup::Endpoints)?.0)
}

fn graph_has_statements(ctx: &Context, key: &str, graph: &str) -> Result<bool, ValkeyError> {
    let query = format!(
        "CYPHER graph={} MATCH ()-[r]->() WHERE r.graph = $graph RETURN 1 LIMIT 1",
        quoted(graph)
    );
    match call(ctx, "GRAPH.RO_QUERY", &[key, &query])? {
        ValkeyValue::Array(reply) => {
            Ok(matches!(reply.get(1), Some(ValkeyValue::Array(rows)) if !rows.is_empty()))
        }
        _ => Err(ValkeyError::Str("Unexpected reply for a named graph")),
    }
}

/// Run one step. Returns the numbers of statements deleted and inserted.
fn run(
    ctx: &Context,
    key: &str,
    step: &Step,
    timeout: Option<Duration>,
) -> Result<(i64, i64), ValkeyError> {
    let one = [Binding::new()];
    match step {
        Step::Insert(templates) => {
            let scope = blank_node_scope().map_err(ValkeyError::String)?;
            let quads = instantiate(templates, &one, &scope)?;
            Ok((0, insert_quads(ctx, key, &quads, &scope)?))
        }
        Step::Delete(templates) => {
            let quads = instantiate(templates, &one, "")?;
            Ok((delete_quads(ctx, key, &quads)?, 0))
        }
        Step::Modify {
            delete,
            insert,
            solutions,
        } => {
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
            let insert = instantiate(insert, &solutions, &scope)?;
            let delete = instantiate(delete, &solutions, "")?;
            let deleted = delete_quads(ctx, key, &delete)?;
            Ok((deleted, insert_quads(ctx, key, &insert, &scope)?))
        }
        Step::Clear(target) => Ok((clear(ctx, key, target)?, 0)),
        Step::Create { graph, silent } => {
            if !silent && graph_has_statements(ctx, key, graph)? {
                return Err(ValkeyError::String(format!(
                    "Graph <{graph}> already exists"
                )));
            }
            Ok((0, 0))
        }
    }
}

/// RDF.UPDATE command handler
///
/// Syntax: RDF.UPDATE <`graph_key`> <`sparql_update`> [TIMEOUT <ms>]
///
/// Errors of the request are found before the first write. Each operation sees the changes of
/// those before it. If an operation fails, the changes before the failure stay.
///
/// Returns: Array with [`operations`, `statements_deleted`, `statements_inserted`]
pub fn rdf_update(ctx: &Context, args: Vec<ValkeyString>) -> ValkeyResult {
    let args = UpdateArgs::parse(&args)?;
    let key = args.graph_key.as_str();
    validate_graph_key(key)?;
    let steps = prepare(&args.update)?;

    if !is_registered(ctx, key)? {
        let inserts = steps.iter().any(|step| match step {
            Step::Insert(quads) => !quads.is_empty(),
            Step::Modify { insert, .. } => !insert.is_empty(),
            Step::Delete(_) | Step::Clear(_) | Step::Create { .. } => false,
        });
        if !inserts {
            return Err(ValkeyError::String(format!("Graph '{key}' does not exist")));
        }
        check_registration_permissions(ctx, key)?;
        // Reading a key that does not exist is an error, and this creates it.
        call_replicated(ctx, "GRAPH.QUERY", &[key, "RETURN 1"])?;
        register_graph(ctx, key)?;
    }

    let mut total = (0, 0);
    for (index, step) in steps.iter().enumerate() {
        let (deleted, inserted) = run(ctx, key, step, args.timeout).map_err(|error| {
            ValkeyError::String(format!(
                "Operation {} of {} failed, and changes before the failure stay: {error}",
                index + 1,
                steps.len()
            ))
        })?;
        total = (total.0 + deleted, total.1 + inserted);
    }
    Ok(ValkeyValue::Array(vec![
        ValkeyValue::Integer(steps.len() as i64),
        ValkeyValue::Integer(total.0),
        ValkeyValue::Integer(total.1),
    ]))
}
