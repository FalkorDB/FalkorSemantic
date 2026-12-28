//! Validation with SHACL Core
//!
//! [`validate`] checks a graph against [shapes](https://www.w3.org/TR/shacl/). It supports all
//! targets, paths and constraints of SHACL Core, and not SHACL-SPARQL.

mod graph;
mod shape;
mod value;

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::time::Instant;

use graph::{Graph, Id, Terms};
use shape::{Constraint, NodeKind, Path, Reader, Shape, Shapes, Target};
use value::{compare, is_well_formed};

use crate::rdf::{BlankNode, Iri, Literal, Object, Subject, Triple};

const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const SH: &str = "http://www.w3.org/ns/shacl#";

/// Maximum number of results in a report
const MAX_RESULTS: usize = 100_000;

/// How deeply shapes can refer to others for one focus node
const MAX_DEPTH: usize = 100;

/// Why there is no report
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationError {
    /// A shape is invalid, or has a feature that is not supported.
    Invalid(String),
    /// The deadline is over.
    Timeout,
}

/// The result of a validation
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationReport {
    /// Whether there are no results
    pub conforms: bool,
    /// The number of results
    pub results: usize,
    /// The report in RDF, with the SHACL vocabulary
    pub triples: Vec<Triple>,
}

/// Validate `data` against the shapes in `shapes`, or in `data` if this is `None`.
pub fn validate(
    data: &[Triple],
    shapes: Option<&[Triple]>,
    deadline: Option<Instant>,
) -> Result<ValidationReport, ValidationError> {
    let mut terms = Terms::default();
    let data = Graph::new(data, &mut terms);
    let shapes_graph = shapes.map(|shapes| Graph::new(shapes, &mut terms));
    let reader = Reader {
        graph: shapes_graph.as_ref().unwrap_or(&data),
        terms: &mut terms,
    };
    let Shapes { shapes, targets } = reader.read().map_err(ValidationError::Invalid)?;
    let rdf_type = terms.iri(&format!("{RDF}type"));
    let sub_class = terms.iri("http://www.w3.org/2000/01/rdf-schema#subClassOf");
    let mut validator = Validator {
        data: &data,
        shapes: &shapes,
        terms: &terms,
        rdf_type,
        sub_class,
        deadline,
        active: Vec::new(),
        classes: HashMap::new(),
    };

    let mut focus: Vec<(Id, Id)> = Vec::new();
    let mut seen = HashSet::new();
    for (shape, target) in targets {
        let nodes = match target {
            Target::Node(node) => vec![node],
            Target::Class(class) => {
                let classes = Graph::closure(class, |class| data.subjects(sub_class, class));
                let nodes = classes
                    .iter()
                    .flat_map(|class| data.subjects(rdf_type, *class));
                nodes.copied().collect()
            }
            Target::SubjectsOf(predicate) => {
                let statements = data.of_predicate(predicate).iter();
                statements.map(|(subject, _)| *subject).collect()
            }
            Target::ObjectsOf(predicate) => {
                let statements = data.of_predicate(predicate).iter();
                statements.map(|(_, object)| *object).collect()
            }
        };
        focus.extend(
            nodes
                .into_iter()
                .map(|node| (shape, node))
                .filter(|pair| seen.insert(*pair)),
        );
    }
    let mut results = Vec::new();
    for (shape, node) in focus {
        validator.check(shape, node, &mut results)?;
    }
    Ok(report(&results, &shapes, &terms))
}

/// A constraint that a node does not meet
struct Finding {
    shape: Id,
    focus: Id,
    /// The predicate for `sh:closed`, in place of the path of the shape
    predicate: Option<Id>,
    value: Option<Id>,
    component: &'static str,
}

struct Validator<'a> {
    data: &'a Graph,
    shapes: &'a HashMap<Id, Shape>,
    terms: &'a Terms,
    rdf_type: Id,
    sub_class: Id,
    deadline: Option<Instant>,
    /// The shapes and nodes that are being checked
    active: Vec<(Id, Id)>,
    /// The subclasses of each class that a constraint names
    classes: HashMap<Id, HashSet<Id>>,
}

impl Validator<'_> {
    fn check_time(&self) -> Result<(), ValidationError> {
        match self.deadline {
            Some(deadline) if Instant::now() >= deadline => Err(ValidationError::Timeout),
            _ => Ok(()),
        }
    }

    fn conforms(&mut self, shape: Id, node: Id) -> Result<bool, ValidationError> {
        let mut findings = Vec::new();
        self.check(shape, node, &mut findings)?;
        Ok(findings.is_empty())
    }

    /// Add what is wrong with a focus node.
    fn check(
        &mut self,
        id: Id,
        focus: Id,
        findings: &mut Vec<Finding>,
    ) -> Result<(), ValidationError> {
        self.check_time()?;
        let shape = &self.shapes[&id];
        // SHACL leaves the meaning of recursive shapes open. A node that is being checked counts
        // as valid here, so that people who know each other can have one shape.
        if shape.is_deactivated || self.active.contains(&(id, focus)) {
            return Ok(());
        }
        if self.active.len() == MAX_DEPTH {
            return Err(ValidationError::Invalid(format!(
                "Shape {} refers to other shapes more than {MAX_DEPTH} times in turn",
                self.terms.get(id)
            )));
        }
        self.active.push((id, focus));
        let values = match &shape.path {
            None => vec![focus],
            Some(path) => self.follow(path, vec![focus], false)?,
        };
        for constraint in &shape.constraints {
            self.check_constraint(id, focus, &values, constraint, findings)?;
        }
        self.active.pop();
        if findings.len() > MAX_RESULTS {
            return Err(ValidationError::Invalid(format!(
                "The report has more than {MAX_RESULTS} results. Validate less data or fewer shapes"
            )));
        }
        Ok(())
    }

    /// The nodes at the end of a path, each once
    fn follow(
        &self,
        path: &Path,
        nodes: Vec<Id>,
        is_inverse: bool,
    ) -> Result<Vec<Id>, ValidationError> {
        self.check_time()?;
        let mut seen = HashSet::new();
        let mut found = Vec::new();
        let mut add = |nodes: &[Id]| -> Vec<Id> {
            let nodes = nodes.iter().copied();
            let new: Vec<Id> = nodes.filter(|node| seen.insert(*node)).collect();
            found.extend(&new);
            new
        };
        match path {
            Path::Predicate(predicate) => {
                for node in nodes {
                    add(if is_inverse {
                        self.data.subjects(*predicate, node)
                    } else {
                        self.data.objects(node, *predicate)
                    });
                }
            }
            Path::Inverse(path) => return self.follow(path, nodes, !is_inverse),
            Path::Sequence(steps) => {
                let mut nodes = nodes;
                for i in 0..steps.len() {
                    let step = if is_inverse { steps.len() - 1 - i } else { i };
                    nodes = self.follow(&steps[step], nodes, is_inverse)?;
                }
                return Ok(nodes);
            }
            Path::Alternative(paths) => {
                for path in paths {
                    add(&self.follow(path, nodes.clone(), is_inverse)?);
                }
            }
            Path::ZeroOrOne(path) => {
                add(&nodes);
                add(&self.follow(path, nodes, is_inverse)?);
            }
            Path::ZeroOrMore(inner) | Path::OneOrMore(inner) => {
                if matches!(path, Path::ZeroOrMore(_)) {
                    add(&nodes);
                }
                let mut next = nodes;
                while !next.is_empty() {
                    next = add(&self.follow(inner, next, is_inverse)?);
                }
            }
        }
        Ok(found)
    }

    fn check_constraint(
        &mut self,
        shape: Id,
        focus: Id,
        values: &[Id],
        constraint: &Constraint,
        findings: &mut Vec<Finding>,
    ) -> Result<(), ValidationError> {
        let terms = self.terms;
        let data = self.data;
        let component = component(constraint);
        let finding = |value: Option<Id>| Finding {
            shape,
            focus,
            predicate: None,
            value,
            component,
        };
        // Add a result for each value that is not valid.
        let mut each = |is_valid: &dyn Fn(Id) -> bool| {
            let invalid = values.iter().filter(|value| !is_valid(**value));
            findings.extend(invalid.map(|value| finding(Some(*value))));
        };
        let literal = |id: Id| match terms.get(id) {
            Object::Literal(literal) => Some(literal),
            _ => None,
        };
        let order = |value: Id, limit: &Literal| compare(literal(value)?, limit);
        // The text of an IRI or a literal
        let text = |id: Id| match terms.get(id) {
            Object::Iri(iri) => Some(iri.as_str()),
            Object::Literal(literal) => Some(literal.value()),
            Object::BlankNode(_) => None,
        };
        match constraint {
            Constraint::Class(class) => {
                let rdf_type = self.rdf_type;
                let sub_class = self.sub_class;
                let classes = self.classes.entry(*class).or_insert_with(|| {
                    let classes = Graph::closure(*class, |class| data.subjects(sub_class, class));
                    classes.into_iter().collect()
                });
                each(&|value| {
                    let types = data.objects(value, rdf_type);
                    types.iter().any(|class| classes.contains(class))
                });
            }
            Constraint::Datatype(datatype) => each(&|value| {
                literal(value).is_some_and(|literal| {
                    Object::Iri(literal.datatype()) == *terms.get(*datatype)
                        && is_well_formed(literal)
                })
            }),
            Constraint::NodeKind(kinds) => each(&|value| {
                kinds.contains(&match terms.get(value) {
                    Object::Iri(_) => NodeKind::Iri,
                    Object::BlankNode(_) => NodeKind::BlankNode,
                    Object::Literal(_) => NodeKind::Literal,
                })
            }),
            Constraint::MinCount(count) if values.len() < *count => findings.push(finding(None)),
            Constraint::MaxCount(count) if values.len() > *count => findings.push(finding(None)),
            Constraint::MinCount(_) | Constraint::MaxCount(_) => {}
            Constraint::MinExclusive(limit) => {
                each(&|value| order(value, limit).is_some_and(Ordering::is_gt));
            }
            Constraint::MinInclusive(limit) => {
                each(&|value| order(value, limit).is_some_and(Ordering::is_ge));
            }
            Constraint::MaxExclusive(limit) => {
                each(&|value| order(value, limit).is_some_and(Ordering::is_lt));
            }
            Constraint::MaxInclusive(limit) => {
                each(&|value| order(value, limit).is_some_and(Ordering::is_le));
            }
            Constraint::MinLength(length) => {
                each(&|value| text(value).is_some_and(|text| text.chars().count() >= *length));
            }
            Constraint::MaxLength(length) => {
                each(&|value| text(value).is_some_and(|text| text.chars().count() <= *length));
            }
            Constraint::Pattern(pattern) => {
                each(&|value| text(value).is_some_and(|text| pattern.is_match(text)));
            }
            Constraint::LanguageIn(ranges) => each(&|value| {
                let language = literal(value).and_then(Literal::language);
                language.is_some_and(|language| {
                    let language = language.to_ascii_lowercase();
                    ranges.iter().any(|range| {
                        let rest = language.strip_prefix(&**range);
                        rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
                    })
                })
            }),
            Constraint::UniqueLang => {
                let mut counts: HashMap<String, usize> = HashMap::new();
                for language in values
                    .iter()
                    .filter_map(|value| literal(*value)?.language())
                {
                    *counts.entry(language.to_ascii_lowercase()).or_default() += 1;
                }
                let repeated = counts.values().filter(|count| **count > 1);
                findings.extend(repeated.map(|_| finding(None)));
            }
            Constraint::Equals(predicate) => {
                let others = data.objects(focus, *predicate);
                let (known, expected) = (set(values), set(others));
                each(&|value| expected.contains(&value));
                let missing = others.iter().filter(|other| !known.contains(other));
                findings.extend(missing.map(|other| finding(Some(*other))));
            }
            Constraint::Disjoint(predicate) => {
                let others = set(data.objects(focus, *predicate));
                each(&|value| !others.contains(&value));
            }
            Constraint::LessThan(predicate) | Constraint::LessThanOrEquals(predicate) => {
                let or_equal = matches!(constraint, Constraint::LessThanOrEquals(_));
                for &value in values {
                    self.check_time()?;
                    for &other in data.objects(focus, *predicate) {
                        let order = literal(other).and_then(|other| order(value, other));
                        let is_valid =
                            order.is_some_and(|order| order.is_lt() || or_equal && order.is_eq());
                        if !is_valid {
                            findings.push(finding(Some(value)));
                        }
                    }
                    if findings.len() > MAX_RESULTS {
                        break;
                    }
                }
            }
            Constraint::HasValue(value) if !values.contains(value) => findings.push(finding(None)),
            Constraint::HasValue(_) => {}
            Constraint::In(list) => each(&|value| list.contains(&value)),
            Constraint::Closed(allowed) => {
                for &value in values {
                    for &(predicate, object) in data.of_subject(value) {
                        if !allowed.contains(&predicate) {
                            findings.push(Finding {
                                predicate: Some(predicate),
                                ..finding(Some(object))
                            });
                        }
                    }
                }
            }
            Constraint::Property(property) => {
                for &value in values {
                    self.check(*property, value, findings)?;
                }
            }
            Constraint::Node(other) => {
                for &value in values {
                    if !self.conforms(*other, value)? {
                        findings.push(finding(Some(value)));
                    }
                }
            }
            Constraint::Not(other) => {
                for &value in values {
                    if self.conforms(*other, value)? {
                        findings.push(finding(Some(value)));
                    }
                }
            }
            Constraint::And(list) | Constraint::Or(list) | Constraint::Xone(list) => {
                for &value in values {
                    let mut count = 0;
                    for shape in list {
                        count += usize::from(self.conforms(*shape, value)?);
                    }
                    let is_valid = match constraint {
                        Constraint::And(_) => count == list.len(),
                        Constraint::Or(_) => count > 0,
                        _ => count == 1,
                    };
                    if !is_valid {
                        findings.push(finding(Some(value)));
                    }
                }
            }
            Constraint::Qualified {
                shape: other,
                siblings,
                min,
                max,
            } => {
                let mut count = 0;
                for &value in values {
                    let mut is_counted = self.conforms(*other, value)?;
                    for sibling in siblings {
                        is_counted = is_counted && !self.conforms(*sibling, value)?;
                    }
                    count += usize::from(is_counted);
                }
                if min.is_some_and(|min| count < min) {
                    findings.push(finding(None));
                }
                if max.is_some_and(|max| count > max) {
                    findings.push(Finding {
                        component: "QualifiedMaxCount",
                        ..finding(None)
                    });
                }
            }
        }
        Ok(())
    }
}

fn set(ids: &[Id]) -> HashSet<Id> {
    ids.iter().copied().collect()
}

const fn component(constraint: &Constraint) -> &'static str {
    match constraint {
        Constraint::Class(_) => "Class",
        Constraint::Datatype(_) => "Datatype",
        Constraint::NodeKind(_) => "NodeKind",
        Constraint::MinCount(_) => "MinCount",
        Constraint::MaxCount(_) => "MaxCount",
        Constraint::MinExclusive(_) => "MinExclusive",
        Constraint::MinInclusive(_) => "MinInclusive",
        Constraint::MaxExclusive(_) => "MaxExclusive",
        Constraint::MaxInclusive(_) => "MaxInclusive",
        Constraint::MinLength(_) => "MinLength",
        Constraint::MaxLength(_) => "MaxLength",
        Constraint::Pattern(_) => "Pattern",
        Constraint::LanguageIn(_) => "LanguageIn",
        Constraint::UniqueLang => "UniqueLang",
        Constraint::Equals(_) => "Equals",
        Constraint::Disjoint(_) => "Disjoint",
        Constraint::LessThan(_) => "LessThan",
        Constraint::LessThanOrEquals(_) => "LessThanOrEquals",
        Constraint::Not(_) => "Not",
        Constraint::And(_) => "And",
        Constraint::Or(_) => "Or",
        Constraint::Xone(_) => "Xone",
        Constraint::Node(_) => "Node",
        Constraint::Property(_) => "Property",
        Constraint::Qualified { .. } => "QualifiedMinCount",
        Constraint::Closed(_) => "Closed",
        Constraint::HasValue(_) => "HasValue",
        Constraint::In(_) => "In",
    }
}

/// Writes a report in RDF
struct Writer<'a> {
    terms: &'a Terms,
    triples: Vec<Triple>,
    nodes: usize,
}

impl Writer<'_> {
    fn node(&mut self) -> Subject {
        self.nodes += 1;
        // Not a label of a stored node, which starts with `b`, or of one in a file
        Subject::BlankNode(BlankNode::new(format!("report-{}", self.nodes)))
    }

    fn add(&mut self, subject: &Subject, predicate: String, object: Object) {
        let predicate = Iri::new_unchecked(predicate);
        self.triples.push(Triple {
            subject: subject.clone(),
            predicate,
            object,
        });
    }

    fn sh(&mut self, subject: &Subject, name: &str, object: Object) {
        self.add(subject, format!("{SH}{name}"), object);
    }

    fn list(&mut self, paths: &[Path]) -> Object {
        let mut rest = Object::Iri(Iri::new_unchecked(format!("{RDF}nil")));
        for path in paths.iter().rev() {
            let node = self.node();
            let first = self.path(path);
            self.add(&node, format!("{RDF}first"), first);
            self.add(&node, format!("{RDF}rest"), rest);
            rest = object(&node);
        }
        rest
    }

    fn path(&mut self, path: &Path) -> Object {
        let (name, value) = match path {
            Path::Predicate(predicate) => return self.terms.get(*predicate).clone(),
            Path::Sequence(steps) => return self.list(steps),
            Path::Alternative(paths) => ("alternativePath", self.list(paths)),
            Path::Inverse(path) => ("inversePath", self.path(path)),
            Path::ZeroOrMore(path) => ("zeroOrMorePath", self.path(path)),
            Path::OneOrMore(path) => ("oneOrMorePath", self.path(path)),
            Path::ZeroOrOne(path) => ("zeroOrOnePath", self.path(path)),
        };
        let node = self.node();
        self.sh(&node, name, value);
        object(&node)
    }
}

fn object(subject: &Subject) -> Object {
    match subject {
        Subject::Iri(iri) => Object::Iri(iri.clone()),
        Subject::BlankNode(node) => Object::BlankNode(node.clone()),
    }
}

fn report(findings: &[Finding], shapes: &HashMap<Id, Shape>, terms: &Terms) -> ValidationReport {
    let iri = |name: &str| Object::Iri(Iri::new_unchecked(format!("{SH}{name}")));
    let mut writer = Writer {
        terms,
        triples: Vec::new(),
        nodes: 0,
    };
    let conforms = findings.is_empty();
    let report = writer.node();
    writer.add(&report, format!("{RDF}type"), iri("ValidationReport"));
    let boolean = Iri::new_unchecked("http://www.w3.org/2001/XMLSchema#boolean");
    let value = Literal::with_datatype(conforms.to_string(), boolean);
    writer.sh(&report, "conforms", Object::Literal(value));
    for finding in findings {
        let shape = &shapes[&finding.shape];
        let result = writer.node();
        writer.sh(&report, "result", object(&result));
        writer.add(&result, format!("{RDF}type"), iri("ValidationResult"));
        writer.sh(&result, "focusNode", terms.get(finding.focus).clone());
        let path = match (finding.predicate, &shape.path) {
            (Some(predicate), _) => Some(terms.get(predicate).clone()),
            (None, path) => path.as_ref().map(|path| writer.path(path)),
        };
        if let Some(path) = path {
            writer.sh(&result, "resultPath", path);
        }
        if let Some(value) = finding.value {
            writer.sh(&result, "value", terms.get(value).clone());
        }
        writer.sh(&result, "resultSeverity", terms.get(shape.severity).clone());
        let component = format!("{}ConstraintComponent", finding.component);
        writer.sh(&result, "sourceConstraintComponent", iri(&component));
        writer.sh(&result, "sourceShape", terms.get(finding.shape).clone());
        for message in &shape.messages {
            writer.sh(&result, "resultMessage", terms.get(*message).clone());
        }
    }
    ValidationReport {
        conforms,
        results: findings.len(),
        triples: writer.triples,
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::TurtleParser;
    use std::time::Duration;

    const PREFIXES: &str = "PREFIX sh: <http://www.w3.org/ns/shacl#> \
        PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> PREFIX : <urn:> ";

    fn read(turtle: &str) -> Vec<Triple> {
        let mut parser = TurtleParser::new();
        parser.parse(&format!("{PREFIXES}{turtle}")).unwrap()
    }

    fn count(turtle: &str) -> usize {
        validate(&read(turtle), None, None).unwrap().results
    }

    fn error(turtle: &str) -> String {
        match validate(&read(turtle), None, None) {
            Err(ValidationError::Invalid(message)) => message,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn test_paths_in_both_directions() {
        let data = ":a :p :b . :b :q :c . :c :r :d . :x :q :b .";
        for (node, path, value) in [
            (":c", "[ sh:inversePath ( :p :q ) ]", ":a"),
            (":d", "[ sh:inversePath ( :p :q :r ) ]", ":a"),
            (":a", "( [ sh:zeroOrOnePath :p ] :q )", ":c"),
            (
                ":c",
                "[ sh:inversePath [ sh:oneOrMorePath [ sh:alternativePath ( :p :q ) ] ] ]",
                ":a",
            ),
        ] {
            let shape = |value: &str| {
                format!("{data} :S sh:targetNode {node} ; sh:path {path} ; sh:hasValue {value} .")
            };
            assert_eq!(count(&shape(value)), 0, "{path}");
            assert_eq!(count(&shape(":none")), 1, "{path}");
        }
        // A cycle ends, and contains its start only if a path leads back.
        let cycle = ":a :p :b . :b :p :a . :S sh:targetNode :a ; sh:path [ sh:oneOrMorePath :p ] ;";
        assert_eq!(
            count(&format!("{cycle} sh:minCount 2 ; sh:maxCount 2 .")),
            0
        );
    }

    #[test]
    fn test_values_of_literals() {
        for (value, limit, is_valid) in [
            ("1", "1.0", true),
            ("0.5", "1e0", false),
            ("'2'", "1", false),
            ("'b'", "'a'", true),
            ("'2020-01-02'^^xsd:date", "'2020-01-01'^^xsd:date", true),
            (
                "'2020-01-02'^^xsd:date",
                "'2020-01-01T00:00:00'^^xsd:dateTime",
                false,
            ),
            ("'x'^^xsd:integer", "1", false),
            (":iri", "1", false),
        ] {
            let shape = format!(":S sh:targetNode {value} ; sh:minInclusive {limit} .");
            assert_eq!(count(&shape), usize::from(!is_valid), "{value} >= {limit}");
        }
        for (value, is_valid) in [
            ("'-129'^^xsd:byte", false),
            ("'-128'^^xsd:byte", true),
            (
                "'99999999999999999999999999999999999999999999'^^xsd:integer",
                true,
            ),
            (
                "'99999999999999999999999999999999999999999999'^^xsd:long",
                false,
            ),
            ("'1.'^^xsd:decimal", true),
            ("'1e3'^^xsd:decimal", false),
            ("'2023-02-29'^^xsd:date", false),
            ("'TRUE'^^xsd:boolean", false),
        ] {
            let datatype = value.split_once("^^").unwrap().1;
            let shape = format!(":S sh:targetNode {value} ; sh:datatype {datatype} .");
            assert_eq!(count(&shape), usize::from(!is_valid), "{value}");
        }
    }

    #[test]
    fn test_recursive_shapes_end() {
        let shape = ":P sh:targetNode :a ; sh:property [ sh:path :knows ; sh:node :P ] ;
            sh:property [ sh:path :name ; sh:minCount 1 ] .";
        assert_eq!(
            count(&format!(
                "{shape} :a :knows :b ; :name 1 . :b :knows :a ; :name 1 ."
            )),
            0
        );
        assert_eq!(
            count(&format!("{shape} :a :knows :b ; :name 1 . :b :knows :a .")),
            1
        );
        let chain: String = (0..1000)
            .map(|i| format!(":n{i} :knows :n{} ; :name 1 .", i + 1))
            .collect();
        assert!(error(&format!("{shape} :a :knows :n0 ; :name 1 . {chain}")).contains("in turn"));
    }

    #[test]
    fn test_work_is_limited() {
        // Each shape checks the next one twice.
        let shapes: String = (0..60)
            .map(|i| format!(":S{i} sh:and ( :S{0} :S{0} ) . ", i + 1))
            .collect();
        let graph = read(&format!(
            "{shapes} :S0 sh:targetNode :a . :S60 sh:nodeKind sh:IRI ."
        ));
        let deadline = Instant::now() + Duration::from_millis(50);
        assert_eq!(
            validate(&graph, None, Some(deadline)),
            Err(ValidationError::Timeout)
        );

        let values: Vec<_> = (0..400).map(|i| i.to_string()).collect();
        let values = values.join(", ");
        let shape = format!(":a :p {values} ; :q {values} . :S sh:targetNode :a ; sh:path :p ;");
        assert!(error(&format!(
            "{shape} sh:lessThan :q ; sh:lessThanOrEquals :q ."
        ))
        .contains("results"));
    }

    #[test]
    fn test_invalid_shapes_are_errors() {
        for (shape, message) in [
            ("sh:minCount 1", "needs sh:path"),
            ("sh:path :p ; sh:minCount 'x'", "sh:minCount"),
            ("sh:path :p, :q", "more than one sh:path"),
            ("sh:path [ :p :q ]", "valid path"),
            ("sh:path [ sh:inversePath ( :p ) ]", "valid path"),
            ("sh:property [ sh:minCount 1 ]", "needs sh:path"),
            ("sh:pattern '('", "sh:pattern"),
            ("sh:nodeKind :x", "sh:nodeKind"),
            ("sh:in :x", "sh:in must be a list"),
            (
                "sh:and [ <http://www.w3.org/1999/02/22-rdf-syntax-ns#first> 1 ]",
                "sh:and",
            ),
            ("sh:sparql [ sh:select 'x' ]", "sh:sparql is not supported"),
        ] {
            let error = error(&format!(":S sh:targetNode :a ; {shape} ."));
            assert!(error.contains(message), "{shape}: {error}");
        }
        assert_eq!(
            count(":S sh:targetNode :a ; sh:minCount 1 ; sh:deactivated true ."),
            0
        );
        let cyclic = "_:l <http://www.w3.org/1999/02/22-rdf-syntax-ns#first> :x ;
            <http://www.w3.org/1999/02/22-rdf-syntax-ns#rest> _:l .";
        assert!(error(&format!("{cyclic} :S sh:targetNode :a ; sh:in _:l .")).contains("list"));
        assert!(
            error(":S sh:targetNode :a ; sh:path _:p . _:p sh:inversePath _:p .")
                .contains("valid path")
        );
    }
}
