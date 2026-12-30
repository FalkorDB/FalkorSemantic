//! SPARQL Update requests
//!
//! `ADD`, `COPY` and `MOVE` are parsed into the operations that define them.

use std::collections::HashSet;

use spargebra::algebra::{GraphPattern, GraphTarget};
use spargebra::term::{
    GraphName, GraphNamePattern, GroundQuad, GroundQuadPattern, GroundTermPattern,
    NamedNodePattern, Quad, QuadPattern, Term, Variable,
};
use spargebra::{GraphUpdateOperation, Query as ParsedQuery};

use super::ast::{NamedNode, SelectQuery, TermPattern, TriplePattern};
use super::error::{SparqlError, SparqlResult};
use super::parser::{convert_named_node_pattern, convert_query, convert_term_pattern};
use super::Query;
use super::{limits, triple_terms};

/// A statement that an update adds or removes, with variables for a template
#[derive(Debug, Clone)]
pub struct QuadTemplate {
    /// Subject, predicate and object
    pub triple: TriplePattern,
    /// The named graph, or `None` for the default graph
    pub graph: Option<TermPattern>,
}

/// The graphs that an operation removes the statements of
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateTarget {
    /// One named graph
    Graph(NamedNode),
    /// The default graph
    Default,
    /// All named graphs
    Named,
    /// The default graph and all named graphs
    All,
}

/// One operation of a SPARQL Update request
#[derive(Debug, Clone)]
pub enum UpdateOperation {
    /// `INSERT DATA`
    InsertData(Vec<QuadTemplate>),
    /// `DELETE DATA`
    DeleteData(Vec<QuadTemplate>),
    /// `DELETE` and `INSERT` for each solution of a pattern
    Modify {
        /// Templates of the statements to remove
        delete: Vec<QuadTemplate>,
        /// Templates of the statements to add
        insert: Vec<QuadTemplate>,
        /// The solutions, with the variables of the templates
        solutions: Box<SelectQuery>,
    },
    /// `CLEAR` or `DROP`. Graphs without statements are not stored, so both do the same.
    Clear {
        /// What to clear
        target: UpdateTarget,
        /// Whether the next operation copies another graph into this one. `COPY` and `MOVE` are
        /// parsed into these two, and the copy has the same solutions before and after this one.
        before_copy: bool,
    },
    /// `CREATE GRAPH`
    Create {
        /// The graph to create
        graph: NamedNode,
        /// Whether an existing graph is no error
        silent: bool,
    },
    /// `LOAD`
    Load {
        /// The document
        source: NamedNode,
        /// The named graph for the statements, or `None` for the default graph
        graph: Option<NamedNode>,
        /// Whether a failure is no error
        silent: bool,
    },
}

/// Whether the first two operations are the form of `COPY`: a `DROP` of a graph and the insertion
/// of all statements of another one.
fn is_replacement(operations: &[GraphUpdateOperation]) -> bool {
    let [GraphUpdateOperation::Drop { graph, .. }, GraphUpdateOperation::DeleteInsert {
        delete,
        insert,
        using: None,
        pattern,
    }, ..] = operations
    else {
        return false;
    };
    let (source, inner) = match &**pattern {
        GraphPattern::Graph {
            name: NamedNodePattern::NamedNode(name),
            inner,
        } => (GraphTarget::NamedNode(name.clone()), &**inner),
        pattern => (GraphTarget::DefaultGraph, pattern),
    };
    let GraphPattern::Bgp { patterns } = inner else {
        return false;
    };
    let ([read], [written]) = (patterns.as_slice(), insert.as_slice()) else {
        return false;
    };
    let target = match &written.graph_name {
        GraphNamePattern::NamedNode(name) => GraphTarget::NamedNode(name.clone()),
        GraphNamePattern::DefaultGraph => GraphTarget::DefaultGraph,
        GraphNamePattern::Variable(_) => return false,
    };
    delete.is_empty()
        && *graph == target
        && source != target
        && (&read.subject, &read.predicate, &read.object)
            == (&written.subject, &written.predicate, &written.object)
}

pub(super) fn convert_update(update: spargebra::Update) -> SparqlResult<Vec<UpdateOperation>> {
    let base = update.base_iri;
    let mut graph_bytes = 0;
    let before_copy: Vec<_> = (0..update.operations.len())
        .map(|index| is_replacement(&update.operations[index..]))
        .collect();
    update
        .operations
        .into_iter()
        .zip(before_copy)
        .map(|(operation, before_copy)| {
            Ok(match operation {
                GraphUpdateOperation::InsertData { data } => {
                    UpdateOperation::InsertData(data.into_iter().map(quad).collect())
                }
                GraphUpdateOperation::DeleteData { data } => {
                    UpdateOperation::DeleteData(data.into_iter().map(ground_quad).collect())
                }
                GraphUpdateOperation::DeleteInsert {
                    delete,
                    insert,
                    using,
                    pattern,
                } => {
                    let delete: Vec<_> = delete.into_iter().map(ground_pattern).collect();
                    let insert: Vec<_> = insert.into_iter().map(pattern_template).collect();
                    // `WITH` names only the default graph, while `USING` names the whole dataset.
                    let all_named = using.as_ref().is_some_and(|using| using.named.is_none());
                    let mut query = ParsedQuery::Select {
                        pattern: solutions_pattern(*pattern, &delete, &insert),
                        dataset: using,
                        base_iri: base.clone(),
                    };
                    triple_terms::expand(&mut query, None);
                    limits::check_size(&query, &mut graph_bytes)?;
                    let Query::Select(mut solutions) = convert_query("", query)? else {
                        return Err(SparqlError::parse("Unexpected form of an update pattern"));
                    };
                    if let Some(dataset) = &mut solutions.dataset {
                        dataset.all_named = all_named;
                    }
                    UpdateOperation::Modify {
                        delete,
                        insert,
                        solutions: Box::new(solutions),
                    }
                }
                GraphUpdateOperation::Load {
                    silent,
                    source,
                    destination,
                } => UpdateOperation::Load {
                    source: NamedNode::new(source.as_str()),
                    graph: match destination {
                        GraphName::NamedNode(graph) => Some(NamedNode::new(graph.as_str())),
                        GraphName::DefaultGraph => None,
                    },
                    silent,
                },
                GraphUpdateOperation::Clear { graph, .. }
                | GraphUpdateOperation::Drop { graph, .. } => UpdateOperation::Clear {
                    before_copy,
                    target: match graph {
                        GraphTarget::NamedNode(graph) => {
                            UpdateTarget::Graph(NamedNode::new(graph.as_str()))
                        }
                        GraphTarget::DefaultGraph => UpdateTarget::Default,
                        GraphTarget::NamedGraphs => UpdateTarget::Named,
                        GraphTarget::AllGraphs => UpdateTarget::All,
                    },
                },
                GraphUpdateOperation::Create { silent, graph } => UpdateOperation::Create {
                    graph: NamedNode::new(graph.as_str()),
                    silent,
                },
            })
        })
        .collect()
}

/// Select the variables of the templates.
fn solutions_pattern(
    pattern: GraphPattern,
    delete: &[QuadTemplate],
    insert: &[QuadTemplate],
) -> GraphPattern {
    let mut variables: Vec<Variable> = Vec::new();
    let mut seen = HashSet::new();
    let mut blank = false;
    for quad in delete.iter().chain(insert) {
        let triple = &quad.triple;
        let mut terms = vec![&triple.subject, &triple.predicate, &triple.object];
        terms.extend(&quad.graph);
        while let Some(term) = terms.pop() {
            match term {
                TermPattern::Triple(triple) => {
                    terms.extend([&triple.subject, &triple.predicate, &triple.object]);
                }
                TermPattern::Variable(variable) => {
                    if seen.insert(&variable.name) {
                        variables.push(Variable::new_unchecked(&variable.name));
                    }
                }
                TermPattern::BlankNode(_) => blank = true,
                TermPattern::NamedNode(_) | TermPattern::Literal(_) => {}
            }
        }
    }
    let project = GraphPattern::Project {
        inner: Box::new(pattern),
        variables,
    };
    // Each solution has its own blank nodes. Otherwise equal solutions give equal statements.
    if blank {
        project
    } else {
        GraphPattern::Distinct {
            inner: Box::new(project),
        }
    }
}

fn template(
    subject: TermPattern,
    predicate: &NamedNodePattern,
    object: TermPattern,
    graph: Option<TermPattern>,
) -> QuadTemplate {
    QuadTemplate {
        triple: TriplePattern {
            subject,
            predicate: convert_named_node_pattern(predicate),
            object,
        },
        graph,
    }
}

fn graph_name(graph: &GraphName) -> Option<TermPattern> {
    match graph {
        GraphName::NamedNode(graph) => Some(TermPattern::NamedNode(NamedNode::new(graph.as_str()))),
        GraphName::DefaultGraph => None,
    }
}

fn graph_pattern(graph: GraphNamePattern) -> Option<TermPattern> {
    let graph = match graph {
        GraphNamePattern::NamedNode(graph) => NamedNodePattern::NamedNode(graph),
        GraphNamePattern::Variable(variable) => NamedNodePattern::Variable(variable),
        GraphNamePattern::DefaultGraph => return None,
    };
    Some(convert_named_node_pattern(&graph))
}

fn quad(quad: Quad) -> QuadTemplate {
    template(
        convert_term_pattern(&Term::from(quad.subject).into()),
        &quad.predicate.into(),
        convert_term_pattern(&quad.object.into()),
        graph_name(&quad.graph_name),
    )
}

fn ground_quad(quad: GroundQuad) -> QuadTemplate {
    template(
        convert_term_pattern(&quad.subject.into()),
        &quad.predicate.into(),
        convert_term_pattern(&GroundTermPattern::from(quad.object).into()),
        graph_name(&quad.graph_name),
    )
}

fn pattern_template(quad: QuadPattern) -> QuadTemplate {
    template(
        convert_term_pattern(&quad.subject),
        &quad.predicate,
        convert_term_pattern(&quad.object),
        graph_pattern(quad.graph_name),
    )
}

fn ground_pattern(quad: GroundQuadPattern) -> QuadTemplate {
    let term = |term: GroundTermPattern| convert_term_pattern(&term.into());
    template(
        term(quad.subject),
        &quad.predicate,
        term(quad.object),
        graph_pattern(quad.graph_name),
    )
}
