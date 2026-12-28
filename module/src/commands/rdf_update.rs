//! RDF.UPDATE Command Implementation
//!
//! Executes SPARQL Update requests against a `FalkorDB` graph.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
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
use super::utils::{call, call_replicated, remove_empty_graph, validate_graph_key};

/// The statements that one operation can delete or insert, which are all kept in memory.
const MAX_STATEMENTS: usize = 1_000_000;
/// The statements to delete in one query.
const DELETE_BATCH: usize = 1_000;
/// The statements of one subject to delete by comparing them in Cypher.
const MAX_COMPARED: usize = 32;
/// The statements of one subject to insert in one query, whose size the mapper limits.
const MAX_SUBJECT_STATEMENTS: usize = 200;
/// The Cypher that returns a statement `r` with its object `o` in the form of [`statement_key`]
const RETURNED_STATEMENT: &str = "r.predicate, coalesce(r.graph, ''), \
    coalesce(CASE WHEN o:Literal THEN o.value ELSE o.uri END, ''), \
    CASE WHEN o:Literal THEN coalesce(o.datatype, '') ELSE '' END, \
    toLower(coalesce(o.language, ''))";

/// An operation that is ready to run, so that no error of the request is left.
enum Step {
    /// The Cypher statements for new statements without stored nodes
    Insert(Vec<String>),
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
    /// `LOAD SILENT`, which fails without an effect
    Nothing,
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
            UpdateOperation::InsertData(quads) => {
                let scope = blank_node_scope().map_err(ValkeyError::String)?;
                let quads = instantiate(&quads, &[Binding::new()], &scope)?;
                Step::Insert(map_insert(&quads, &HashSet::new())?)
            }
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
            UpdateOperation::Load { silent: true } => Step::Nothing,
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
         WHERE r.predicate IN $predicates RETURN id(s), id(r), {RETURNED_STATEMENT}",
        quoted(subject),
        predicates.join(",")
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

/// The Cypher statements that insert `quads`. `stored` has the blank nodes of the graph, whose
/// lists can have more statements than these.
fn map_insert(quads: &[Quad], stored: &HashSet<String>) -> Result<Vec<String>, ValkeyError> {
    // The first part has all blank nodes as objects, because the mapper needs whole lists.
    let mut parts: Vec<Vec<Quad>> = vec![Vec::new()];
    let mut counts: HashMap<&Subject, usize> = HashMap::new();
    for quad in quads {
        let mut part = 0;
        if quad.graph.is_none() && !matches!(quad.triple.object, Object::BlankNode(_)) {
            let count = counts.entry(&quad.triple.subject).or_default();
            part = *count / MAX_SUBJECT_STATEMENTS;
            *count += 1;
        }
        if part == parts.len() {
            parts.push(Vec::new());
        }
        parts[part].push(quad.clone());
    }
    let mut statements = Vec::new();
    for part in parts {
        statements.extend(
            map_quads(&Mapper::new(), &part, stored)
                .map_err(|e| ValkeyError::String(format!("Mapping error: {e}")))?,
        );
    }
    Ok(statements)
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
        if let Subject::BlankNode(node) = &quad.triple.subject {
            add(node);
        }
        if let Object::BlankNode(node) = &quad.triple.object {
            add(node);
        }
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
        let nodes: Vec<_> = nodes.into_iter().collect();
        format!(
            "UNWIND [{}] AS node MATCH (s:BlankNode {{uri: node}})-[r]->(o)",
            nodes.join(",")
        )
    };
    if added.is_empty() {
        return Ok(());
    }
    // A statement that is already there changes nothing.
    let query = format!("{} RETURN s.uri, {RETURNED_STATEMENT}", nodes_of(&added));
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

fn insert(ctx: &Context, key: &str, statements: &[String]) -> Result<i64, ValkeyError> {
    let mut inserted = 0;
    for statement in statements {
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

/// Whether the graph has a statement, or its named graph `name` if there is one.
fn has_statements(ctx: &Context, key: &str, name: Option<&str>) -> Result<bool, ValkeyError> {
    let (params, condition) = name.map_or_else(Default::default, |name| {
        let params = format!("CYPHER graph={} ", quoted(name));
        (params, " AND r.graph = $graph")
    });
    let query = format!(
        "{params}MATCH ()-[r]->() WHERE r.predicate IS NOT NULL{condition} RETURN 1 LIMIT 1"
    );
    let rows = reply_rows(call(ctx, "GRAPH.RO_QUERY", &[key, &query])?, |_| Some(()))?;
    Ok(!rows.is_empty())
}

/// Run one step. Returns the numbers of statements deleted and inserted.
fn run(
    ctx: &Context,
    key: &str,
    step: &Step,
    timeout: Option<Duration>,
) -> Result<(i64, i64), ValkeyError> {
    match step {
        Step::Nothing => Ok((0, 0)),
        Step::Insert(statements) => Ok((0, insert(ctx, key, statements)?)),
        Step::Delete(templates) => {
            let quads = instantiate(templates, &[Binding::new()], "")?;
            Ok((delete_quads(ctx, key, &quads)?, 0))
        }
        Step::Modify {
            delete,
            insert: templates,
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
            let quads = instantiate(templates, &solutions, &scope)?;
            let delete = instantiate(delete, &solutions, "")?;
            let stored = stored_nodes(&quads, &scope);
            // All errors that this module can find come before the first write.
            let statements = map_insert(&quads, &stored)?;
            let deleted = delete_quads(ctx, key, &delete)?;
            remove_changed_arrays(ctx, key, &quads, &stored)?;
            Ok((deleted, insert(ctx, key, &statements)?))
        }
        Step::Clear(target) => Ok((clear(ctx, key, target)?, 0)),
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

    let registered = is_registered(ctx, key)?;
    let mut created = false;
    if !registered {
        let inserts = steps.iter().any(|step| match step {
            Step::Insert(statements) => !statements.is_empty(),
            Step::Modify { insert, .. } => !insert.is_empty(),
            Step::Delete(_) | Step::Clear(_) | Step::Create { .. } | Step::Nothing => false,
        });
        if !inserts {
            return Err(ValkeyError::String(format!("Graph '{key}' does not exist")));
        }
        check_registration_permissions(ctx, key)?;
        created = ctx.open_key(&ctx.create_string(key)).is_null();
        // Reading a key that does not exist is an error, and this creates it.
        call_replicated(ctx, "GRAPH.QUERY", &[key, "RETURN 1"])?;
    }

    let mut total = (0, 0);
    let mut result = Ok(());
    for (index, step) in steps.iter().enumerate() {
        match run(ctx, key, step, args.timeout) {
            Ok((deleted, inserted)) => total = (total.0 + deleted, total.1 + inserted),
            Err(error) => {
                result = Err(ValkeyError::String(format!(
                    "Operation {} of {} failed, and changes before the failure stay: {error}",
                    index + 1,
                    steps.len()
                )));
                break;
            }
        }
    }
    if !registered {
        // Like `RDF.INSERT`, an update without a new statement creates no graph.
        // A step that fails can have inserted some statements.
        if total.1 > 0 || has_statements(ctx, key, None)? {
            register_graph(ctx, key)?;
        } else if created {
            remove_empty_graph(ctx, key)?;
        }
    }
    result?;
    Ok(ValkeyValue::Array(vec![
        ValkeyValue::Integer(steps.len() as i64),
        ValkeyValue::Integer(total.0),
        ValkeyValue::Integer(total.1),
    ]))
}
