//! RDF.INFER Command Implementation
//!
//! Adds the statements that follow from RDFS and OWL statements in the default graph. Each rule is
//! a SPARQL update, and they run in turn until none of them finds a new statement.
//!
//! With `INTO`, the rules run on a copy of the default graph in the named graph, and at the end the command
//! deletes the statements of the default graph from it. So the default graph stays as it is, with the
//! properties and labels of its nodes. The relationships of the results have the property `inferred`, so that
//! the next run only replaces a graph of this command.

use std::time::{Duration, Instant};

use falkorsemantic_mapper::graph::NAMED_STATEMENT_TYPE;
use falkorsemantic_parser::rdf::Iri;
use falkorsemantic_parser::sparql::{NamedNode, UpdateTarget};
use valkey_module::{Context, ValkeyError, ValkeyResult, ValkeyString, ValkeyValue};

use super::rdf_delete::reply_rows;
use super::rdf_graph::{check_registration_permissions, is_registered, register_graph};
use super::rdf_update::{
    clear, named_relationship, prepare, quoted, run_all, Effect, IS_STATEMENT,
};
use super::utils::{
    call, call_replicated, check_command_permissions, validate_graph_key, WorkingCopy,
};

/// The time for all rules, during which the server answers no other client
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

const PREFIXES: &str = "PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> \
    PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
    PREFIX owl: <http://www.w3.org/2002/07/owl#> ";

/// A rule: the new statement, the pattern that it follows from, and a condition. The names are
/// those of [RDFS](https://www.w3.org/TR/rdf11-mt/#patterns-of-rdfs-entailment-informative) and
/// [OWL 2 RL](https://www.w3.org/TR/owl2-profiles/#Reasoning_in_OWL_2_RL_and_RDF_Graphs_using_Rules).
type Rule = (&'static str, &'static str, &'static str);

const RDFS: &[Rule] = &[
    // rdfs11
    (
        "?c rdfs:subClassOf ?e",
        "?c rdfs:subClassOf ?d . ?d rdfs:subClassOf ?e",
        "?c != ?e",
    ),
    // rdfs5
    (
        "?p rdfs:subPropertyOf ?r",
        "?p rdfs:subPropertyOf ?q . ?q rdfs:subPropertyOf ?r",
        "?p != ?r",
    ),
    // rdfs7
    (
        "?x ?q ?y",
        "?p rdfs:subPropertyOf ?q . ?x ?p ?y",
        "isIRI(?q)",
    ),
    // rdfs2
    ("?x rdf:type ?c", "?p rdfs:domain ?c . ?x ?p ?y", "true"),
    // rdfs3
    (
        "?y rdf:type ?c",
        "?p rdfs:range ?c . ?x ?p ?y",
        "!isLiteral(?y)",
    ),
    // rdfs9
    (
        "?x rdf:type ?d",
        "?c rdfs:subClassOf ?d . ?x rdf:type ?c",
        "true",
    ),
];

const OWL: &[Rule] = &[
    // eq-sym and eq-trans
    ("?y owl:sameAs ?x", "?x owl:sameAs ?y", "!isLiteral(?y)"),
    (
        "?x owl:sameAs ?z",
        "?x owl:sameAs ?y . ?y owl:sameAs ?z",
        "?x != ?z",
    ),
    // eq-rep-s, eq-rep-p and eq-rep-o
    (
        "?z ?p ?y",
        "?x owl:sameAs ?z . ?x ?p ?y",
        "?p != owl:sameAs && !isLiteral(?z)",
    ),
    ("?x ?q ?y", "?p owl:sameAs ?q . ?x ?p ?y", "isIRI(?q)"),
    (
        "?x ?p ?z",
        "?y owl:sameAs ?z . ?x ?p ?y",
        "?p != owl:sameAs",
    ),
    // scm-eqc1 and scm-eqp1
    (
        "?c rdfs:subClassOf ?d",
        "?c owl:equivalentClass ?d",
        "?c != ?d",
    ),
    (
        "?d rdfs:subClassOf ?c",
        "?c owl:equivalentClass ?d",
        "?c != ?d && !isLiteral(?d)",
    ),
    (
        "?p rdfs:subPropertyOf ?q",
        "?p owl:equivalentProperty ?q",
        "?p != ?q",
    ),
    (
        "?q rdfs:subPropertyOf ?p",
        "?p owl:equivalentProperty ?q",
        "?p != ?q && !isLiteral(?q)",
    ),
    // cax-eqc1 and cax-eqc2. The subquery makes FalkorDB start with the classes: without it, 2,000
    // nodes with a type take 10 seconds.
    (
        "?x rdf:type ?d",
        "?c owl:equivalentClass ?d . ?x rdf:type ?c",
        "true",
    ),
    (
        "?x rdf:type ?c",
        "{ SELECT ?c ?d { ?c owl:equivalentClass ?d } } ?x rdf:type ?d",
        "true",
    ),
    // prp-eqp1 and prp-eqp2
    (
        "?x ?q ?y",
        "?p owl:equivalentProperty ?q . ?x ?p ?y",
        "isIRI(?q)",
    ),
    (
        "?x ?p ?y",
        "?p owl:equivalentProperty ?q . ?x ?q ?y",
        "isIRI(?p)",
    ),
    // prp-inv1 and prp-inv2
    (
        "?y ?q ?x",
        "?p owl:inverseOf ?q . ?x ?p ?y",
        "isIRI(?q) && !isLiteral(?y)",
    ),
    (
        "?y ?p ?x",
        "?p owl:inverseOf ?q . ?x ?q ?y",
        "isIRI(?p) && !isLiteral(?y)",
    ),
    // prp-symp
    (
        "?y ?p ?x",
        "?p rdf:type owl:SymmetricProperty . ?x ?p ?y",
        "!isLiteral(?y)",
    ),
    // prp-trp
    (
        "?x ?p ?z",
        "?p rdf:type owl:TransitiveProperty . ?x ?p ?y . ?y ?p ?z",
        "true",
    ),
];

/// The rule for the default graph, or for a named graph as if it were the default graph
fn update((new, pattern, condition): &Rule, graph: Option<&str>) -> String {
    let with = graph.map(|graph| format!("WITH <{graph}> "));
    let with = with.unwrap_or_default();
    format!(
        "{PREFIXES}{with}INSERT {{ {new} }} WHERE {{ {pattern} FILTER({condition}) \
         FILTER NOT EXISTS {{ {new} }} }}"
    )
}

struct InferArgs<'a> {
    graph_key: &'a str,
    rules: Vec<&'static Rule>,
    /// The named graph for the results
    into: Option<&'a str>,
    timeout: Duration,
}

impl<'a> InferArgs<'a> {
    fn parse(args: &'a [ValkeyString]) -> Result<Self, ValkeyError> {
        let key = args.get(1).ok_or(ValkeyError::WrongArity)?;
        let (mut rdfs, mut owl) = (false, false);
        let mut timeout = DEFAULT_TIMEOUT;
        let mut into = None;
        let mut options = args[2..].iter();
        while let Some(option) = options.next() {
            let option = option.try_as_str()?;
            if option.eq_ignore_ascii_case("RDFS") {
                rdfs = true;
            } else if option.eq_ignore_ascii_case("OWL") {
                owl = true;
            } else if option.eq_ignore_ascii_case("INTO") {
                let graph = options.next().and_then(|value| value.try_as_str().ok());
                let graph = graph.filter(|graph| Iri::is_absolute(graph));
                into =
                    Some(graph.ok_or(ValkeyError::Str("INTO requires the IRI of a named graph"))?);
            } else if option.eq_ignore_ascii_case("TIMEOUT") {
                let millis = options
                    .next()
                    .and_then(|value| value.try_as_str().ok()?.parse().ok())
                    .ok_or(ValkeyError::Str(
                        "Invalid time limit. Must be integer milliseconds",
                    ))?;
                timeout = Duration::from_millis(millis);
            } else {
                return Err(ValkeyError::String(format!("Unknown argument: {option}")));
            }
        }
        if !rdfs && !owl {
            rdfs = true;
        }
        let rules = RDFS.iter().filter(|_| rdfs);
        Ok(Self {
            graph_key: key.try_as_str()?,
            rules: rules.chain(OWL.iter().filter(|_| owl)).collect(),
            into,
            timeout,
        })
    }
}

/// The named graph for the results of a run
struct Target<'a> {
    ctx: &'a Context,
    graph: &'a str,
    /// The start of a query with the name as a parameter, and the statements in this graph
    params: String,
    statements: String,
}

impl<'a> Target<'a> {
    fn new(ctx: &'a Context, graph: &'a str) -> Self {
        Self {
            ctx,
            graph,
            params: format!("CYPHER graph={} ", quoted(graph)),
            statements: format!(
                "MATCH (s)-[{}]->(o) WHERE r.graph = $graph",
                named_relationship()
            ),
        }
    }

    /// An error if the graph has statements of a user, which the next run would delete.
    fn check(&self, key: &str) -> Result<(), ValkeyError> {
        let query = format!(
            "{}{} AND r.inferred IS NULL RETURN 1 LIMIT 1",
            self.params, self.statements
        );
        let others = reply_rows(call(self.ctx, "GRAPH.RO_QUERY", &[key, &query])?, |_| {
            Some(())
        })?;
        if others.is_empty() {
            return Ok(());
        }
        Err(ValkeyError::String(format!(
            "The named graph <{}> has statements that RDF.INFER did not write. Nothing is changed, because \
             INTO replaces the whole graph",
            self.graph
        )))
    }

    /// Delete the results of the last run. Returns their number.
    fn clear(&self, key: &str) -> Result<i64, ValkeyError> {
        let graph = NamedNode::new(self.graph);
        clear(self.ctx, key, &UpdateTarget::Graph(graph))
    }

    /// Copy the default graph to this one, with a mark. `COPY` of SPARQL has limits for the size.
    fn fill(&self, key: &str) -> Result<(), ValkeyError> {
        self.write(
            key,
            &format!(
                "MATCH (s)-[r]->(o) WHERE type(r) <> '{NAMED_STATEMENT_TYPE}' AND {IS_STATEMENT} \
                 WITH DISTINCT s, r.predicate AS predicate, o \
                 CREATE (s)-[:`{NAMED_STATEMENT_TYPE}` \
                 {{predicate: predicate, graph: $graph, is_copy: true}}]->(o)"
            ),
        )
    }

    /// Delete the copies again, and mark the results.
    fn finish(&self, key: &str) -> Result<(), ValkeyError> {
        let statements = &self.statements;
        self.write(key, &format!("{statements} AND r.is_copy DELETE r"))?;
        self.write(key, &format!("{statements} SET r.inferred = true"))
    }

    fn write(&self, key: &str, query: &str) -> Result<(), ValkeyError> {
        let query = format!("{}{query}", self.params);
        call_replicated(self.ctx, "GRAPH.QUERY", &[key, &query]).map(drop)
    }
}

/// `RDF.INFER` command handler
///
/// Syntax: `RDF.INFER` <`graph_key`> [RDFS] [OWL] [INTO <named graph>] [TIMEOUT <ms>]
///
/// Works on a copy that replaces the graph at the end, so an error changes nothing. Without RDFS
/// and OWL, it uses the rules of RDFS. TIMEOUT is for the whole command and
/// checked before each rule and in its query, but not while a rule stores its results.
///
/// Returns: Array with [`rounds`, `statements_inserted`]
pub fn rdf_infer(ctx: &Context, args: Vec<ValkeyString>) -> ValkeyResult {
    let args = InferArgs::parse(&args)?;
    let key = args.graph_key;
    validate_graph_key(key)?;
    if ctx.open_key(&ctx.create_string(key)).is_null() {
        return Err(ValkeyError::String(format!("Graph '{key}' does not exist")));
    }
    let start = Instant::now();
    let steps = args
        .rules
        .iter()
        .map(|rule| prepare(&update(rule, args.into), &[], &[]).map(|(steps, _)| steps))
        .collect::<Result<Vec<_>, _>>()?;

    // Copying a large graph takes time, so find missing permissions first.
    for command in ["GRAPH.RO_QUERY", "GRAPH.QUERY"] {
        check_command_permissions(ctx, command, &[key, ""])?;
    }
    let registered = is_registered(ctx, key)?;
    if !registered {
        check_registration_permissions(ctx, key)?;
    }
    let unchanged =
        |found: i64| format!("nothing is changed ({found} new statements are discarded)");
    let time_left = |found| {
        let left = args.timeout.saturating_sub(start.elapsed());
        if left.is_zero() {
            return Err(ValkeyError::String(format!(
                "TIMEOUT The inference took too long, and {}",
                unchanged(found)
            )));
        }
        Ok(left)
    };
    let target = args.into.map(|graph| Target::new(ctx, graph));
    if let Some(target) = &target {
        target.check(key)?;
    }
    let copy = WorkingCopy::new(ctx, key)?;
    let old = target.as_ref().map(|target| target.clear(copy.key()));
    let old = old.transpose()?.unwrap_or(0);
    if let Some(target) = &target {
        target.fill(copy.key())?;
    }
    let mut total = 0;
    let mut round = 0;
    // No rule makes a new term, so this ends.
    loop {
        round += 1;
        let mut inserted = 0;
        for step in &steps {
            let left = time_left(total + inserted)?;
            let effect = Effect::Unchanged(unchanged(total + inserted));
            let (changes, result) = run_all(ctx, copy.key(), step, Some(left), &effect);
            result?;
            inserted += changes.1;
        }
        total += inserted;
        if inserted == 0 {
            if let Some(target) = target.filter(|_| total > 0 || old > 0) {
                target.finish(copy.key())?;
                time_left(total)?;
            }
            if total > 0 || old > 0 {
                copy.commit()?;
                if !registered {
                    register_graph(ctx, key)?;
                }
            }
            return Ok(ValkeyValue::Array(vec![
                ValkeyValue::Integer(round),
                ValkeyValue::Integer(total),
            ]));
        }
    }
}
