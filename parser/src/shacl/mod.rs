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

/// Maximum size of the text in a report
pub const MAX_REPORT: usize = 256 << 20;

/// Maximum number of subclasses to remember
const MAX_CLASSES: usize = 1_000_000;

/// Maximum number of results for shapes and nodes to remember
const MAX_KNOWN: usize = 1_000_000;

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
    check_time(deadline)?;
    let mut terms = Terms::default();
    let data = Graph::new(data, &mut terms);
    let shapes_graph = shapes.map(|shapes| Graph::new(shapes, &mut terms));
    let graph = shapes_graph.as_ref().unwrap_or(&data);
    let Shapes {
        shapes,
        mut targets,
    } = Reader::new(graph, &mut terms, deadline).read()?;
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
        assumed: 0,
        known: HashMap::new(),
        classes: HashMap::new(),
        class_count: 0,
    };

    // Check the nodes of a target before the next one: together they can be far more than there
    // are statements. Only the nodes of one shape are remembered.
    targets.sort_by_key(|(shape, _)| *shape);
    let mut results = Some(Vec::new());
    let mut last = None;
    let mut seen = HashSet::new();
    for (shape, target) in targets {
        check_time(deadline)?;
        if last.replace(shape) != Some(shape) {
            seen.clear();
        }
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
        for node in nodes {
            if seen.insert(node) {
                if let Err(Stop::Error(error)) = validator.check(shape, node, &mut results) {
                    return Err(error);
                }
            }
        }
    }
    check_time(deadline)?;
    report(&results.unwrap_or_default(), &shapes, &terms, deadline)
}

fn check_time(deadline: Option<Instant>) -> Result<(), ValidationError> {
    match deadline {
        Some(deadline) if Instant::now() >= deadline => Err(ValidationError::Timeout),
        _ => Ok(()),
    }
}

/// Why a check ends early
enum Stop {
    /// Only whether there is a finding matters, and there is one.
    Found,
    Error(ValidationError),
}

impl From<ValidationError> for Stop {
    fn from(error: ValidationError) -> Self {
        Self::Error(error)
    }
}

/// The findings, or `None` if only whether there are some matters
type Findings = Option<Vec<Finding>>;

fn push(findings: &mut Findings, finding: Finding) -> Result<(), Stop> {
    let findings = findings.as_mut().ok_or(Stop::Found)?;
    if findings.len() == MAX_RESULTS {
        return Err(Stop::Error(ValidationError::Invalid(format!(
            "There are more than {MAX_RESULTS} results. Validate less data or fewer shapes"
        ))));
    }
    findings.push(finding);
    Ok(())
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
    /// How many times one of them counted as valid
    assumed: usize,
    /// Whether nodes conform to shapes
    known: HashMap<(Id, Id), bool>,
    /// The subclasses of each class that a constraint names
    classes: HashMap<Id, HashSet<Id>>,
    class_count: usize,
}

impl Validator<'_> {
    fn conforms(&mut self, shape: Id, node: Id) -> Result<bool, ValidationError> {
        match self.check(shape, node, &mut None) {
            Ok(()) => Ok(true),
            Err(Stop::Found) => Ok(false),
            Err(Stop::Error(error)) => Err(error),
        }
    }

    /// Add what is wrong with a focus node.
    fn check(&mut self, id: Id, focus: Id, findings: &mut Findings) -> Result<(), Stop> {
        check_time(self.deadline)?;
        if self.shapes[&id].is_deactivated {
            return Ok(());
        }
        // SHACL leaves the meaning of recursive shapes open. A node that is being checked counts
        // as valid here, so that people who know each other can have one shape.
        if self.active.contains(&(id, focus)) {
            self.assumed += 1;
            return Ok(());
        }
        match self.known.get(&(id, focus)) {
            Some(true) => return Ok(()),
            Some(false) if findings.is_none() => return Err(Stop::Found),
            _ => {}
        }
        let depth = self.active.len();
        if depth == MAX_DEPTH {
            return Err(Stop::Error(ValidationError::Invalid(format!(
                "Shape {} refers to other shapes more than {MAX_DEPTH} times in turn",
                self.terms.get(id)
            ))));
        }
        let assumed = self.assumed;
        let count = findings.as_ref().map_or(0, Vec::len);
        self.active.push((id, focus));
        let result = self.check_constraints(id, focus, findings);
        self.active.truncate(depth);
        if matches!(result, Err(Stop::Error(_))) {
            return result;
        }
        // Shapes can refer to others many times. The result is the same each time, unless a node
        // counted as valid only because it was being checked.
        if self.assumed == assumed && self.known.len() < MAX_KNOWN {
            let is_valid = result.is_ok() && findings.as_ref().map_or(0, Vec::len) == count;
            self.known.insert((id, focus), is_valid);
        }
        result
    }

    fn check_constraints(
        &mut self,
        id: Id,
        focus: Id,
        findings: &mut Findings,
    ) -> Result<(), Stop> {
        let shape = &self.shapes[&id];
        let values = match &shape.path {
            None => vec![focus],
            Some(path) => self.follow(path, vec![focus], false)?,
        };
        for constraint in &shape.constraints {
            check_time(self.deadline)?;
            self.check_constraint(id, focus, &values, constraint, findings)?;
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
        check_time(self.deadline)?;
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
        findings: &mut Findings,
    ) -> Result<(), Stop> {
        let terms = self.terms;
        let data = self.data;
        let deadline = self.deadline;
        let component = component(constraint);
        let finding = |value: Option<Id>| Finding {
            shape,
            focus,
            predicate: None,
            value,
            component,
        };
        // Add a result for each value that is not valid.
        let mut each = |is_valid: &dyn Fn(Id) -> bool| -> Result<(), Stop> {
            for &value in values {
                check_time(deadline)?;
                if !is_valid(value) {
                    push(findings, finding(Some(value)))?;
                }
            }
            Ok(())
        };
        let literal = |id: Id| match terms.get(id) {
            Object::Literal(literal) => Some(literal),
            _ => None,
        };
        let order = |value: Id, limit: Id| compare(literal(value)?, literal(limit)?);
        // The text of an IRI or a literal
        let text = |id: Id| match terms.get(id) {
            Object::Iri(iri) => Some(iri.as_str()),
            Object::Literal(literal) => Some(literal.value()),
            Object::BlankNode(_) | Object::Triple(_) => None,
        };
        match constraint {
            Constraint::Class(_) if values.is_empty() => {}
            Constraint::Class(class) => {
                let rdf_type = self.rdf_type;
                let sub_class = self.sub_class;
                if !self.classes.contains_key(class) {
                    let found = Graph::closure(*class, |class| data.subjects(sub_class, class));
                    self.class_count += found.len();
                    if self.class_count > MAX_CLASSES {
                        self.classes.clear();
                        self.class_count = found.len();
                    }
                    self.classes.insert(*class, found.into_iter().collect());
                }
                let classes = &self.classes[class];
                each(&|value| {
                    let types = data.objects(value, rdf_type);
                    types.iter().any(|class| classes.contains(class))
                })?;
            }
            Constraint::Datatype(datatype) => each(&|value| {
                literal(value).is_some_and(|literal| {
                    Object::Iri(literal.datatype()) == *terms.get(*datatype)
                        && is_well_formed(literal)
                })
            })?,
            Constraint::NodeKind(kinds) => each(&|value| {
                let kind = match terms.get(value) {
                    Object::Iri(_) => NodeKind::Iri,
                    Object::BlankNode(_) => NodeKind::BlankNode,
                    Object::Literal(_) => NodeKind::Literal,
                    // SHACL knows no triple terms.
                    Object::Triple(_) => return false,
                };
                kinds.contains(&kind)
            })?,
            Constraint::MinCount(count) if values.len() < *count => push(findings, finding(None))?,
            Constraint::MaxCount(count) if values.len() > *count => push(findings, finding(None))?,
            Constraint::MinCount(_) | Constraint::MaxCount(_) => {}
            Constraint::MinExclusive(limit) => {
                each(&|value| order(value, *limit).is_some_and(Ordering::is_gt))?;
            }
            Constraint::MinInclusive(limit) => {
                each(&|value| order(value, *limit).is_some_and(Ordering::is_ge))?;
            }
            Constraint::MaxExclusive(limit) => {
                each(&|value| order(value, *limit).is_some_and(Ordering::is_lt))?;
            }
            Constraint::MaxInclusive(limit) => {
                each(&|value| order(value, *limit).is_some_and(Ordering::is_le))?;
            }
            Constraint::MinLength(length) => {
                each(&|value| text(value).is_some_and(|text| text.chars().count() >= *length))?;
            }
            Constraint::MaxLength(length) => {
                each(&|value| text(value).is_some_and(|text| text.chars().count() <= *length))?;
            }
            Constraint::Pattern {
                pattern,
                max_length,
            } => {
                let mut texts = values.iter().filter_map(|value| text(*value));
                if texts.any(|text| text.len() > *max_length) {
                    return Err(Stop::Error(ValidationError::Invalid(format!(
                        "A value is too long for the sh:pattern of {}, which can check at most \
                         {max_length} bytes",
                        terms.get(shape)
                    ))));
                }
                each(&|value| text(value).is_some_and(|text| pattern.is_match(text)))?;
            }
            Constraint::LanguageIn(ranges) => each(&|value| {
                let language = literal(value).and_then(Literal::language);
                language.is_some_and(|language| {
                    let language = language.to_ascii_lowercase();
                    ranges.iter().any(|range| {
                        if range == "*" {
                            return true;
                        }
                        let rest = language.strip_prefix(&**range);
                        rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
                    })
                })
            })?,
            Constraint::UniqueLang => {
                let mut counts: HashMap<String, usize> = HashMap::new();
                for language in values
                    .iter()
                    .filter_map(|value| literal(*value)?.language())
                {
                    *counts.entry(language.to_ascii_lowercase()).or_default() += 1;
                }
                for _ in counts.values().filter(|count| **count > 1) {
                    push(findings, finding(None))?;
                }
            }
            Constraint::Equals(predicate) => {
                let others = data.objects(focus, *predicate);
                let (known, expected) = (set(values), set(others));
                each(&|value| expected.contains(&value))?;
                for other in others.iter().filter(|other| !known.contains(other)) {
                    push(findings, finding(Some(*other)))?;
                }
            }
            Constraint::Disjoint(predicate) => {
                let others = set(data.objects(focus, *predicate));
                each(&|value| !others.contains(&value))?;
            }
            Constraint::LessThan(predicate) | Constraint::LessThanOrEquals(predicate) => {
                let or_equal = matches!(constraint, Constraint::LessThanOrEquals(_));
                for &value in values {
                    for &other in data.objects(focus, *predicate) {
                        check_time(deadline)?;
                        let order = order(value, other);
                        let is_valid =
                            order.is_some_and(|order| order.is_lt() || or_equal && order.is_eq());
                        if !is_valid {
                            push(findings, finding(Some(value)))?;
                        }
                    }
                }
            }
            Constraint::HasValue(value) if !values.contains(value) => {
                push(findings, finding(None))?
            }
            Constraint::HasValue(_) => {}
            Constraint::In(list) => each(&|value| list.contains(&value))?,
            Constraint::Closed(allowed) => {
                for &value in values {
                    for &(predicate, object) in data.of_subject(value) {
                        check_time(deadline)?;
                        if !allowed.contains(&predicate) {
                            let finding = Finding {
                                predicate: Some(predicate),
                                ..finding(Some(object))
                            };
                            push(findings, finding)?;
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
                        push(findings, finding(Some(value)))?;
                    }
                }
            }
            Constraint::Not(other) => {
                for &value in values {
                    if self.conforms(*other, value)? {
                        push(findings, finding(Some(value)))?;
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
                        push(findings, finding(Some(value)))?;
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
                    push(findings, finding(None))?;
                }
                if max.is_some_and(|max| count > max) {
                    let finding = Finding {
                        component: "QualifiedMaxCount",
                        ..finding(None)
                    };
                    push(findings, finding)?;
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
        Constraint::Pattern { .. } => "Pattern",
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

/// The start of the labels of new blank nodes
const REPORT: &str = "report-";

/// Writes a report in RDF
struct Writer<'a> {
    terms: &'a Terms,
    triples: Vec<Triple>,
    /// The labels in the data and shapes that new blank nodes could have
    used: HashSet<&'a str>,
    nodes: usize,
    /// The size of the text in all triples
    size: usize,
    deadline: Option<Instant>,
}

impl Writer<'_> {
    fn node(&mut self) -> Subject {
        loop {
            self.nodes += 1;
            let label = format!("{REPORT}{}", self.nodes);
            if !self.used.contains(&*label) {
                return Subject::BlankNode(BlankNode::new(label));
            }
        }
    }

    fn add(
        &mut self,
        subject: &Subject,
        predicate: String,
        object: Object,
    ) -> Result<(), ValidationError> {
        self.size += predicate.len() + subject_size(subject) + object.text_len();
        check_time(self.deadline)?;
        if self.size > MAX_REPORT {
            return Err(ValidationError::Invalid(format!(
                "The text of the report has more than {MAX_REPORT} bytes. Validate less data or \
                 fewer shapes"
            )));
        }
        let predicate = Iri::new_unchecked(predicate);
        self.triples.push(Triple {
            subject: subject.clone(),
            predicate,
            object,
        });
        Ok(())
    }

    fn sh(&mut self, subject: &Subject, name: &str, object: Object) -> Result<(), ValidationError> {
        self.add(subject, format!("{SH}{name}"), object)
    }

    fn list(&mut self, paths: &[Path]) -> Result<Object, ValidationError> {
        let mut rest = Object::Iri(Iri::new_unchecked(format!("{RDF}nil")));
        for path in paths.iter().rev() {
            let node = self.node();
            let first = self.path(path)?;
            self.add(&node, format!("{RDF}first"), first)?;
            self.add(&node, format!("{RDF}rest"), rest)?;
            rest = object(&node);
        }
        Ok(rest)
    }

    fn path(&mut self, path: &Path) -> Result<Object, ValidationError> {
        let (name, value) = match path {
            Path::Predicate(predicate) => return Ok(self.terms.get(*predicate).clone()),
            Path::Sequence(steps) => return self.list(steps),
            Path::Alternative(paths) => ("alternativePath", self.list(paths)?),
            Path::Inverse(path) => ("inversePath", self.path(path)?),
            Path::ZeroOrMore(path) => ("zeroOrMorePath", self.path(path)?),
            Path::OneOrMore(path) => ("oneOrMorePath", self.path(path)?),
            Path::ZeroOrOne(path) => ("zeroOrOnePath", self.path(path)?),
        };
        let node = self.node();
        self.sh(&node, name, value)?;
        Ok(object(&node))
    }
}

fn subject_size(subject: &Subject) -> usize {
    match subject {
        Subject::Iri(iri) => iri.as_str().len(),
        Subject::BlankNode(node) => node.label().len(),
    }
}

fn object(subject: &Subject) -> Object {
    match subject {
        Subject::Iri(iri) => Object::Iri(iri.clone()),
        Subject::BlankNode(node) => Object::BlankNode(node.clone()),
    }
}

fn report(
    findings: &[Finding],
    shapes: &HashMap<Id, Shape>,
    terms: &Terms,
    deadline: Option<Instant>,
) -> Result<ValidationReport, ValidationError> {
    let iri = |name: &str| Object::Iri(Iri::new_unchecked(format!("{SH}{name}")));
    let mut writer = Writer {
        terms,
        triples: Vec::new(),
        used: terms.labels(REPORT),
        nodes: 0,
        size: 0,
        deadline,
    };
    let conforms = findings.is_empty();
    let report = writer.node();
    writer.add(&report, format!("{RDF}type"), iri("ValidationReport"))?;
    let boolean = Iri::new_unchecked("http://www.w3.org/2001/XMLSchema#boolean");
    let value = Literal::with_datatype(conforms.to_string(), boolean);
    writer.sh(&report, "conforms", Object::Literal(value))?;
    for finding in findings {
        let shape = &shapes[&finding.shape];
        let result = writer.node();
        writer.sh(&report, "result", object(&result))?;
        writer.add(&result, format!("{RDF}type"), iri("ValidationResult"))?;
        writer.sh(&result, "focusNode", terms.get(finding.focus).clone())?;
        let path = match (finding.predicate, &shape.path) {
            (Some(predicate), _) => Some(terms.get(predicate).clone()),
            (None, path) => path.as_ref().map(|path| writer.path(path)).transpose()?,
        };
        if let Some(path) = path {
            writer.sh(&result, "resultPath", path)?;
        }
        if let Some(value) = finding.value {
            writer.sh(&result, "value", terms.get(value).clone())?;
        }
        writer.sh(&result, "resultSeverity", terms.get(shape.severity).clone())?;
        let component = format!("{}ConstraintComponent", finding.component);
        writer.sh(&result, "sourceConstraintComponent", iri(&component))?;
        writer.sh(&result, "sourceShape", terms.get(finding.shape).clone())?;
        for message in &shape.messages {
            writer.sh(&result, "resultMessage", terms.get(*message).clone())?;
        }
    }
    Ok(ValidationReport {
        conforms,
        results: findings.len(),
        triples: writer.triples,
    })
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::TurtleParser;
    use std::time::Duration;

    const PREFIXES: &str = "PREFIX sh: <http://www.w3.org/ns/shacl#> \
        PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> PREFIX : <urn:> \
        PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> ";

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
            // The values of the types, and not of the texts
            ("'16777216'^^xsd:float", "'16777217'^^xsd:float", true),
            ("16777216", "'16777217'^^xsd:float", true),
            (
                "100000000000000000000000000000000000000000001",
                "100000000000000000000000000000000000000000002",
                false,
            ),
            (
                "-100000000000000000000000000000000000000000001",
                "-100000000000000000000000000000000000000000002",
                true,
            ),
            ("-1.5", "-1.50", true),
            ("-1.5", "-1.4", false),
            ("+010.25", "10.3", false),
            ("-0.0", "0", true),
            ("0.1", "-7", true),
            ("true", "false", true),
            ("'16777217'^^xsd:float", "16777217e0", false),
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
            ("'inf'^^xsd:double", false),
            ("'Infinity'^^xsd:double", false),
            ("'nan'^^xsd:float", false),
            ("''^^xsd:float", false),
            ("'-INF'^^xsd:double", true),
            ("'NaN'^^xsd:float", true),
            ("'+1.5E-3'^^xsd:float", true),
            ("'GG'^^xsd:hexBinary", false),
            ("'0aF'^^xsd:hexBinary", false),
            ("'0aFF'^^xsd:hexBinary", true),
            ("''^^xsd:hexBinary", true),
            ("'YQ=='^^xsd:base64Binary", true),
            ("'Y W J j'^^xsd:base64Binary", true),
            ("''^^xsd:base64Binary", true),
            ("'YWI='^^xsd:base64Binary", true),
            ("'YR=='^^xsd:base64Binary", false),
            ("'YQ='^^xsd:base64Binary", false),
            ("'YQ'^^xsd:base64Binary", false),
            ("'===='^^xsd:base64Binary", false),
            ("'Y*=='^^xsd:base64Binary", false),
            ("'a  b'^^xsd:token", false),
            ("'a b'^^xsd:token", true),
            ("'a\\nb'^^xsd:normalizedString", false),
            ("'a  b'^^xsd:normalizedString", true),
            ("'en-GB'^^xsd:language", true),
            ("'e1'^^xsd:language", false),
            ("'en-'^^xsd:language", false),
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
        // The result for :B while :A counts as valid must not be the result for :B in :A.
        let shapes =
            ":R sh:targetNode :a ; sh:and ( :T :A ) . :T sh:or ( :B :C ) . :C a sh:NodeShape .
            :B sh:node :A . :A sh:or ( [ sh:not :B ] [ sh:class :Required ] ) .";
        assert_eq!(count(&format!("{shapes} :a a :Other .")), 1);
        assert_eq!(count(&format!("{shapes} :a a :Required .")), 0);
        let chain: String = (0..1000)
            .map(|i| format!(":n{i} :knows :n{} ; :name 1 .", i + 1))
            .collect();
        assert!(error(&format!("{shape} :a :knows :n0 ; :name 1 . {chain}")).contains("in turn"));
    }

    #[test]
    fn test_work_is_limited() {
        // There is nothing to compare with the many classes.
        let classes: String = (0..20_000)
            .map(|i| format!(":C{} rdfs:subClassOf :C{i} . :S sh:class :C{i} . ", i + 1))
            .collect();
        let graph = read(&format!("{classes} :S sh:targetNode :a ; sh:path :p ."));
        let deadline = Instant::now() + Duration::from_secs(5);
        assert!(validate(&graph, None, Some(deadline)).unwrap().conforms);
        // Each shape checks the next one twice.
        for (kind, expected) in [("sh:IRI", 0), ("sh:Literal", 1)] {
            let shapes: String = (0..60)
                .map(|i| format!(":S{i} sh:and ( :S{0} :S{0} ) . ", i + 1))
                .collect();
            let graph = format!("{shapes} :S0 sh:targetNode :a . :S60 sh:nodeKind {kind} .");
            assert_eq!(count(&graph), expected);
        }
        let shapes: String = (0..60)
            .map(|i| {
                let next = format!("sh:property :P{0}, :Q{0} ; sh:path :p . ", i + 1);
                format!(":P{i} {next} :Q{i} {next}")
            })
            .collect();
        let end = ":P60 sh:path :p . :Q60 sh:path :p . :a :p :a .";
        assert_eq!(count(&format!("{shapes} {end} :P0 sh:targetNode :a .")), 0);

        let values: Vec<_> = (0..400).map(|i| i.to_string()).collect();
        let values = values.join(", ");
        let shape = format!(":a :p {values} ; :q {values} . :S sh:targetNode :a ; sh:path :p ;");
        assert!(error(&format!(
            "{shape} sh:lessThan :q ; sh:lessThanOrEquals :q ."
        ))
        .contains("results"));
    }

    /// Validation must stop soon after its deadline, or with an error before it.
    fn check_stops(name: &str, turtle: &str) {
        let graph = read(turtle);
        let start = Instant::now();
        let result = validate(&graph, None, Some(start + Duration::from_millis(50)));
        assert!(result.is_err(), "{name}");
        assert!(start.elapsed() < Duration::from_secs(5), "{name}");
    }

    #[test]
    fn test_shared_parts_of_shapes_are_limited() {
        let list = |items: usize| vec![":x"; items].join(" ");
        let shapes = |count: usize, rest: &str| -> String {
            let shape = |i| format!(":S{i} sh:targetClass :C ; {rest} . ");
            (0..count).map(shape).collect()
        };
        let nodes =
            |count: usize| -> String { (0..count).map(|i| format!(":n{i} a :C . ")).collect() };
        // Each path has the next one twice.
        let paths: String = (0..45)
            .map(|i| format!("_:p{i} sh:alternativePath ( _:p{0} _:p{0} ) . ", i + 1))
            .collect();
        check_stops(
            "path",
            &format!("{paths} _:p45 sh:inversePath :p . :S sh:targetNode :a ; sh:path _:p0 ."),
        );
        // 2,000 shapes with the same list of 2,001 items
        assert!(error(&format!(
            ":l rdf:first :x ; rdf:rest ( {} ) . {}",
            list(2_000),
            shapes(2_000, "sh:in :l")
        ))
        .contains("parts"));
        check_stops(
            "targets",
            &format!("{} {}", shapes(5_000, "sh:nodeKind sh:IRI"), nodes(5_000)),
        );
        let ranges: Vec<_> = (0..5_000).map(|i| format!("'x{i}'")).collect();
        let values: Vec<_> = (0..50_000).map(|i| format!("'{i}'@en")).collect();
        check_stops(
            "languages",
            &format!(
                ":a :p {} . :S sh:targetNode :a ; sh:path :p ; sh:languageIn ( {} ) .",
                values.join(", "),
                ranges.join(" ")
            ),
        );
        let patterns: String = (0..500)
            .map(|i| {
                format!(
                    ":S{i} sh:targetNode :a ; sh:pattern '\\\\w{{{}}}' . ",
                    20 + i
                )
            })
            .collect();
        check_stops("patterns", &patterns);
        let types: String = (0..20_000)
            .map(|i| format!(":T{i} rdfs:subClassOf sh:NodeShape . :S a :T{i} . "))
            .collect();
        let graph = read(&format!("{types} :S sh:nodeKind 1 ."));
        let start = Instant::now();
        assert!(matches!(
            validate(&graph, None, None),
            Ok(report) if report.conforms
        ));
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn test_language_ranges() {
        for (range, invalid) in [("*", 1), ("en", 2), ("EN-gb", 3)] {
            let shape = format!(
                ":a :p 'a'@en, 'b'@en-GB, 'c'@fr, 'd' .
                 :S sh:targetNode :a ; sh:path :p ; sh:languageIn ( '{range}' ) ."
            );
            assert_eq!(count(&shape), invalid, "{range}");
        }
    }

    #[test]
    fn test_each_constraint() {
        for (data, constraint, invalid) in [
            (
                ":p :b, :c . :b a :D . :D rdfs:subClassOf :C",
                "sh:class :C",
                1,
            ),
            (":p 1, 'a'", "sh:datatype xsd:integer", 1),
            (":p :b, _:b, 1", "sh:nodeKind sh:BlankNodeOrIRI", 1),
            (":p 1, 2", "sh:maxCount 1", 1),
            (":p 1, 2, 3", "sh:minExclusive 1 ; sh:maxExclusive 3", 2),
            (":p 1, 2, 3", "sh:maxInclusive 2", 1),
            (":p 'a', 'abcd', _:b", "sh:minLength 2 ; sh:maxLength 3", 4),
            (":p 'AB', 'b', _:b", "sh:pattern '^a' ; sh:flags 'i'", 2),
            (":p 'a.b', 'aXb'", "sh:pattern 'a.b' ; sh:flags 'q'", 1),
            (":p 'a'@en, 'b'@EN, 'c'@fr", "sh:uniqueLang true", 1),
            (":p 1, 2 ; :q 2, 3, 4", "sh:equals :q", 3),
            (":p 1, 2 ; :q 2, 3", "sh:disjoint :q", 1),
            (":p 2 ; :q 2", "sh:lessThan :q", 1),
            (":p 2 ; :q 2", "sh:lessThanOrEquals :q", 0),
            (":p 1, 2, 3", "sh:in ( 1 2 )", 1),
            (":p 1, 'a'", "sh:not [ sh:datatype xsd:string ]", 1),
            (":p 1, 'a'", "sh:node [ sh:datatype xsd:string ]", 1),
            (
                ":p 1, 5",
                "sh:and ( [ sh:minInclusive 2 ] [ sh:maxInclusive 9 ] )",
                1,
            ),
            (
                ":p 1, 5",
                "sh:or ( [ sh:minInclusive 9 ] [ sh:maxInclusive 2 ] )",
                1,
            ),
            (
                ":p 1, 5",
                "sh:xone ( [ sh:minInclusive 0 ] [ sh:maxInclusive 2 ] )",
                1,
            ),
            (
                ":p :b . :b :q 1 ; :r 2",
                "sh:closed true ; sh:ignoredProperties ( :q )",
                1,
            ),
            (
                ":p 1, 2, 3",
                "sh:qualifiedValueShape [ sh:minInclusive 2 ] ; sh:qualifiedMaxCount 1",
                1,
            ),
            (
                ":p 1, 2, 3",
                "sh:qualifiedValueShape [ sh:minInclusive 3 ] ; sh:qualifiedMinCount 2",
                1,
            ),
        ] {
            let graph = format!(
                "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> :a {data} .
                 :S sh:targetSubjectsOf :p ; sh:path :p ; {constraint} ."
            );
            assert_eq!(count(&graph), invalid, "{data} / {constraint}");
        }
    }

    #[test]
    fn test_siblings_of_qualified_shapes() {
        let part = |class: &str| {
            format!(
                "sh:property [ sh:path :p ; sh:qualifiedValueShape [ sh:class {class} ] ;
                 sh:qualifiedValueShapesDisjoint true ; sh:qualifiedMinCount 1 ]"
            )
        };
        let shape = format!(":S sh:targetNode :a ; {} ; {} .", part(":T"), part(":F"));
        assert_eq!(
            count(&format!("{shape} :a :p :t, :f . :t a :T . :f a :F .")),
            0
        );
        // One value cannot be for both.
        assert_eq!(count(&format!("{shape} :a :p :t . :t a :T, :F .")), 2);
    }

    #[test]
    fn test_targets() {
        let person = "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> :a a :P ; :p :b . ";
        for target in [
            ":S sh:targetObjectsOf :p",
            ":S sh:targetClass :P",
            ":P a rdfs:Class, sh:NodeShape",
            ":Shape rdfs:subClassOf sh:NodeShape . :P a rdfs:Class, :Shape",
        ] {
            assert_eq!(
                count(&format!("{person} {target} ; sh:nodeKind sh:Literal .")),
                1,
                "{target}"
            );
        }
    }

    #[test]
    fn test_only_typed_shapes_are_targets_as_classes() {
        let data = "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> :a a :S . :S a rdfs:Class";
        for (shape, expected) in [
            (", sh:NodeShape ; sh:nodeKind sh:Literal .", 1),
            (", sh:PropertyShape ; sh:path :p ; sh:minCount 1 .", 1),
            ("; sh:nodeKind sh:Literal .", 0),
            ("; sh:targetNode 'ok' ; sh:nodeKind sh:Literal .", 0),
        ] {
            assert_eq!(count(&format!("{data} {shape}")), expected, "{shape}");
        }
    }

    #[test]
    fn test_terms_from_other_code() {
        let iri = |name: &str| Iri::new_unchecked(name.to_owned());
        let node = Subject::BlankNode(BlankNode::new("report-1"));
        // Both literals are the same term.
        let data = [
            Triple::new(node.clone(), iri("urn:p"), Literal::new("x")),
            Triple::new(node, iri("urn:p"), Literal::new("y")),
        ];
        let mut shapes = read(":S sh:targetSubjectsOf :p ; sh:property :T . :T sh:path :p .");
        let text = Literal::with_datatype("x", crate::rdf::xsd::string());
        shapes.push(Triple::new(
            iri("urn:T"),
            iri(&format!("{SH}hasValue")),
            text,
        ));
        assert!(validate(&data, Some(&shapes), None).unwrap().conforms);

        // So are two that write a language differently.
        let text = |language: &str| Literal::with_language("x", language).unwrap();
        let tagged = [Triple::new(iri("urn:a"), iri("urn:p"), text("en-GB"))];
        let value = Triple::new(iri("urn:T"), iri(&format!("{SH}hasValue")), text("en-gb"));
        let mut other = read(":S sh:targetSubjectsOf :p ; sh:property :T . :T sh:path :p .");
        other.push(value);
        assert!(validate(&tagged, Some(&other), None).unwrap().conforms);

        shapes.extend(read(":T sh:maxCount 1 ."));
        let report = validate(&data, Some(&shapes), None).unwrap();
        assert_eq!(report.results, 1);
        // The node of the data is not one of the report.
        let label = |triple: &&Triple| triple.subject.to_string() == "_:report-1";
        assert_eq!(report.triples.iter().filter(label).count(), 0);
    }

    #[test]
    fn test_a_past_deadline_is_an_error_without_targets() {
        let result = validate(&[], None, Some(Instant::now()));
        assert!(matches!(result, Err(ValidationError::Timeout)));
    }

    #[test]
    fn test_the_report() {
        let graph = read(
            ":a :p 1 . :S sh:targetNode :a ; sh:message 'wrong' ; sh:severity sh:Warning ;
             sh:nodeKind sh:Literal ; sh:property :T .
             :T sh:path ( [ sh:inversePath :q ] [ sh:zeroOrMorePath :p ]
             [ sh:oneOrMorePath :p ] [ sh:zeroOrOnePath [ sh:alternativePath ( :p :q ) ] ] ) ;
             sh:minCount 1 .",
        );
        let report = validate(&graph, None, None).unwrap();
        assert!(!report.conforms);
        assert_eq!(report.results, 2);
        let values = |name: &str| -> Vec<String> {
            let of_name = report.triples.iter();
            let mut values: Vec<_> = of_name
                .filter(|triple| triple.predicate.as_str().ends_with(&format!("#{name}")))
                .map(|triple| triple.object.to_string())
                .collect();
            values.sort();
            values
        };
        assert_eq!(values("conforms").len(), 1);
        assert_eq!(values("resultMessage"), ["\"wrong\""]);
        assert_eq!(values("sourceShape"), ["<urn:S>", "<urn:T>"]);
        assert_eq!(
            values("resultSeverity"),
            [format!("<{SH}Violation>"), format!("<{SH}Warning>")]
        );
        assert_eq!(values("value"), ["<urn:a>"]);
        // The path has the same structure as in the shape.
        assert_eq!(values("resultPath").len(), 1);
        for (name, uses) in [("inversePath", 1), ("zeroOrMorePath", 1), ("first", 6)] {
            assert_eq!(values(name).len(), uses, "{name}");
        }
    }

    #[test]
    fn test_only_results_count_for_the_limit() {
        // More than 100,000 pairs of values are wrong, but `sh:not` needs only one of them.
        let values: Vec<_> = (0..450).map(|i| i.to_string()).collect();
        let values = values.join(", ");
        let shape = format!(
            ":a :p {values} ; :q {values} .
             :S sh:targetNode :a ; sh:not [ sh:path :p ; sh:lessThan :q ] ."
        );
        assert_eq!(count(&shape), 0);
    }

    #[test]
    fn test_triple_terms_have_no_node_kind() {
        let data = ":a :p <<( _:report0 :q 1 )>> . :S sh:targetNode :a ; sh:property ";
        for (shape, expected) in [
            ("[ sh:path :p ; sh:nodeKind sh:BlankNodeOrIRI ]", 1),
            ("[ sh:path :p ; sh:minCount 1 ; sh:maxCount 1 ]", 0),
            ("[ sh:path :p ; sh:hasValue <<( _:report0 :q 1 )>> ]", 0),
            ("[ sh:path :p ; sh:pattern 'q' ]", 1),
        ] {
            assert_eq!(count(&format!("{data} {shape} .")), expected, "{shape}");
        }
    }

    #[test]
    fn test_integers() {
        let shape = |value: &str| {
            format!(":a :p 1 . :S sh:targetNode :a ; sh:property [ sh:path :p ; sh:maxCount {value} ] .")
        };
        for (value, expected) in [
            ("0", 1),
            ("'-0'^^xsd:integer", 1),
            ("'-00'^^xsd:integer", 1),
            ("'+01'^^xsd:integer", 0),
            ("99999999999999999999999999", 0),
        ] {
            assert_eq!(count(&shape(value)), expected, "{value}");
        }
        for value in ["-1", "'1'", "'--1'^^xsd:integer", "''^^xsd:integer", "1.0"] {
            assert!(
                error(&shape(value)).contains("must be an integer from 0"),
                "{value}"
            );
        }
    }

    #[test]
    fn test_unknown_flags_are_errors() {
        let shape =
            |flags: &str| format!(":S sh:targetNode 'A' ; sh:pattern '^a$' ; sh:flags '{flags}' .");
        assert_eq!(count(&shape("i")), 0);
        assert_eq!(count(&shape("")), 1);
        assert!(error(&shape("iz")).contains("sh:flags can only have"));
    }

    #[test]
    fn test_booleans() {
        let shape = |value: &str| format!(":a :p 1 . :S sh:targetNode :a ; sh:closed {value} .");
        assert_eq!(count(&shape("true")), 1);
        assert_eq!(count(&shape("false")), 0);
        assert_eq!(count(&shape("'1'^^xsd:boolean")), 0);
        for value in ["'yes'", "'yes'^^xsd:boolean", "'True'^^xsd:boolean"] {
            assert!(error(&shape(value)).contains("sh:closed must be true or false"));
        }
        let shape = ":S sh:targetNode :a ; sh:path :p ; sh:uniqueLang 'no'^^xsd:boolean .";
        assert!(error(shape).contains("sh:uniqueLang must be true or false"));
    }

    #[test]
    fn test_long_texts_need_small_patterns() {
        let shape = |pattern: &str| {
            let long = "a".repeat(200_000);
            format!(":S sh:targetNode '{long}' ; sh:pattern '{pattern}' .")
        };
        assert_eq!(count(&shape("^a+$")), 0);
        assert!(error(&shape("^a[ab]{5000}$")).contains("too long"));
    }

    #[test]
    fn test_the_size_of_a_report_is_limited() {
        let long = "x".repeat(1 << 20);
        let nodes: Vec<_> = (0..300).map(|i| format!(":n{i}")).collect();
        let graph = format!(
            ":S sh:targetNode {} ; sh:nodeKind sh:Literal ; sh:message '{long}' .",
            nodes.join(", ")
        );
        assert!(error(&graph).contains("The text of the report"));
        // The report repeats a path that the shapes graph has once.
        let paths: String = (0..14)
            .map(|i| format!("_:p{i} sh:alternativePath ( _:p{0} _:p{0} ) . ", i + 1))
            .collect();
        let start = Instant::now();
        let error_of_path = error(&format!(
            "{paths} _:p14 sh:inversePath <urn:{long}> .
             :S sh:targetNode :a ; sh:path _:p0 ; sh:minCount 1 ."
        ));
        assert!(error_of_path.contains("The text of the report"));
        assert!(start.elapsed() < Duration::from_secs(20));
        let graph = graph.replace(
            &format!("'{long}'"),
            &format!("'x'@{}x", "x-".repeat(1 << 19)),
        );
        assert!(error(&graph).contains("The text of the report"));
    }

    #[test]
    fn test_invalid_shapes_are_errors() {
        for (shape, message) in [
            ("sh:minCount 1", "needs sh:path"),
            ("sh:path :p ; sh:minCount 'x'", "sh:minCount"),
            ("sh:path :p ; sh:minCount '1'", "sh:minCount"),
            ("a sh:PropertyShape", "needs sh:path"),
            ("a sh:NodeShape ; sh:path :p", "cannot have sh:path"),
            ("sh:path :p, :q", "more than one sh:path"),
            ("sh:path [ :p :q ]", "valid path"),
            ("sh:path [ sh:inversePath ( :p ) ]", "valid path"),
            (
                "sh:path [ sh:inversePath :p ; sh:zeroOrMorePath :q ]",
                "valid path",
            ),
            ("sh:path [ sh:inversePath :p, :q ]", "valid path"),
            ("sh:node 'Missing'", "a literal cannot be a shape"),
            ("sh:node [ sh:path :p ]", "sh:node must have node shapes"),
            ("sh:deactivated 'x'^^xsd:boolean", "must be true or false"),
            ("sh:deactivated '1'^^xsd:boolean", "must be true or false"),
            ("sh:pattern 1", "sh:pattern must have the type"),
            ("sh:pattern 'a'@en", "sh:pattern must have the type"),
            ("sh:pattern 'a' ; sh:flags 1", "sh:flags must have the type"),
            ("sh:languageIn ( 'en'@fr )", "sh:languageIn must have"),
            ("sh:languageIn ( :en )", "sh:languageIn must have"),
            ("sh:severity 'warning'", "sh:severity must have IRIs"),
            ("sh:message :text", "sh:message must be a text"),
            ("sh:message 1", "sh:message must be a text"),
            ("sh:targetClass 'P'", "sh:targetClass must have IRIs"),
            ("sh:targetSubjectsOf 'p'", "sh:targetSubjectsOf must have"),
            ("sh:targetObjectsOf _:p", "sh:targetObjectsOf must have"),
            ("sh:class 'P'", "sh:class must have IRIs"),
            ("sh:datatype 'string'", "sh:datatype must have IRIs"),
            ("sh:equals 'p'", "sh:equals must have IRIs"),
            (
                "sh:closed true ; sh:ignoredProperties ( 'p' )",
                "sh:ignoredProperties must have IRIs",
            ),
            ("sh:or ( :T 'x' )", "a literal cannot be a shape"),
            ("sh:property [ sh:minCount 1 ]", "needs sh:path"),
            ("sh:pattern '('", "sh:pattern"),
            ("sh:nodeKind :x", "sh:nodeKind"),
            ("sh:in :x", "sh:in must be a list"),
            (
                "sh:and [ <http://www.w3.org/1999/02/22-rdf-syntax-ns#first> 1 ]",
                "sh:and",
            ),
            ("sh:sparql [ sh:select 'x' ]", "sh:sparql is not supported"),
            (
                "sh:entailment <http://www.w3.org/ns/entailment/RDFS>",
                "sh:entailment is not supported",
            ),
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
