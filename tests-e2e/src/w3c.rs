//! The W3C SPARQL query and update evaluation tests as live cases.
//!
//! The files are in `tests-compliance/w3c`, unmodified. A case inserts the data
//! that its manifest names, runs the query and compares the result with the
//! expected one. For an update, it compares the graphs afterwards.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use falkorsemantic_compliance::report::{generate_markdown_report, syntax_reports};
use falkorsemantic_compliance::{ComplianceReport, Outcome, TestType};
use oxrdf::vocab::{rdf, rdfs, xsd};
use oxrdf::{BlankNode, Literal, Quad, Term, TermRef, Triple, Variable};
use oxrdf::{Graph, GraphName, NamedNode, NamedOrBlankNode, NamedOrBlankNodeRef};
use oxrdfxml::RdfXmlParser;
use oxsdatatypes::{Decimal, Double, Float};
use oxttl::{NQuadsParser, NQuadsSerializer, NTriplesParser, TriGParser, TurtleParser};
use spargebra::algebra::{
    AggregateExpression, AggregateFunction, Expression, Function, GraphPattern,
};
use spargebra::Query;

use crate::endpoints::Response;
use crate::reference::{parse, row_order};
use crate::results::{blank_nodes, diff, RowOrder, SparqlResults};
use crate::suite::{
    check_fixture_insert, check_write_errors, Case, CaseKind, Failure, KnownFailure, Live, Verdict,
};

/// Where W3C publishes the files. Relative IRIs in them resolve against it.
const PUBLISHED: &str = "https://w3c.github.io/rdf-tests/sparql/";

const MF: &str = "http://www.w3.org/2001/sw/DataAccess/tests/test-manifest#";
const QT: &str = "http://www.w3.org/2001/sw/DataAccess/tests/test-query#";
const UT: &str = "http://www.w3.org/2009/sparql/tests/test-update#";
const RS: &str = "http://www.w3.org/2001/sw/DataAccess/tests/result-set#";

/// Prefix of the case names.
const PREFIX: &str = "w3c/";

/// Tests that need a feature the project documents as not implemented. Their
/// query must be rejected with this error; any answer is a failure.
#[derive(Debug, Clone, Copy)]
pub struct Unsupported {
    /// The feature and its issue.
    pub feature: &'static str,
    /// Part of the error message.
    pub error: &'static str,
    pub cases: &'static [&'static str],
}

/// Tests that give a wrong answer today, for one reason.
#[derive(Debug, Clone, Copy)]
pub struct Failing {
    pub reason: &'static str,
    pub issues: &'static [u32],
    pub cases: &'static [&'static str],
}

/// What is expected of the tests that do not pass. Names include the prefix.
#[derive(Debug, Clone, Copy)]
pub struct Expectations {
    pub failing: &'static [Failing],
    pub unsupported: &'static [Unsupported],
    /// Tests that cannot be judged, with the reason.
    pub skipped: &'static [(&'static str, &'static str)],
}

/// The W3C tests, ready to run.
pub struct Suite {
    pub cases: Vec<Case>,
    pub known: Vec<KnownFailure>,
    skipped: Vec<(String, &'static str)>,
}

/// One `mf:QueryEvaluationTest` or `mf:UpdateEvaluationTest`.
#[derive(Debug)]
struct Evaluation {
    /// Such as `w3c/sparql11/bind/bind01`.
    name: String,
    query: String,
    /// The files to load, each into the default graph or the graph of its IRI.
    data: Vec<(GraphName, String)>,
    /// The endpoints for `SERVICE`, each with a file.
    endpoints: Vec<(String, String)>,
    result: Reference,
    /// The result may repeat a row less often than expected, as `REDUCED` allows.
    lax: bool,
    unsupported: Option<Unsupported>,
}

/// Where a test says what is expected.
#[derive(Debug)]
enum Reference {
    /// The file with the result of a query.
    Result(String),
    /// The files with the graphs after an update.
    Graphs(Vec<(GraphName, String)>),
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests-compliance/w3c")
}

/// The content of a published file.
fn read(iri: &str) -> Result<String, String> {
    let path = iri
        .strip_prefix(PUBLISHED)
        .filter(|path| {
            path.split(['/', '\\'])
                .all(|part| !matches!(part, "" | "." | ".."))
        })
        .ok_or_else(|| format!("{iri} is not a file of the test suite"))?;
    fs::read_to_string(root().join(path)).map_err(|e| format!("{path}: {e}"))
}

/// The statements of an RDF file.
fn read_rdf(iri: &str) -> Result<Vec<Quad>, String> {
    let text = read(iri)?;
    let in_file = |e: String| format!("{iri}: {e}");
    let default = |triple: Triple| triple.in_graph(GraphName::DefaultGraph);
    match iri.rsplit_once('.').map(|(_, extension)| extension) {
        Some("ttl") => TurtleParser::new()
            .with_base_iri(iri)
            .map_err(|e| in_file(e.to_string()))?
            .for_slice(text.as_bytes())
            .map(|t| t.map(default).map_err(|e| in_file(e.to_string())))
            .collect(),
        Some("nt") => NTriplesParser::new()
            .for_slice(text.as_bytes())
            .map(|t| t.map(default).map_err(|e| in_file(e.to_string())))
            .collect(),
        Some("nq") => NQuadsParser::new()
            .for_slice(text.as_bytes())
            .map(|q| q.map_err(|e| in_file(e.to_string())))
            .collect(),
        Some("trig") => TriGParser::new()
            .with_base_iri(iri)
            .map_err(|e| in_file(e.to_string()))?
            .for_slice(text.as_bytes())
            .map(|q| q.map_err(|e| in_file(e.to_string())))
            .collect(),
        Some("rdf") => RdfXmlParser::new()
            .with_base_iri(iri)
            .map_err(|e| in_file(e.to_string()))?
            .for_slice(text.as_bytes())
            .map(|t| t.map(default).map_err(|e| in_file(e.to_string())))
            .collect(),
        _ => Err(format!("{iri}: unknown RDF format")),
    }
}

fn read_graph(iri: &str) -> Result<Graph, String> {
    Ok(read_rdf(iri)?.into_iter().map(Triple::from).collect())
}

fn term(namespace: &str, name: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("{namespace}{name}"))
}

/// The object of the only statement with this subject and predicate, if any.
fn object<'a>(
    graph: &'a Graph,
    subject: impl Into<NamedOrBlankNodeRef<'a>>,
    predicate: &NamedNode,
) -> Option<TermRef<'a>> {
    graph
        .triples_for_subject(subject)
        .find(|triple| triple.predicate == predicate.as_ref())
        .map(|triple| triple.object)
}

fn as_subject(term: TermRef<'_>) -> Result<NamedOrBlankNodeRef<'_>, String> {
    match term {
        TermRef::NamedNode(node) => Ok(node.into()),
        TermRef::BlankNode(node) => Ok(node.into()),
        other => Err(format!("{other} is not a node")),
    }
}

fn as_iri(term: TermRef<'_>) -> Result<String, String> {
    match term {
        TermRef::NamedNode(node) => Ok(node.as_str().to_owned()),
        other => Err(format!("{other} is not an IRI")),
    }
}

/// The evaluation tests of a manifest and the names of its other tests.
fn read_manifest(directory: &str) -> Result<(Vec<Evaluation>, Vec<String>), String> {
    let iri = format!("{PUBLISHED}{directory}/manifest.ttl");
    let graph = read_graph(&iri)?;
    let class = term(MF, "Manifest");
    let manifest = graph
        .subjects_for_predicate_object(rdf::TYPE, class.as_ref())
        .next()
        .ok_or("no mf:Manifest")?;
    let mut tests = Vec::new();
    let mut others = Vec::new();
    let mut entry = object(&graph, manifest, &term(MF, "entries")).ok_or("no mf:entries")?;
    while entry != TermRef::from(rdf::NIL) {
        let node = as_subject(entry)?;
        let first = object(&graph, node, &rdf::FIRST.into_owned()).ok_or("broken mf:entries")?;
        entry = object(&graph, node, &rdf::REST.into_owned()).ok_or("broken mf:entries")?;
        let iri = as_iri(first)?;
        let (_, name) = iri.rsplit_once('#').ok_or("a test without a name")?;
        let name = format!("{PREFIX}{directory}/{name}");
        let test = as_subject(first)?;
        let kind = object(&graph, test, &rdf::TYPE.into_owned());
        if kind == Some(term(MF, "QueryEvaluationTest").as_ref().into()) {
            tests.push(read_test(&graph, test, name)?);
        } else if kind == Some(term(MF, "UpdateEvaluationTest").as_ref().into()) {
            tests.push(read_update_test(&graph, test, name)?);
        } else {
            others.push(name);
        }
    }
    Ok((tests, others))
}

fn read_test(
    graph: &Graph,
    test: NamedOrBlankNodeRef<'_>,
    name: String,
) -> Result<Evaluation, String> {
    let missing = |what: &str| format!("{name} has no {what}");
    let action = object(graph, test, &term(MF, "action")).ok_or_else(|| missing("action"))?;
    let action = as_subject(action)?;
    let query = as_iri(object(graph, action, &term(QT, "query")).ok_or_else(|| missing("query"))?)?;
    let mut data = Vec::new();
    for file in graph.objects_for_subject_predicate(action, &term(QT, "data")) {
        data.push((GraphName::DefaultGraph, as_iri(file)?));
    }
    for file in graph.objects_for_subject_predicate(action, &term(QT, "graphData")) {
        let file = as_iri(file)?;
        data.push((NamedNode::new_unchecked(&file).into(), file));
    }
    let mut endpoints = Vec::new();
    for service in graph.objects_for_subject_predicate(action, &term(QT, "serviceData")) {
        let service = as_subject(service)?;
        let part = |name: &str| {
            object(graph, service, &term(QT, name)).ok_or_else(|| missing("service data"))
        };
        endpoints.push((as_iri(part("endpoint")?)?, as_iri(part("data")?)?));
    }
    let result = object(graph, test, &term(MF, "result")).ok_or_else(|| missing("result"))?;
    let lax = term(MF, "LaxCardinality");
    let result = as_iri(result)?;
    Ok(Evaluation {
        name,
        query,
        data,
        endpoints,
        result: Reference::Result(result),
        lax: object(graph, test, &term(MF, "resultCardinality")) == Some(lax.as_ref().into()),
        unsupported: None,
    })
}

fn read_update_test(
    graph: &Graph,
    test: NamedOrBlankNodeRef<'_>,
    name: String,
) -> Result<Evaluation, String> {
    let missing = |what: &str| format!("{name} has no {what}");
    let graphs = |node: NamedOrBlankNodeRef<'_>| -> Result<Vec<(GraphName, String)>, String> {
        let mut files = Vec::new();
        for file in graph.objects_for_subject_predicate(node, &term(UT, "data")) {
            files.push((GraphName::DefaultGraph, as_iri(file)?));
        }
        for entry in graph.objects_for_subject_predicate(node, &term(UT, "graphData")) {
            let entry = as_subject(entry)?;
            let file = object(graph, entry, &term(UT, "graph")).ok_or("no ut:graph")?;
            let label = object(graph, entry, &rdfs::LABEL.into_owned()).ok_or("no rdfs:label")?;
            let TermRef::Literal(label) = label else {
                return Err("the name of a graph is not a literal".into());
            };
            files.push((
                NamedNode::new_unchecked(label.value()).into(),
                as_iri(file)?,
            ));
        }
        Ok(files)
    };
    let action = object(graph, test, &term(MF, "action")).ok_or_else(|| missing("action"))?;
    let action = as_subject(action)?;
    let request = object(graph, action, &term(UT, "request")).ok_or_else(|| missing("request"))?;
    let result = object(graph, test, &term(MF, "result")).ok_or_else(|| missing("result"))?;
    let result = Reference::Graphs(graphs(as_subject(result)?)?);
    Ok(Evaluation {
        query: as_iri(request)?,
        data: graphs(action)?,
        endpoints: Vec::new(),
        result,
        lax: false,
        unsupported: None,
        name,
    })
}

/// What a query must return.
enum Expected {
    /// `ordered` says whether the file gives its rows an order.
    Solutions {
        results: SparqlResults,
        ordered: bool,
    },
    /// The statements of a `CONSTRUCT`, as rows.
    Graph(SparqlResults),
}

fn read_expected(iri: &str) -> Result<Expected, String> {
    let in_file = |e| format!("{iri}: {e}");
    if iri.ends_with(".srx") || iri.ends_with(".srj") {
        let text = read(iri)?;
        let results = if iri.ends_with(".srx") {
            SparqlResults::from_xml(&text)
        } else {
            SparqlResults::from_json(&text)
        };
        return Ok(Expected::Solutions {
            results: results.map_err(in_file)?,
            ordered: true,
        });
    }
    let graph = read_graph(iri)?;
    let class = term(RS, "ResultSet");
    let set = graph
        .subjects_for_predicate_object(rdf::TYPE, class.as_ref())
        .next();
    match set {
        Some(set) => read_result_set(&graph, set)
            .map(|(results, ordered)| Expected::Solutions { results, ordered })
            .map_err(in_file),
        None => Ok(Expected::Graph(statements(
            graph.iter().map(|t| t.into_owned()),
        ))),
    }
}

/// Read a result in the vocabulary of the first SPARQL working group. Its rows
/// have an order only if they have an `rs:index`.
fn read_result_set(
    graph: &Graph,
    set: NamedOrBlankNodeRef<'_>,
) -> Result<(SparqlResults, bool), String> {
    if let Some(answer) = object(graph, set, &term(RS, "boolean")) {
        let TermRef::Literal(answer) = answer else {
            return Err("rs:boolean is not a literal".into());
        };
        let answer = matches!(answer.value(), "true" | "1");
        return Ok((SparqlResults::Ask(answer), false));
    }
    let text = |term: TermRef<'_>| match term {
        TermRef::Literal(literal) => Ok(literal.value().to_owned()),
        other => Err(format!("{other} is not a literal")),
    };
    let vars = graph
        .objects_for_subject_predicate(set, &term(RS, "resultVariable"))
        .map(text)
        .collect::<Result<Vec<_>, _>>()?;
    let mut rows = Vec::new();
    for solution in graph.objects_for_subject_predicate(set, &term(RS, "solution")) {
        let solution = as_subject(solution)?;
        let index = object(graph, solution, &term(RS, "index"))
            .map(|index| text(index)?.parse::<usize>().map_err(|e| e.to_string()))
            .transpose()?;
        let mut row = vec![None; vars.len()];
        for binding in graph.objects_for_subject_predicate(solution, &term(RS, "binding")) {
            let binding = as_subject(binding)?;
            let name = object(graph, binding, &term(RS, "variable")).ok_or("no rs:variable")?;
            let name = text(name)?;
            let column = vars.iter().position(|var| *var == name);
            let value = object(graph, binding, &term(RS, "value")).ok_or("no rs:value")?;
            row[column.ok_or("a value for no result variable")?] = Some(value.into_owned());
        }
        rows.push((index, row));
    }
    let ordered = rows.iter().all(|(index, _)| index.is_some());
    rows.sort_by_key(|(index, _)| *index);
    let rows = rows.into_iter().map(|(_, row)| row).collect();
    Ok((SparqlResults::Select { vars, rows }, ordered))
}

/// A graph as a table, so that graphs and solutions are compared by one rule.
fn statements(triples: impl Iterator<Item = Triple>) -> SparqlResults {
    let mut seen = BTreeSet::new();
    SparqlResults::Select {
        vars: ["s", "p", "o"].map(String::from).to_vec(),
        rows: triples
            .filter(|triple| seen.insert(triple.to_string()))
            .map(|t| {
                vec![
                    Some(t.subject.into()),
                    Some(t.predicate.into()),
                    Some(t.object),
                ]
            })
            .collect(),
    }
}

impl Evaluation {
    /// The test as a live case. It lives as long as the process.
    fn into_case(self) -> Case {
        let test: &'static Self = Box::leak(Box::new(self));
        Case {
            name: &test.name,
            kind: CaseKind::Behaviour,
            run: Box::leak(Box::new(|live: &mut Live| test.run(live))),
        }
    }

    /// The query text. `BASE` gives relative IRIs the meaning they have at W3C.
    fn text(&self) -> Result<String, String> {
        Ok(format!("BASE <{}>\n{}", self.query, read(&self.query)?))
    }

    /// The statements to insert, as N-Quads. A `FROM` clause names files too:
    /// each is stored as the named graph of its IRI.
    fn data(&self, query: &str) -> Result<String, String> {
        let mut files = self.data.clone();
        if files.is_empty() {
            if let Some(dataset) = parse(query).ok().and_then(|q| q.dataset().cloned()) {
                let named = dataset.named.into_iter().flatten();
                let graphs: BTreeSet<_> = dataset
                    .default
                    .into_iter()
                    .chain(named)
                    .map(NamedNode::into_string)
                    .collect();
                for iri in graphs {
                    files.push((NamedNode::new_unchecked(&iri).into(), iri));
                }
            }
        }
        Self::n_quads(&files)
    }

    fn n_quads(files: &[(GraphName, String)]) -> Result<String, String> {
        let mut writer = NQuadsSerializer::new().for_writer(Vec::new());
        for (number, (graph, file)) in files.iter().enumerate() {
            for mut quad in read_rdf(file)? {
                if quad.graph_name.is_default_graph() {
                    quad.graph_name = graph.clone();
                }
                // A label means a different blank node in each file.
                let mut nodes = blank_nodes(&mut quad.object);
                if let NamedOrBlankNode::BlankNode(node) = &mut quad.subject {
                    nodes.push(node);
                }
                for node in nodes {
                    *node = BlankNode::new_unchecked(format!("f{number}{}", node.as_str()));
                }
                writer.serialize_quad(&quad).map_err(|e| e.to_string())?;
            }
        }
        String::from_utf8(writer.finish()).map_err(|e| e.to_string())
    }

    fn run(&self, live: &mut Live) -> Result<(), Failure> {
        let query = self.text().map_err(Failure::Broken)?;
        let data = self.data(&query).map_err(Failure::Broken)?;
        live.create()?;
        if !data.is_empty() {
            let counts = live
                .insert(&data, &["FORMAT", "nquads"])
                .map_err(Failure::in_setup)?;
            check_fixture_insert(counts)?;
        }
        self.start_endpoints(live)?;
        let in_query = |message: String| format!("query: {query}\ndata:\n{data}\n{message}");
        let expected = match &self.result {
            Reference::Result(file) => read_expected(file).map_err(Failure::Broken)?,
            Reference::Graphs(graphs) => {
                return self
                    .run_update(live, &query, graphs)
                    .map_err(|failure| match failure {
                        Failure::Wrong(error) => Failure::Wrong(in_query(error)),
                        Failure::Broken(error) => Failure::Broken(in_query(error)),
                        unsupported @ Failure::Unsupported(_) => unsupported,
                    });
            }
        };
        let mut command = redis::cmd("RDF.QUERY");
        command.arg(live.graph()).arg(&query);
        let reply = live.send::<String>(&command);
        let reply = match (reply, &self.unsupported) {
            (Err(Failure::Wrong(error)), Some(entry)) if error.contains(entry.error) => {
                return Err(Failure::Unsupported(entry.feature.into()));
            }
            (Ok(reply), Some(entry)) => {
                return Err(Failure::Wrong(in_query(format!(
                    "listed as unsupported ({}) but answered: {reply}",
                    entry.feature
                ))));
            }
            (Ok(reply), None) => reply,
            (Err(Failure::Broken(error)), _) => return Err(Failure::Broken(in_query(error))),
            (Err(Failure::Wrong(error) | Failure::Unsupported(error)), _) => {
                return Err(Failure::Wrong(in_query(error)));
            }
        };
        let difference = self.compare(&query, &expected, &reply)?;
        difference.map_or(Ok(()), |text| Err(Failure::Wrong(in_query(text))))
    }

    /// Answer for the endpoints of the test. Each has a graph on the server under test, which
    /// also runs the queries for it.
    fn start_endpoints(&self, live: &mut Live) -> Result<(), Failure> {
        let mut graphs = HashMap::new();
        for (number, (endpoint, file)) in self.endpoints.iter().enumerate() {
            let graph = format!("{}_endpoint{number}", live.graph());
            let data = Self::n_quads(&[(GraphName::DefaultGraph, file.clone())])
                .map_err(Failure::Broken)?;
            let mut command = redis::cmd("RDF.INSERT");
            command.arg(&graph).arg(data).arg(&["FORMAT", "nquads"]);
            let counts: [i64; 3] = live.send(&command).map_err(Failure::in_setup)?;
            check_write_errors("RDF.INSERT", &counts)?;
            check_fixture_insert(counts)?;
            graphs.insert(endpoint.clone(), graph);
        }
        let port = live.port();
        live.endpoints().set(move |request| {
            let Some(graph) = graphs.get(&request.endpoint) else {
                return Response::status("502 Bad Gateway");
            };
            let answer = redis::Client::open(("127.0.0.1", port)).and_then(|client| {
                redis::cmd("RDF.QUERY")
                    .arg(graph)
                    .arg(&request.query)
                    .query::<String>(&mut client.get_connection()?)
            });
            answer.map_or_else(
                |error| {
                    eprintln!("endpoint <{}>: {error}", request.endpoint);
                    Response::status("500 Internal Server Error")
                },
                Response::ok,
            )
        });
        Ok(())
    }

    /// Run an update and compare each graph. Files do not say which blank nodes are the same
    /// in several graphs, so graphs are compared one by one.
    fn run_update(
        &self,
        live: &mut Live,
        update: &str,
        graphs: &[(GraphName, String)],
    ) -> Result<(), Failure> {
        match (live.update(update), &self.unsupported) {
            (Err(Failure::Wrong(error)), Some(entry)) if error.contains(entry.error) => {
                return Err(Failure::Unsupported(entry.feature.into()));
            }
            (Ok(_), Some(entry)) => {
                return Err(Failure::Wrong(format!(
                    "listed as unsupported ({}) but ran",
                    entry.feature
                )));
            }
            (reply, _) => reply?,
        };
        let mut expected: BTreeMap<String, Vec<Triple>> = BTreeMap::new();
        expected.insert(String::new(), Vec::new());
        for (graph, file) in graphs {
            let name = match graph {
                GraphName::NamedNode(graph) => graph.as_str(),
                _ => "",
            };
            for quad in read_rdf(file).map_err(Failure::Broken)? {
                let name = match &quad.graph_name {
                    GraphName::NamedNode(graph) => graph.as_str(),
                    _ => name,
                };
                let triples = expected.entry(name.to_owned()).or_default();
                triples.push(quad.into());
            }
        }
        let mut names = Vec::new();
        let named = live.query("SELECT DISTINCT ?g WHERE { GRAPH ?g { ?s ?p ?o } }")?;
        if let SparqlResults::Select { rows, .. } = named {
            for row in rows {
                let Some(Some(Term::NamedNode(name))) = row.first() else {
                    return Err(Failure::Wrong(format!("not the name of a graph: {row:?}")));
                };
                names.push(name.as_str().to_owned());
            }
        }
        for name in names {
            expected.entry(name).or_default();
        }
        for (name, triples) in expected {
            let query = if name.is_empty() {
                "SELECT ?s ?p ?o WHERE { ?s ?p ?o }".to_owned()
            } else {
                format!("SELECT ?s ?p ?o WHERE {{ GRAPH <{name}> {{ ?s ?p ?o }} }}")
            };
            let actual = live.query(&query)?;
            let expected = statements(triples.into_iter());
            if let Some(text) = diff(&expected, &actual, RowOrder::Any) {
                return Err(Failure::Wrong(format!("graph <{name}>: {text}")));
            }
        }
        Ok(())
    }

    fn compare(
        &self,
        query: &str,
        expected: &Expected,
        reply: &str,
    ) -> Result<Option<String>, Failure> {
        let invalid = |e: String| Failure::Wrong(format!("invalid result: {e}\n{reply}"));
        let (expected, ordered) = match expected {
            Expected::Solutions { results, ordered } => (results, *ordered),
            Expected::Graph(expected) => {
                let actual = TurtleParser::new()
                    .for_slice(reply.as_bytes())
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| invalid(e.to_string()))?;
                return Ok(diff(
                    expected,
                    &statements(actual.into_iter()),
                    RowOrder::Any,
                ));
            }
        };
        let order = if ordered {
            row_order(query).map_err(Failure::Broken)?
        } else {
            RowOrder::Any
        };
        let computed = computed_variables(query).map_err(Failure::Broken)?;
        let expected = by_value(expected, &computed);
        let actual = by_value(
            &SparqlResults::from_json(reply).map_err(invalid)?,
            &computed,
        );
        if self.lax && reduces(&expected, &actual) {
            return Ok(None);
        }
        Ok(diff(&expected, &actual, order))
    }
}

/// The variables for which the outermost query makes a new number, instead of
/// returning one that is in the data.
fn computed_variables(query: &str) -> Result<HashSet<Variable>, String> {
    let Query::Select { pattern, .. } = parse(query)? else {
        return Ok(HashSet::new());
    };
    Ok(computed_in(&pattern))
}

fn computed_in(pattern: &GraphPattern) -> HashSet<Variable> {
    match pattern {
        GraphPattern::Extend {
            inner,
            variable,
            expression,
        } => {
            let mut computed = computed_in(inner);
            if makes_number(expression, &computed) {
                computed.insert(variable.clone());
            }
            computed
        }
        GraphPattern::Group {
            inner, aggregates, ..
        } => {
            let computed = computed_in(inner);
            let of_aggregates = aggregates.iter().filter(|(_, aggregate)| match aggregate {
                AggregateExpression::CountSolutions { .. } => false,
                AggregateExpression::FunctionCall { name, expr, .. } => match name {
                    AggregateFunction::Sum | AggregateFunction::Avg => true,
                    AggregateFunction::Min | AggregateFunction::Max | AggregateFunction::Sample => {
                        makes_number(expr, &computed)
                    }
                    _ => false,
                },
            });
            of_aggregates
                .map(|(variable, _)| variable.clone())
                .collect()
        }
        GraphPattern::Slice { inner, .. }
        | GraphPattern::Distinct { inner }
        | GraphPattern::Reduced { inner }
        | GraphPattern::Project { inner, .. }
        | GraphPattern::OrderBy { inner, .. }
        | GraphPattern::Filter { inner, .. } => computed_in(inner),
        _ => HashSet::new(),
    }
}

/// Whether an expression never passes on a stored number.
fn makes_number(expression: &Expression, computed: &HashSet<Variable>) -> bool {
    match expression {
        Expression::Add(..)
        | Expression::Subtract(..)
        | Expression::Multiply(..)
        | Expression::Divide(..)
        | Expression::UnaryPlus(_)
        | Expression::UnaryMinus(_)
        // A cast.
        | Expression::FunctionCall(Function::Custom(_), _) => true,
        Expression::FunctionCall(function, _) => matches!(
            function,
            Function::Abs | Function::Ceil | Function::Floor | Function::Round | Function::Rand
                | Function::Seconds
        ),
        Expression::Variable(variable) => computed.contains(variable),
        Expression::If(_, yes, no) => {
            makes_number(yes, computed) && makes_number(no, computed)
        }
        Expression::Coalesce(parts) => parts.iter().all(|part| makes_number(part, computed)),
        _ => false,
    }
}

/// Give each computed number one spelling per value and datatype.
///
/// SPARQL does not say how to write a computed number, and the W3C files do not
/// agree with each other: they expect `"2100"`, `"3.21E4"` and `"1.0E0"` of type
/// `xsd:double`. A number that comes from the data must keep its spelling.
fn by_value(results: &SparqlResults, computed: &HashSet<Variable>) -> SparqlResults {
    let mut results = results.clone();
    if let SparqlResults::Select { vars, rows } = &mut results {
        let computed: Vec<_> = vars
            .iter()
            .map(|var| computed.contains(&Variable::new_unchecked(var)))
            .collect();
        for row in rows {
            for (computed, cell) in computed.iter().zip(row) {
                if let (true, Some(Term::Literal(literal))) = (computed, cell) {
                    if let Some(text) = canonical(literal) {
                        *literal = Literal::new_typed_literal(text, literal.datatype());
                    }
                }
            }
        }
    }
    results
}

fn canonical(number: &Literal) -> Option<String> {
    let text = number.value();
    match number.datatype() {
        xsd::DECIMAL => Decimal::from_str(text).ok().map(|n| n.to_string()),
        xsd::DOUBLE => Double::from_str(text).ok().map(|n| n.to_string()),
        xsd::FLOAT => Float::from_str(text).ok().map(|n| n.to_string()),
        _ => None,
    }
}

/// Whether `actual` is `expected` without some of its repeated rows. The search
/// is only for the few rows of a test file.
fn reduces(expected: &SparqlResults, actual: &SparqlResults) -> bool {
    let (SparqlResults::Select { vars, rows }, SparqlResults::Select { rows: fewer, .. }) =
        (expected, actual)
    else {
        return diff(expected, actual, RowOrder::Any).is_none();
    };
    let mut distinct = rows.clone();
    let mut seen = HashSet::new();
    distinct.retain(|row| seen.insert(format!("{row:?}")));
    let copies: Vec<_> = distinct
        .iter()
        .map(|row| rows.iter().filter(|other| *other == row).count())
        .collect();
    let mut choices = Vec::new();
    copies_to_keep(&copies, fewer.len(), &mut Vec::new(), &mut choices);
    choices.iter().any(|counts| {
        let kept = distinct.iter().zip(counts);
        let kept = SparqlResults::Select {
            vars: vars.clone(),
            rows: kept
                .flat_map(|(row, &count)| std::iter::repeat_n(row.clone(), count))
                .collect(),
        };
        diff(&kept, actual, RowOrder::Any).is_none()
    })
}

/// Every way to keep `total` rows with at least one copy of each distinct row.
fn copies_to_keep(
    copies: &[usize],
    total: usize,
    kept: &mut Vec<usize>,
    choices: &mut Vec<Vec<usize>>,
) {
    let Some((&most, others)) = copies.split_first() else {
        if total == 0 {
            choices.push(kept.clone());
        }
        return;
    };
    for count in 1..=most.min(total) {
        kept.push(count);
        copies_to_keep(others, total - count, kept, choices);
        kept.pop();
    }
}

/// Read every test of the stored directories.
pub fn suite(expectations: &Expectations) -> Result<Suite, String> {
    let mut directories = Vec::new();
    for version in ["sparql10", "sparql11", "sparql12"] {
        let entries = fs::read_dir(root().join(version)).map_err(|e| e.to_string())?;
        for entry in entries {
            let name = entry.map_err(|e| e.to_string())?.file_name();
            directories.push(format!("{version}/{}", name.to_string_lossy()));
        }
    }
    directories.sort_unstable();
    let mut tests = Vec::new();
    let mut skipped = Vec::new();
    for directory in directories {
        let (evaluations, others) =
            read_manifest(&directory).map_err(|e| format!("{directory}: {e}"))?;
        if evaluations.is_empty() {
            return Err(format!("{directory} has no evaluation test"));
        }
        tests.extend(evaluations);
        skipped.extend(others.into_iter().map(|name| (name, "Tests syntax only")));
    }

    for &(name, reason) in expectations.skipped {
        let position = position(&tests, name)?;
        skipped.push((tests.remove(position).name, reason));
    }
    for entry in expectations.unsupported {
        for name in entry.cases {
            let position = position(&tests, name)?;
            if tests[position].unsupported.replace(*entry).is_some() {
                return Err(format!("{name} is listed twice as unsupported"));
            }
        }
    }
    let known = expectations.failing.iter().flat_map(|entry| {
        entry.cases.iter().map(|&case| KnownFailure {
            case,
            issues: entry.issues,
            reason: entry.reason,
        })
    });
    Ok(Suite {
        cases: tests.into_iter().map(Evaluation::into_case).collect(),
        known: known.collect(),
        skipped,
    })
}

fn position(tests: &[Evaluation], name: &str) -> Result<usize, String> {
    tests
        .iter()
        .position(|test| test.name == name)
        .ok_or_else(|| format!("{name} names no evaluation test that runs"))
}

impl Suite {
    /// The outcomes for the compliance report. `None` if a test did not run or
    /// did not do what is expected of it.
    fn execution(&self, verdicts: &[(&'static str, Verdict)]) -> Option<ComplianceReport> {
        let verdicts: HashMap<_, _> = verdicts.iter().map(|(name, v)| (*name, v)).collect();
        let mut report = ComplianceReport::new("SPARQL query execution");
        let short = |name: &str| name.trim_start_matches(PREFIX).to_owned();
        let mut add = |name: &str, outcome, reason: String| {
            report.add_not_passed(short(name), TestType::QueryEval, outcome, reason);
        };
        for case in &self.cases {
            match verdicts.get(case.name)? {
                Verdict::Passed => add(case.name, Outcome::Passed, String::new()),
                Verdict::Unsupported(feature) => {
                    add(case.name, Outcome::Unsupported, feature.clone());
                }
                Verdict::Known(_) => {
                    let entry = self.known.iter().find(|entry| entry.case == case.name)?;
                    let reason = format!("{} ({})", entry.reason, entry.owner());
                    add(case.name, Outcome::Failed, reason);
                }
                Verdict::Failed(_) => return None,
            }
        }
        for (name, reason) in &self.skipped {
            add(name, Outcome::Skipped, (*reason).to_owned());
        }
        Some(report)
    }

    /// Check that `COMPLIANCE.md` shows these results, or write it if
    /// `UPDATE_COMPLIANCE` is set.
    pub fn check_report(&self, verdicts: &[(&'static str, Verdict)]) -> Result<(), String> {
        let update = std::env::var_os("UPDATE_COMPLIANCE").is_some();
        let Some(execution) = self.execution(verdicts) else {
            if update {
                return Err("COMPLIANCE.md not written: not every W3C case ran as expected".into());
            }
            println!("COMPLIANCE.md not checked: not every W3C case ran as expected");
            return Ok(());
        };
        println!("{}", execution.summary());
        let report = generate_markdown_report(&syntax_reports(), &execution);
        let path = root().join("../../COMPLIANCE.md");
        if update {
            return fs::write(&path, report).map_err(|e| e.to_string());
        }
        let current = fs::read_to_string(&path).map_err(|e| e.to_string())?;
        check_current(&current, &report)
    }
}

fn check_current(current: &str, report: &str) -> Result<(), String> {
    if current == report {
        return Ok(());
    }
    let mut lines = current.lines().zip(report.lines());
    let (old, new) = lines.find(|(old, new)| old != new).unwrap_or_default();
    Err(format!(
        "COMPLIANCE.md does not match the results. First difference:\n  file:    {old}\n  \
         results: {new}\nRun UPDATE_COMPLIANCE=1 ./scripts/run-e2e-tests.sh {PREFIX}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::results::select;

    const NONE: Expectations = Expectations {
        failing: &[],
        unsupported: &[],
        skipped: &[],
    };
    const DOUBLE: &str = "http://www.w3.org/2001/XMLSchema#double";

    /// Every stored file can be read, so no case can break on one.
    #[test]
    fn reads_every_test() {
        let suite = suite(&NONE).unwrap();
        assert!(suite.cases.len() > 500, "{}", suite.cases.len());
        for directory in ["sparql10/sort", "sparql11/subquery", "sparql11/bindings"] {
            let (tests, _) = read_manifest(directory).unwrap();
            for test in tests {
                test.data(&test.text().unwrap()).unwrap();
                match &test.result {
                    Reference::Result(file) => drop(read_expected(file).unwrap()),
                    Reference::Graphs(graphs) => {
                        for (_, file) in graphs {
                            read_rdf(file).unwrap();
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn reads_only_files_of_the_test_suite() {
        assert!(read(&format!("{PUBLISHED}sparql10/ask/ask-1.rq")).is_ok());
        for path in [
            "../../COMPLIANCE.md",
            "sparql10/../../../Cargo.toml",
            "/etc/hosts",
        ] {
            let error = read(&format!("{PUBLISHED}{path}")).unwrap_err();
            assert!(error.contains("not a file of the test suite"), "{error}");
        }
    }

    #[test]
    fn a_result_set_keeps_the_order_of_its_index() {
        let file = format!("{PUBLISHED}sparql10/sort/result-sort-1.rdf");
        let Expected::Solutions { results, ordered } = read_expected(&file).unwrap() else {
            panic!("expected solutions");
        };
        assert!(ordered);
        let SparqlResults::Select { rows, .. } = results else {
            panic!("expected rows");
        };
        assert_eq!(rows[0], [Some(Literal::from("Alice").into())]);
    }

    #[test]
    fn only_computed_numbers_are_compared_by_value() {
        let query = "SELECT ?a (?a * 2 AS ?b) WHERE { ?s ?p ?a } ORDER BY ?a LIMIT 2";
        let computed = computed_variables(query).unwrap();
        let row = |a: &str, b: &str| {
            let cell = |text: &str| format!("\"{text}\"^^<{DOUBLE}>");
            by_value(&select(&["a", "b"], &[[cell(a), cell(b)]]), &computed)
        };
        let same = |x: &SparqlResults, y| diff(x, &y, RowOrder::Any).is_none();
        assert!(same(&row("1", "2.0E0"), row("1", "2")));
        assert!(!same(&row("1", "2"), row("1", "3")));
        assert!(!same(&row("1.0", "2"), row("1", "2")));
    }

    #[test]
    fn a_number_that_an_expression_only_passes_on_is_not_computed() {
        for (expression, expected) in [
            ("?a", false),
            ("MIN(?a)", false),
            ("SAMPLE(?a)", false),
            ("IF(BOUND(?a), ?a, 1.0)", false),
            ("COALESCE(?a, 1.0)", false),
            ("IF(true, ?a, ?a + 1)", false),
            ("COALESCE(?a, ?a + 1)", false),
            ("IF(BOUND(?a), ?a - 1, ?a + 1)", true),
            ("COALESCE(?a / 2, ?a + 1)", true),
            ("SUM(?a)", true),
            ("AVG(?a)", true),
            ("MAX(?a + 1)", true),
            ("<http://www.w3.org/2001/XMLSchema#double>(?a)", true),
        ] {
            let query = format!("SELECT ({expression} AS ?b) WHERE {{ ?s ?p ?a }}");
            let computed = computed_variables(&query).unwrap();
            let found = computed.contains(&Variable::new_unchecked("b"));
            assert_eq!(found, expected, "{expression}");
        }
    }

    #[test]
    fn a_reduced_result_may_only_drop_repeated_rows() {
        let rows = |cells: &[&str]| {
            let rows: Vec<_> = cells.iter().map(|cell| [format!("<urn:{cell}>")]).collect();
            select(&["x"], &rows)
        };
        let all = rows(&["a", "a", "b"]);
        assert!(reduces(&all, &rows(&["a", "b"])));
        assert!(reduces(&all, &all));
        assert!(!reduces(&all, &rows(&["a", "a", "a", "b"])));
        assert!(!reduces(&all, &rows(&["a", "a"])));
        assert!(!reduces(&all, &rows(&["a", "b", "c"])));

        // Removing the copies one by one would never end.
        let many = rows(&["a", "b", "c", "d"].repeat(6));
        assert!(!reduces(&many, &rows(&["a", "b", "c", "x"])));
        assert!(!reduces(&many, &rows(&["a", "b", "c"])));
        assert!(reduces(&many, &rows(&["a", "a", "b", "c", "d"])));

        let all = [["<urn:s>", "_:x"], ["<urn:s>", "_:x"], ["<urn:s>", "_:y"]];
        let all = select(&["s", "o"], &all);
        let actual = [["_:m", "<urn:s>"], ["_:n", "<urn:s>"]];
        assert!(reduces(&all, &select(&["o", "s"], &actual)));
    }

    #[test]
    fn expectations_must_name_a_test_that_runs() {
        const TYPO: &[(&str, &str)] = &[("w3c/sparql11/bind/bind99", "why")];
        let skipped = Expectations {
            skipped: TYPO,
            ..NONE
        };
        assert!(suite(&skipped).is_err_and(|e| e.contains("bind99")));
    }

    #[test]
    fn a_stale_report_is_detected() {
        assert!(check_current("a\nb\n", "a\nb\n").is_ok());
        let error = check_current("a\n1 passed\n", "a\n2 passed\n").unwrap_err();
        assert!(error.contains("file:    1 passed"), "{error}");
        assert!(check_current("a\n", "a\nb\n").is_err());
    }

    #[test]
    fn a_partial_or_failed_run_gives_no_report() {
        let suite = suite(&NONE).unwrap();
        let mut verdicts: Vec<_> = suite
            .cases
            .iter()
            .map(|case| (case.name, Verdict::Passed))
            .collect();
        assert!(suite.execution(&verdicts).is_some());
        verdicts[0].1 = Verdict::Failed("wrong".into());
        assert!(suite.execution(&verdicts).is_none());
        assert!(suite.execution(&verdicts[1..]).is_none());
    }
}
