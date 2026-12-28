//! Reads shapes from their statements

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use regex::{Regex, RegexBuilder};

use super::graph::{Graph, Id, Terms};
use super::value::is_well_formed;
use super::{check_time, ValidationError};
use crate::rdf::{xsd, Literal, Object, RDF_LANG_STRING};

const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const SH: &str = "http://www.w3.org/ns/shacl#";

const TARGETS: &[&str] = &[
    "targetNode",
    "targetClass",
    "targetSubjectsOf",
    "targetObjectsOf",
];

/// The parameters of the constraints of SHACL Core
const PARAMETERS: &[&str] = &[
    "and",
    "class",
    "closed",
    "datatype",
    "disjoint",
    "equals",
    "flags",
    "hasValue",
    "ignoredProperties",
    "in",
    "languageIn",
    "lessThan",
    "lessThanOrEquals",
    "maxCount",
    "maxExclusive",
    "maxInclusive",
    "maxLength",
    "minCount",
    "minExclusive",
    "minInclusive",
    "minLength",
    "node",
    "nodeKind",
    "not",
    "or",
    "pattern",
    "property",
    "qualifiedMaxCount",
    "qualifiedMinCount",
    "qualifiedValueShape",
    "qualifiedValueShapesDisjoint",
    "uniqueLang",
    "xone",
];

/// How deeply paths can be nested
const MAX_PATH_DEPTH: usize = 50;

/// How many steps of paths and items of lists all shapes can have. Shapes can share paths and
/// lists, so there can be far more of them than statements.
const MAX_ITEMS: usize = 2_000_000;

/// Maximum size of the text of a pattern
const MAX_PATTERN: usize = 1 << 16;

/// The sizes that a compiled pattern can have, and the size of all together
const PATTERN_SIZES: [usize; 2] = [1 << 16, 1 << 20];
const MAX_PATTERN_SIZES: usize = 1 << 27;

/// Maximum size of a compiled pattern times the length of a text. Nothing can stop a match, which
/// takes up to about 0.6 seconds at this limit.
const MAX_MATCH: usize = 1 << 34;

#[derive(Debug)]
pub(super) enum Path {
    Predicate(Id),
    Inverse(Box<Self>),
    Sequence(Vec<Self>),
    Alternative(Vec<Self>),
    ZeroOrMore(Box<Self>),
    OneOrMore(Box<Self>),
    ZeroOrOne(Box<Self>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NodeKind {
    Iri,
    BlankNode,
    Literal,
}

/// A constraint, with the numbers of shapes that it refers to
#[derive(Debug)]
pub(super) enum Constraint {
    Class(Id),
    Datatype(Id),
    NodeKind(Vec<NodeKind>),
    MinCount(usize),
    MaxCount(usize),
    MinExclusive(Id),
    MinInclusive(Id),
    MaxExclusive(Id),
    MaxInclusive(Id),
    MinLength(usize),
    MaxLength(usize),
    Pattern {
        pattern: Regex,
        /// The longest text that it can be used for
        max_length: usize,
    },
    LanguageIn(Vec<String>),
    UniqueLang,
    Equals(Id),
    Disjoint(Id),
    LessThan(Id),
    LessThanOrEquals(Id),
    Not(Id),
    And(Vec<Id>),
    Or(Vec<Id>),
    Xone(Vec<Id>),
    Node(Id),
    Property(Id),
    Qualified {
        shape: Id,
        /// The other shapes that a value must not conform to
        siblings: Vec<Id>,
        min: Option<usize>,
        max: Option<usize>,
    },
    /// The predicates that are allowed
    Closed(HashSet<Id>),
    HasValue(Id),
    In(HashSet<Id>),
}

#[derive(Debug)]
pub(super) struct Shape {
    pub path: Option<Path>,
    pub is_deactivated: bool,
    pub severity: Id,
    pub messages: Vec<Id>,
    pub constraints: Vec<Constraint>,
}

/// All shapes that targets lead to
pub(super) struct Shapes {
    pub shapes: HashMap<Id, Shape>,
    /// The shapes with their focus nodes
    pub targets: Vec<(Id, Target)>,
}

#[derive(Debug)]
pub(super) enum Target {
    Node(Id),
    Class(Id),
    SubjectsOf(Id),
    ObjectsOf(Id),
}

pub(super) struct Reader<'a> {
    graph: &'a Graph,
    terms: &'a mut Terms,
    deadline: Option<Instant>,
    items: usize,
    /// The compiled patterns, by the numbers of the pattern and its flags
    patterns: HashMap<(Id, Option<Id>), (Regex, usize)>,
    pattern_sizes: usize,
    /// The subclasses of `sh:NodeShape` and `sh:PropertyShape`
    shape_classes: HashSet<(Id, Id)>,
}

impl<'a> Reader<'a> {
    pub fn new(graph: &'a Graph, terms: &'a mut Terms, deadline: Option<Instant>) -> Self {
        Self {
            graph,
            terms,
            deadline,
            items: 0,
            patterns: HashMap::new(),
            pattern_sizes: 0,
            shape_classes: HashSet::new(),
        }
    }

    /// Count steps of paths and items of lists.
    fn spend(&mut self, items: usize) -> Result<(), ValidationError> {
        check_time(self.deadline)?;
        self.items += items;
        if self.items > MAX_ITEMS {
            return Err(ValidationError::Invalid(format!(
                "The paths and lists of all shapes have more than {MAX_ITEMS} parts"
            )));
        }
        Ok(())
    }

    pub fn read(mut self) -> Result<Shapes, ValidationError> {
        let mut targets = Vec::new();
        for (name, target) in [
            ("targetNode", Target::Node as fn(Id) -> Target),
            ("targetClass", Target::Class),
            ("targetSubjectsOf", Target::SubjectsOf),
            ("targetObjectsOf", Target::ObjectsOf),
        ] {
            let predicate = self.sh(name);
            for &(shape, value) in self.graph.of_predicate(predicate) {
                targets.push((shape, target(value)));
            }
        }
        // A class that is a shape is the target of itself.
        let rdf_type = self.terms.iri(&format!("{RDF}type"));
        let sub_class = self
            .terms
            .iri("http://www.w3.org/2000/01/rdf-schema#subClassOf");
        let class = self.terms.iri("http://www.w3.org/2000/01/rdf-schema#Class");
        let classes = Graph::closure(class, |class| self.graph.subjects(sub_class, class));
        for kind in ["NodeShape", "PropertyShape"] {
            let kind = self.sh(kind);
            let kinds = Graph::closure(kind, |class| self.graph.subjects(sub_class, class));
            self.shape_classes
                .extend(kinds.iter().map(|class| (kind, *class)));
        }
        let shapes = self.all_shapes()?;
        let mut seen = HashSet::new();
        for class in classes {
            for &shape in self.graph.subjects(rdf_type, class) {
                check_time(self.deadline)?;
                // A shape can have any number of these types.
                if shapes.contains(&shape) && seen.insert(shape) {
                    targets.push((shape, Target::Class(shape)));
                }
            }
        }
        for name in ["sparql", "target", "entailment"] {
            let predicate = self.sh(name);
            if let Some((shape, _)) = self.graph.of_predicate(predicate).first() {
                return Err(self.error(*shape, &format!("sh:{name} is not supported")));
            }
        }

        let mut shapes = HashMap::new();
        let mut open: Vec<Id> = targets.iter().map(|(shape, _)| *shape).collect();
        while let Some(id) = open.pop() {
            if shapes.contains_key(&id) {
                continue;
            }
            let shape = self.shape(id)?;
            for constraint in &shape.constraints {
                match constraint {
                    Constraint::Not(shape)
                    | Constraint::Node(shape)
                    | Constraint::Property(shape) => {
                        open.push(*shape);
                    }
                    Constraint::And(list) | Constraint::Or(list) | Constraint::Xone(list) => {
                        open.extend(list);
                    }
                    Constraint::Qualified {
                        shape, siblings, ..
                    } => {
                        open.push(*shape);
                        open.extend(siblings);
                    }
                    _ => {}
                }
            }
            shapes.insert(id, shape);
        }
        Ok(Shapes { shapes, targets })
    }

    /// All nodes that are shapes: those with such a type, a target or a parameter, and those that
    /// other shapes refer to. See <https://www.w3.org/TR/shacl/#shapes>.
    fn all_shapes(&mut self) -> Result<HashSet<Id>, ValidationError> {
        let rdf_type = self.terms.iri(&format!("{RDF}type"));
        let mut shapes = HashSet::new();
        for (_, kind) in &self.shape_classes {
            shapes.extend(self.graph.subjects(rdf_type, *kind));
        }
        let mut lists = HashSet::new();
        for name in TARGETS.iter().chain(PARAMETERS) {
            check_time(self.deadline)?;
            let predicate = self.sh(name);
            for &(shape, value) in self.graph.of_predicate(predicate) {
                shapes.insert(shape);
                match *name {
                    "not" | "node" | "property" | "qualifiedValueShape" => {
                        shapes.insert(value);
                    }
                    "and" | "or" | "xone" => {
                        lists.insert(value);
                    }
                    _ => {}
                }
            }
        }
        for list in lists {
            shapes.extend(self.list(list)?.unwrap_or_default());
        }
        Ok(shapes)
    }

    fn sh(&mut self, name: &str) -> Id {
        self.terms.iri(&format!("{SH}{name}"))
    }

    fn error(&self, shape: Id, message: &str) -> ValidationError {
        ValidationError::Invalid(format!(
            "Invalid shape {}: {message}",
            self.terms.get(shape)
        ))
    }

    /// Whether a shape has a type of SHACL, or a subclass of it
    fn has_type(&mut self, shape: Id, name: &str) -> bool {
        let class = self.sh(name);
        let rdf_type = self.terms.iri(&format!("{RDF}type"));
        let types = self.graph.objects(shape, rdf_type);
        types.contains(&class)
            || types
                .iter()
                .any(|kind| self.shape_classes.contains(&(class, *kind)))
    }

    fn values(&mut self, shape: Id, name: &str) -> Vec<Id> {
        let predicate = self.sh(name);
        self.graph.objects(shape, predicate).to_vec()
    }

    fn value(&mut self, shape: Id, name: &str) -> Result<Option<Id>, ValidationError> {
        match self.values(shape, name)[..] {
            [] => Ok(None),
            [value] => Ok(Some(value)),
            _ => Err(self.error(shape, &format!("it has more than one sh:{name}"))),
        }
    }

    fn literal(&mut self, shape: Id, name: &str) -> Result<Option<Literal>, ValidationError> {
        let Some(value) = self.value(shape, name)? else {
            return Ok(None);
        };
        match self.terms.get(value) {
            Object::Literal(literal) => Ok(Some(literal.clone())),
            _ => Err(self.error(shape, &format!("sh:{name} must be a literal"))),
        }
    }

    /// Check that values of a parameter are IRIs.
    fn require_iris(&self, shape: Id, name: &str, values: &[Id]) -> Result<(), ValidationError> {
        let is_iri = |id: &Id| self.terms.get(*id).is_iri();
        if values.iter().all(is_iri) {
            Ok(())
        } else {
            Err(self.error(shape, &format!("sh:{name} must have IRIs")))
        }
    }

    /// The text of a literal that must have the datatype `xsd:string`
    fn text(&self, shape: Id, name: &str, value: Id) -> Result<String, ValidationError> {
        match self.terms.get(value) {
            Object::Literal(literal) if literal.datatype() == xsd::string() => {
                Ok(literal.value().to_owned())
            }
            _ => Err(self.error(shape, &format!("sh:{name} must have the type xsd:string"))),
        }
    }

    fn number(&mut self, shape: Id, name: &str) -> Result<Option<usize>, ValidationError> {
        let Some(literal) = self.literal(shape, name)? else {
            return Ok(None);
        };
        let is_integer = literal.datatype().as_str() == "http://www.w3.org/2001/XMLSchema#integer";
        let text = literal.value();
        let digits = text.trim_start_matches(['+', '-']).trim_start_matches('0');
        let is_negative = text.starts_with('-') && !digits.is_empty();
        if !is_integer || !is_well_formed(&literal) || is_negative {
            return Err(self.error(shape, &format!("sh:{name} must be an integer from 0")));
        }
        // Nothing can have more values or characters than the largest `usize`.
        Ok(Some(match digits {
            "" => 0,
            _ => digits.parse().unwrap_or(usize::MAX),
        }))
    }

    fn is_true(&mut self, shape: Id, name: &str) -> Result<bool, ValidationError> {
        let Some(literal) = self.literal(shape, name)? else {
            return Ok(false);
        };
        let is_boolean = literal.datatype().as_str() == "http://www.w3.org/2001/XMLSchema#boolean";
        if !is_boolean || !is_well_formed(&literal) {
            return Err(self.error(shape, &format!("sh:{name} must be true or false")));
        }
        // SHACL compares terms here, so `1` is not `true`: see the W3C test uniqueLang-002.
        Ok(literal.value() == "true")
    }

    /// The items of a list, or `None` if it is no proper list
    fn list(&mut self, mut node: Id) -> Result<Option<Vec<Id>>, ValidationError> {
        let first = self.terms.iri(&format!("{RDF}first"));
        let rest = self.terms.iri(&format!("{RDF}rest"));
        let nil = self.terms.iri(&format!("{RDF}nil"));
        let mut items = Vec::new();
        let mut seen = HashSet::new();
        while node != nil {
            let ([item], [next]) = (
                self.graph.objects(node, first),
                self.graph.objects(node, rest),
            ) else {
                return Ok(None);
            };
            if !seen.insert(node) {
                return Ok(None);
            }
            items.push(*item);
            node = *next;
        }
        self.spend(items.len())?;
        Ok(Some(items))
    }

    fn list_of(&mut self, shape: Id, name: &str, node: Id) -> Result<Vec<Id>, ValidationError> {
        self.list(node)?
            .ok_or_else(|| self.error(shape, &format!("sh:{name} must be a list")))
    }

    /// The path of a node, or `None` if it is no valid path
    fn path(&mut self, node: Id, depth: usize) -> Result<Option<Path>, ValidationError> {
        self.spend(1)?;
        if matches!(self.terms.get(node), Object::Iri(_)) {
            return Ok(Some(Path::Predicate(node)));
        }
        if depth == MAX_PATH_DEPTH {
            return Ok(None);
        }
        let first = self.terms.iri(&format!("{RDF}first"));
        let steps = |reader: &mut Self, list: Id| -> Result<Option<Vec<Path>>, ValidationError> {
            let Some(steps) = reader.list(list)?.filter(|steps| steps.len() > 1) else {
                return Ok(None);
            };
            let mut paths = Vec::new();
            for step in steps {
                let Some(path) = reader.path(step, depth + 1)? else {
                    return Ok(None);
                };
                paths.push(path);
            }
            Ok(Some(paths))
        };
        if !self.graph.objects(node, first).is_empty() {
            return Ok(steps(self, node)?.map(Path::Sequence));
        }
        // Only a list can have other parts of paths: see the W3C test path-strange-001.
        let mut operators = 0;
        for name in [
            "alternativePath",
            "inversePath",
            "zeroOrMorePath",
            "oneOrMorePath",
            "zeroOrOnePath",
        ] {
            operators += self.values(node, name).len();
        }
        if operators != 1 {
            return Ok(None);
        }
        if let [list] = self.values(node, "alternativePath")[..] {
            return Ok(steps(self, list)?.map(Path::Alternative));
        }
        for (name, path) in [
            ("inversePath", Path::Inverse as fn(Box<Path>) -> Path),
            ("zeroOrMorePath", Path::ZeroOrMore),
            ("oneOrMorePath", Path::OneOrMore),
            ("zeroOrOnePath", Path::ZeroOrOne),
        ] {
            if let [inner] = self.values(node, name)[..] {
                let inner = self.path(inner, depth + 1)?;
                return Ok(inner.map(|inner| path(Box::new(inner))));
            }
        }
        Ok(None)
    }

    fn pattern(&mut self, shape: Id, pattern: &str) -> Result<(Regex, usize), ValidationError> {
        let key = (self.value(shape, "pattern")?, self.value(shape, "flags")?);
        let key = (key.0.unwrap_or_default(), key.1);
        if let Some(pattern) = self.patterns.get(&key) {
            return Ok(pattern.clone());
        }
        if pattern.len() > MAX_PATTERN {
            return Err(self.error(shape, "sh:pattern is too long"));
        }
        let flags = match key.1 {
            Some(flags) => self.text(shape, "flags", flags)?,
            None => String::new(),
        };
        if !flags.chars().all(|flag| "imsxq".contains(flag)) {
            return Err(self.error(shape, "sh:flags can only have the letters i, m, s, x and q"));
        }
        let mut pattern = pattern.to_owned();
        if flags.contains('q') {
            pattern = regex::escape(&pattern);
        }
        let mut builder = RegexBuilder::new(&pattern);
        builder
            .case_insensitive(flags.contains('i'))
            .multi_line(flags.contains('m'))
            .dot_matches_new_line(flags.contains('s'))
            .ignore_whitespace(flags.contains('x'))
            .dfa_size_limit(1 << 18);
        let mut compiled = Err(regex::Error::CompiledTooBig(0));
        let mut max_length = 0;
        for size in PATTERN_SIZES {
            compiled = builder.size_limit(size).build();
            if !matches!(compiled, Err(regex::Error::CompiledTooBig(_))) {
                self.pattern_sizes += size;
                max_length = MAX_MATCH / size;
                break;
            }
        }
        let compiled = compiled
            .map_err(|error| self.error(shape, &format!("sh:pattern is not supported: {error}")))?;
        if self.pattern_sizes > MAX_PATTERN_SIZES {
            return Err(self.error(shape, "the patterns of all shapes are too large"));
        }
        self.patterns.insert(key, (compiled.clone(), max_length));
        Ok((compiled, max_length))
    }

    fn shape(&mut self, id: Id) -> Result<Shape, ValidationError> {
        check_time(self.deadline)?;
        if matches!(self.terms.get(id), Object::Literal(_)) {
            return Err(self.error(id, "a literal cannot be a shape"));
        }
        let path = match self.value(id, "path")? {
            Some(node) => Some(
                self.path(node, 0)?
                    .ok_or_else(|| self.error(id, "sh:path is not a valid path"))?,
            ),
            None => None,
        };
        let is_deactivated = self.is_true(id, "deactivated")?;
        if !is_deactivated {
            // The comparison of terms would hide a value such as `1`.
            let value = self.literal(id, "deactivated")?;
            if value.is_some_and(|literal| literal.value() != "false") {
                return Err(self.error(id, "sh:deactivated must be true or false"));
            }
        }
        let violation = self.sh("Violation");
        let mut shape = Shape {
            is_deactivated,
            severity: self.value(id, "severity")?.unwrap_or(violation),
            messages: self.values(id, "message"),
            constraints: Vec::new(),
            path,
        };
        // An unused shape can be invalid.
        if !shape.is_deactivated {
            let has_path = shape.path.is_some();
            if self.has_type(id, "PropertyShape") && !has_path {
                return Err(self.error(id, "a property shape needs sh:path"));
            }
            if self.has_type(id, "NodeShape") && has_path {
                return Err(self.error(id, "a node shape cannot have sh:path"));
            }
            self.require_iris(id, "severity", &[shape.severity])?;
            for &message in &shape.messages {
                let is_text = self.terms.get(message).as_literal().is_some_and(|literal| {
                    literal.datatype() == xsd::string()
                        || literal.datatype().as_str() == RDF_LANG_STRING
                });
                if !is_text {
                    return Err(self.error(id, "sh:message must be a text"));
                }
            }
            for name in ["targetClass", "targetSubjectsOf", "targetObjectsOf"] {
                let targets = self.values(id, name);
                self.require_iris(id, name, &targets)?;
            }
            shape.constraints = self.constraints(id, shape.path.is_some())?;
        }
        Ok(shape)
    }

    fn constraints(&mut self, id: Id, has_path: bool) -> Result<Vec<Constraint>, ValidationError> {
        let mut found = Vec::new();
        for (name, constraint) in [
            ("class", Constraint::Class as fn(Id) -> Constraint),
            ("equals", Constraint::Equals),
            ("disjoint", Constraint::Disjoint),
            ("lessThan", Constraint::LessThan),
            ("lessThanOrEquals", Constraint::LessThanOrEquals),
            ("not", Constraint::Not),
            ("node", Constraint::Node),
            ("property", Constraint::Property),
            ("hasValue", Constraint::HasValue),
        ] {
            found.extend(self.values(id, name).into_iter().map(constraint));
        }
        for name in [
            "class",
            "equals",
            "disjoint",
            "lessThan",
            "lessThanOrEquals",
            "datatype",
        ] {
            let values = self.values(id, name);
            self.require_iris(id, name, &values)?;
        }
        for shape in self.values(id, "property") {
            if self.values(shape, "path").is_empty() {
                return Err(self.error(shape, "a property shape needs sh:path"));
            }
        }
        for shape in self.values(id, "node") {
            if !self.values(shape, "path").is_empty() {
                return Err(self.error(id, "sh:node must have node shapes, without sh:path"));
            }
        }
        found.extend(self.value(id, "datatype")?.map(Constraint::Datatype));
        if let Some(kind) = self.value(id, "nodeKind")? {
            let kinds = [
                ("IRI", vec![NodeKind::Iri]),
                ("BlankNode", vec![NodeKind::BlankNode]),
                ("Literal", vec![NodeKind::Literal]),
                ("BlankNodeOrIRI", vec![NodeKind::BlankNode, NodeKind::Iri]),
                (
                    "BlankNodeOrLiteral",
                    vec![NodeKind::BlankNode, NodeKind::Literal],
                ),
                ("IRIOrLiteral", vec![NodeKind::Iri, NodeKind::Literal]),
            ];
            let kinds = kinds.into_iter().find(|(name, _)| self.sh(name) == kind);
            let kinds = kinds.ok_or_else(|| self.error(id, "sh:nodeKind has an unknown value"))?;
            found.push(Constraint::NodeKind(kinds.1));
        }
        for (name, constraint) in [
            ("minCount", Constraint::MinCount as fn(usize) -> Constraint),
            ("maxCount", Constraint::MaxCount),
            ("minLength", Constraint::MinLength),
            ("maxLength", Constraint::MaxLength),
        ] {
            found.extend(self.number(id, name)?.map(constraint));
        }
        for (name, constraint) in [
            (
                "minExclusive",
                Constraint::MinExclusive as fn(Id) -> Constraint,
            ),
            ("minInclusive", Constraint::MinInclusive),
            ("maxExclusive", Constraint::MaxExclusive),
            ("maxInclusive", Constraint::MaxInclusive),
        ] {
            // Keep the number of the literal, since many shapes can have the same one.
            if self.literal(id, name)?.is_some() {
                found.extend(self.value(id, name)?.map(constraint));
            }
        }
        if let Some(pattern) = self.value(id, "pattern")? {
            let pattern = self.text(id, "pattern", pattern)?;
            let (pattern, max_length) = self.pattern(id, &pattern)?;
            found.push(Constraint::Pattern {
                pattern,
                max_length,
            });
        }
        if let Some(list) = self.value(id, "languageIn")? {
            let mut languages = Vec::new();
            for language in self.list_of(id, "languageIn", list)? {
                let mut language = self.text(id, "languageIn", language)?;
                language.make_ascii_lowercase();
                self.spend(language.len())?;
                languages.push(language);
            }
            found.push(Constraint::LanguageIn(languages));
        }
        if self.is_true(id, "uniqueLang")? {
            found.push(Constraint::UniqueLang);
        }
        for (name, constraint) in [
            ("and", Constraint::And as fn(Vec<Id>) -> Constraint),
            ("or", Constraint::Or),
            ("xone", Constraint::Xone),
        ] {
            for list in self.values(id, name) {
                found.push(constraint(self.list_of(id, name, list)?));
            }
        }
        if let Some(list) = self.value(id, "in")? {
            let list = self.list_of(id, "in", list)?;
            found.push(Constraint::In(list.into_iter().collect()));
        }
        for shape in self.values(id, "qualifiedValueShape") {
            let siblings = if self.is_true(id, "qualifiedValueShapesDisjoint")? {
                self.siblings(id, shape)?
            } else {
                Vec::new()
            };
            found.push(Constraint::Qualified {
                shape,
                siblings,
                min: self.number(id, "qualifiedMinCount")?,
                max: self.number(id, "qualifiedMaxCount")?,
            });
        }
        if self.is_true(id, "closed")? {
            found.push(Constraint::Closed(self.allowed(id)?));
        }
        if !has_path {
            let invalid = found.iter().any(|constraint| {
                matches!(
                    constraint,
                    Constraint::MinCount(_)
                        | Constraint::MaxCount(_)
                        | Constraint::UniqueLang
                        | Constraint::LessThan(_)
                        | Constraint::LessThanOrEquals(_)
                        | Constraint::Qualified { .. }
                )
            });
            if invalid {
                return Err(self.error(id, "it has a constraint that needs sh:path"));
            }
        }
        Ok(found)
    }

    /// The other qualified shapes of the shapes that have the property shape `id`
    fn siblings(&mut self, id: Id, own: Id) -> Result<Vec<Id>, ValidationError> {
        let property = self.sh("property");
        let mut siblings = Vec::new();
        for &parent in self.graph.subjects(property, id) {
            for sibling in self.values(parent, "property") {
                let shapes = self.values(sibling, "qualifiedValueShape");
                self.spend(1 + shapes.len())?;
                siblings.extend(shapes);
            }
        }
        siblings.retain(|sibling| *sibling != own);
        Ok(siblings)
    }

    /// The predicates that `sh:closed` allows
    fn allowed(&mut self, id: Id) -> Result<HashSet<Id>, ValidationError> {
        let mut allowed = HashSet::new();
        for property in self.values(id, "property") {
            let paths = self.values(property, "path");
            self.spend(1 + paths.len())?;
            allowed.extend(
                paths
                    .into_iter()
                    .filter(|path| matches!(self.terms.get(*path), Object::Iri(_))),
            );
        }
        if let Some(list) = self.value(id, "ignoredProperties")? {
            let ignored = self.list_of(id, "ignoredProperties", list)?;
            self.require_iris(id, "ignoredProperties", &ignored)?;
            allowed.extend(ignored);
        }
        Ok(allowed)
    }
}
