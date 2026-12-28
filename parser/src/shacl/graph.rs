//! The statements to validate, with numbers for terms

use std::collections::{HashMap, HashSet, VecDeque};

use crate::rdf::{xsd, BlankNode, Iri, Literal, Object, Subject, Triple};

/// The number of a term
pub(super) type Id = usize;

#[derive(Default)]
pub(super) struct Terms {
    terms: Vec<Object>,
    ids: HashMap<Object, Id>,
}

impl Terms {
    pub fn id(&mut self, term: &Object) -> Id {
        if let Some(id) = self.ids.get(term) {
            return *id;
        }
        // The same literal can name `xsd:string` or not, and write its language differently.
        let key = match term {
            Object::Literal(literal) => match literal.language() {
                Some(language) => {
                    Literal::with_language(literal.value(), language.to_ascii_lowercase())
                        .map_or_else(|_| term.clone(), Object::Literal)
                }
                None if literal.datatype() == xsd::string() => {
                    Object::Literal(Literal::new(literal.value()))
                }
                None => term.clone(),
            },
            _ => term.clone(),
        };
        let next = self.terms.len();
        let id = *self.ids.entry(key).or_insert(next);
        if id == next {
            self.terms.push(term.clone());
        }
        id
    }

    /// The start of labels for blank nodes that no term has
    pub fn unused_label(&self) -> String {
        let labels: HashSet<&str> = self
            .terms
            .iter()
            .filter_map(|term| term.as_blank_node().map(BlankNode::label))
            .filter(|label| label.starts_with("report"))
            .collect();
        let mut prefix = String::from("report");
        while labels.iter().any(|label| label.starts_with(&prefix)) {
            prefix.push('x');
        }
        prefix
    }

    pub fn iri(&mut self, iri: &str) -> Id {
        self.id(&Object::Iri(Iri::new_unchecked(iri)))
    }

    pub fn get(&self, id: Id) -> &Object {
        &self.terms[id]
    }
}

/// The statements of a graph
#[derive(Default)]
pub(super) struct Graph {
    objects: HashMap<(Id, Id), Vec<Id>>,
    subjects: HashMap<(Id, Id), Vec<Id>>,
    of_subject: HashMap<Id, Vec<(Id, Id)>>,
    of_predicate: HashMap<Id, Vec<(Id, Id)>>,
}

impl Graph {
    pub fn new(triples: &[Triple], terms: &mut Terms) -> Self {
        let mut graph = Self::default();
        let mut seen = HashSet::new();
        for triple in triples {
            let subject = match &triple.subject {
                Subject::Iri(iri) => Object::Iri(iri.clone()),
                Subject::BlankNode(node) => Object::BlankNode(node.clone()),
            };
            let subject = terms.id(&subject);
            let predicate = terms.id(&Object::Iri(triple.predicate.clone()));
            let object = terms.id(&triple.object);
            if !seen.insert((subject, predicate, object)) {
                continue;
            }
            let objects = graph.objects.entry((subject, predicate)).or_default();
            objects.push(object);
            let subjects = graph.subjects.entry((object, predicate)).or_default();
            subjects.push(subject);
            let statements = graph.of_subject.entry(subject).or_default();
            statements.push((predicate, object));
            let statements = graph.of_predicate.entry(predicate).or_default();
            statements.push((subject, object));
        }
        graph
    }

    pub fn objects(&self, subject: Id, predicate: Id) -> &[Id] {
        self.objects
            .get(&(subject, predicate))
            .map_or(&[], |ids| ids)
    }

    pub fn subjects(&self, predicate: Id, object: Id) -> &[Id] {
        self.subjects
            .get(&(object, predicate))
            .map_or(&[], |ids| ids)
    }

    /// The predicates and objects of a subject
    pub fn of_subject(&self, subject: Id) -> &[(Id, Id)] {
        self.of_subject.get(&subject).map_or(&[], |ids| ids)
    }

    /// The subjects and objects of a predicate
    pub fn of_predicate(&self, predicate: Id) -> &[(Id, Id)] {
        self.of_predicate.get(&predicate).map_or(&[], |ids| ids)
    }

    /// The nodes that `next` leads to in any number of steps, with the start
    pub fn closure<'a>(start: Id, next: impl Fn(Id) -> &'a [Id]) -> Vec<Id> {
        let mut found = vec![start];
        let mut seen = HashSet::from([start]);
        let mut open = VecDeque::from([start]);
        while let Some(node) = open.pop_front() {
            for &node in next(node) {
                if seen.insert(node) {
                    found.push(node);
                    open.push_back(node);
                }
            }
        }
        found
    }
}
