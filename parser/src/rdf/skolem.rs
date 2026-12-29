//! IRIs in place of blank nodes
//!
//! [RDF 1.1](https://www.w3.org/TR/rdf11-concepts/#section-skolemization) allows a system to replace
//! blank nodes by new IRIs. Here the IRI is a hash of the statements that the blank node is
//! connected to through blank nodes, so the same data gets the same IRIs in each import.

use std::collections::{BTreeSet, HashMap, HashSet};

use sha2::{Digest, Sha256};

use super::{BlankNode, GraphName, Iri, Object, Quad, Subject, Triple};

/// Maximum number of bytes to hash for a document, besides those for each statement. Only nodes
/// that differ in distant statements, such as those of a long list of equal values, need many
/// passes.
const MAX_WORK: usize = 64 * 1024 * 1024;

/// Bytes to hash for each statement, which is enough for about ten passes
const WORK_PER_STATEMENT: usize = 4096;

/// Maximum length of the base, which is in the IRI of each use of a blank node
const MAX_BASE: usize = 256;

const TOO_SIMILAR: &str = "The blank nodes are too similar to give them stable IRIs";

type Hash = [u8; 32];

/// Replaces blank nodes by IRIs that start with a base, and back
#[derive(Debug, Clone)]
pub struct Skolemizer {
    base: String,
}

impl Skolemizer {
    /// Use a base IRI that ends with `/` or `#`, such as
    /// `https://example.org/.well-known/genid/`.
    pub fn new(base: &str) -> Result<Self, String> {
        oxiri::Iri::parse(base).map_err(|error| format!("Invalid base IRI: {error}"))?;
        if !base.ends_with(['/', '#']) {
            return Err("The base IRI for blank nodes must end with '/' or '#'".into());
        }
        if base.len() > MAX_BASE {
            return Err(format!(
                "The base IRI for blank nodes can have at most {MAX_BASE} bytes"
            ));
        }
        Ok(Self {
            base: base.to_owned(),
        })
    }

    /// Replace all blank nodes of a document. Nodes with the same statements get the same IRI, and
    /// each statement is kept once.
    ///
    /// An error means that some nodes have no difference to tell them apart, but that one IRI for
    /// them would change the meaning.
    pub fn skolemize(&self, quads: &mut Vec<Quad>) -> Result<(), String> {
        let mut terms = quads
            .iter()
            .filter_map(|quad| quad.triple.object.as_triple());
        if terms.any(|term| !term.blank_nodes().is_empty()) {
            return Err("Blank nodes in triple terms cannot get stable IRIs".into());
        }
        let iris = Document::new(quads).name_nodes()?;
        let iri = |node: &BlankNode| Iri::new_unchecked(format!("{}{}", self.base, iris[node]));
        for quad in quads.iter_mut() {
            if let Subject::BlankNode(node) = &quad.triple.subject {
                quad.triple.subject = Subject::Iri(iri(node));
            }
            if let Object::BlankNode(node) = &quad.triple.object {
                quad.triple.object = Object::Iri(iri(node));
            }
            if let Some(GraphName::BlankNode(node)) = &quad.graph {
                quad.graph = Some(GraphName::Iri(iri(node)));
            }
        }
        let mut seen = HashSet::new();
        quads.retain(|quad| seen.insert(quad.clone()));
        Ok(())
    }

    /// Replace the IRIs that [`Self::skolemize`] gives by blank nodes.
    pub fn deskolemize(&self, triples: &mut [Triple]) {
        let mut labels = HashSet::new();
        for triple in triples.iter() {
            labels.extend(triple.blank_nodes().into_iter().map(BlankNode::label));
        }
        let mut prefix = "g".to_owned();
        while labels
            .iter()
            .any(|label| label.len() == prefix.len() + 64 && label.starts_with(&prefix))
        {
            prefix.push('g');
        }
        let node = |iri: &Iri| {
            let hash = iri.as_str().strip_prefix(&self.base)?;
            let is_hash = hash.len() == 64
                && hash
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
            is_hash.then(|| BlankNode::new(format!("{prefix}{hash}")))
        };
        for mut triple in triples {
            loop {
                if let Subject::Iri(iri) = &triple.subject {
                    if let Some(node) = node(iri) {
                        triple.subject = Subject::BlankNode(node);
                    }
                }
                if let Object::Iri(iri) = &triple.object {
                    if let Some(node) = node(iri) {
                        triple.object = Object::BlankNode(node);
                    }
                }
                let Object::Triple(inner) = &mut triple.object else {
                    break;
                };
                triple = inner;
            }
        }
    }
}

/// A subject, predicate, object or graph name
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Part {
    /// The hash of an IRI, a literal or the default graph
    Fixed(Hash),
    /// The number of a blank node
    Node(usize),
}

type Statement = [Part; 4];

/// The statements with blank nodes
struct Document {
    labels: Vec<BlankNode>,
    statements: Vec<Statement>,
    /// The statements of each blank node
    of_node: Vec<Vec<usize>>,
}

impl Document {
    fn new(quads: &[Quad]) -> Self {
        let mut numbers = HashMap::new();
        let mut labels = Vec::new();
        let mut number = |node: &BlankNode| {
            Part::Node(*numbers.entry(node.clone()).or_insert_with(|| {
                labels.push(node.clone());
                labels.len() - 1
            }))
        };
        let fixed = |term: &dyn ToString| Part::Fixed(hash(term.to_string().as_bytes()));
        let mut seen = HashSet::new();
        let mut statements = Vec::new();
        for quad in quads {
            let Triple {
                subject,
                predicate,
                object,
            } = &quad.triple;
            let has_node = matches!(subject, Subject::BlankNode(_))
                || matches!(object, Object::BlankNode(_))
                || matches!(quad.graph, Some(GraphName::BlankNode(_)));
            if !has_node {
                continue;
            }
            let statement = [
                match subject {
                    Subject::BlankNode(node) => number(node),
                    Subject::Iri(iri) => fixed(iri),
                },
                fixed(predicate),
                match object {
                    Object::BlankNode(node) => number(node),
                    other => fixed(other),
                },
                match &quad.graph {
                    Some(GraphName::BlankNode(node)) => number(node),
                    Some(GraphName::Iri(iri)) => fixed(iri),
                    None => fixed(&""),
                },
            ];
            if seen.insert(statement) {
                statements.push(statement);
            }
        }
        let mut of_node = vec![Vec::new(); labels.len()];
        for (i, statement) in statements.iter().enumerate() {
            for node in nodes(statement) {
                if of_node[node].last() != Some(&i) {
                    of_node[node].push(i);
                }
            }
        }
        Self {
            labels,
            statements,
            of_node,
        }
    }

    /// The hexadecimal name of each blank node
    fn name_nodes(mut self) -> Result<HashMap<BlankNode, String>, String> {
        let mut names = HashMap::new();
        let mut hashes = vec![Hash::default(); self.labels.len()];
        let mut free_work = MAX_WORK + WORK_PER_STATEMENT * self.statements.len();
        let mut is_done = vec![false; self.labels.len()];
        // The node that each node becomes
        let mut becomes: Vec<usize> = (0..self.labels.len()).collect();
        for start in 0..self.labels.len() {
            if is_done[start] {
                continue;
            }
            let all = self.connected_to(start, &mut is_done);
            let mut group = all.clone();
            // The names must be those of the statements that are left, which can be exported and
            // imported again. So start again with these, until all nodes are different.
            loop {
                self.distinguish(&group, &mut hashes, &mut free_work)?;
                let Some(chosen) = self.merge_equal_nodes(&group, &hashes, &mut free_work)? else {
                    break;
                };
                for &node in &group {
                    becomes[node] = chosen[&hashes[node]];
                    hashes[node] = Hash::default();
                }
                group = chosen.into_values().collect();
                for &node in &group {
                    let statements = &self.statements;
                    self.of_node[node]
                        .retain(|i| nodes(&statements[*i]).all(|other| becomes[other] == other));
                }
            }
            // The names depend on the whole group. Two groups can have a node with the same hash.
            let statements: BTreeSet<Vec<u8>> = group
                .iter()
                .flat_map(|node| &self.of_node[*node])
                .map(|i| write(&self.statements[*i], &hashes, None))
                .collect();
            let of_group = hash(&statements.into_iter().flatten().collect::<Vec<_>>());
            for node in all {
                let mut left = node;
                while becomes[left] != left {
                    left = becomes[left];
                }
                let name = hash(&[of_group, hashes[left]].concat());
                let name = name.iter().map(|byte| format!("{byte:02x}")).collect();
                names.insert(self.labels[node].clone(), name);
            }
        }
        Ok(names)
    }

    /// The blank nodes that share statements with each other, directly or not
    fn connected_to(&self, start: usize, is_done: &mut [bool]) -> Vec<usize> {
        is_done[start] = true;
        let mut group = vec![start];
        let mut next = 0;
        while let Some(&node) = group.get(next) {
            next += 1;
            for statement in &self.of_node[node] {
                for other in nodes(&self.statements[*statement]) {
                    if !std::mem::replace(&mut is_done[other], true) {
                        group.push(other);
                    }
                }
            }
        }
        group
    }

    /// Hash the statements of each node, with the hashes of the nodes next to it, until this finds
    /// no more differences.
    fn distinguish(
        &self,
        group: &[usize],
        hashes: &mut [Hash],
        free_work: &mut usize,
    ) -> Result<(), String> {
        let mut count = 1;
        loop {
            let mut new = Vec::with_capacity(group.len());
            for &node in group {
                let statements: BTreeSet<Vec<u8>> = self.of_node[node]
                    .iter()
                    .map(|i| write(&self.statements[*i], hashes, Some(node)))
                    .collect();
                let mut text = hashes[node].to_vec();
                text.extend(statements.into_iter().flatten());
                *free_work = free_work.checked_sub(text.len()).ok_or(TOO_SIMILAR)?;
                new.push(hash(&text));
            }
            for (&node, new) in group.iter().zip(&new) {
                hashes[node] = *new;
            }
            let new_count = new.into_iter().collect::<HashSet<_>>().len();
            // The end must not depend on the number of nodes, because nodes can become one.
            if new_count == count {
                return Ok(());
            }
            count = new_count;
        }
    }

    /// Find the node that all nodes with the same hash can become, if there are several with the
    /// same: the document must have one node for each hash with all statements that these nodes
    /// have after the change.
    ///
    /// This tries the nodes in turn, and goes back to an earlier choice if none fits.
    fn merge_equal_nodes(
        &self,
        group: &[usize],
        hashes: &[Hash],
        free_work: &mut usize,
    ) -> Result<Option<HashMap<Hash, usize>>, String> {
        let mut members: HashMap<Hash, Vec<usize>> = HashMap::new();
        for &node in group {
            members.entry(hashes[node]).or_default().push(node);
        }
        if members.len() == group.len() {
            return Ok(None);
        }
        // The nodes next to a node, by their hash
        let mut next_to: HashMap<(usize, Hash), Vec<usize>> = HashMap::new();
        let mut pairs = HashSet::new();
        let mut existing = HashSet::new();
        for &node in group {
            for statement in self.of_node[node].iter().map(|i| &self.statements[*i]) {
                existing.insert(*statement);
                for other in nodes(statement).filter(|other| *other != node) {
                    if pairs.insert((node, other)) {
                        let others = next_to.entry((node, hashes[other])).or_default();
                        others.push(other);
                    }
                }
            }
        }

        // The hashes in an order in which each has an earlier one next to it, which is `from`
        let start = members
            .iter()
            .min_by_key(|(hash, nodes)| (nodes.len(), **hash));
        let Some((&start, _)) = start else {
            return Ok(None);
        };
        let mut positions = HashMap::from([(start, 0)]);
        let mut order = vec![(start, 0)];
        let mut position = 0;
        while let Some(&(hash, _)) = order.get(position) {
            // All nodes with this hash are next to the same hashes.
            for statement in &self.of_node[members[&hash][0]] {
                for other in nodes(&self.statements[*statement]) {
                    positions.entry(hashes[other]).or_insert_with(|| {
                        order.push((hashes[other], position));
                        order.len() - 1
                    });
                }
            }
            position += 1;
        }
        // The statements to find, with positions for nodes, once the last of these is chosen
        let mut needed = vec![HashSet::new(); order.len()];
        for statement in &existing {
            let statement = statement.map(|part| match part {
                Part::Node(node) => Part::Node(positions[&hashes[node]]),
                fixed => fixed,
            });
            if let Some(last) = nodes(&statement).max() {
                needed[last].insert(statement);
            }
        }

        let mut chosen: Vec<usize> = Vec::new();
        let mut tried = vec![0];
        while let Some(next) = tried.last_mut() {
            let (hash, from) = order[chosen.len()];
            let candidates = match chosen.get(from) {
                Some(&from) => next_to.get(&(from, hash)),
                None => members.get(&hash),
            };
            let Some(&candidate) = candidates.and_then(|nodes| nodes.get(*next)) else {
                tried.pop();
                chosen.pop();
                continue;
            };
            *next += 1;
            let needed = &needed[chosen.len()];
            *free_work = free_work
                .checked_sub(size_of::<Statement>() * (needed.len() + 1))
                .ok_or(TOO_SIMILAR)?;
            chosen.push(candidate);
            let is_complete = needed.iter().all(|statement| {
                existing.contains(&statement.map(|part| match part {
                    Part::Node(position) => Part::Node(chosen[position]),
                    fixed => fixed,
                }))
            });
            if !is_complete {
                chosen.pop();
            } else if chosen.len() == order.len() {
                let hashes = order.into_iter().map(|(hash, _)| hash);
                return Ok(Some(hashes.zip(chosen).collect()));
            } else {
                tried.push(0);
            }
        }
        Err(
            "Some blank nodes are different but have no difference that could give them stable \
             IRIs, such as two nodes that only refer to each other"
                .into(),
        )
    }
}

fn nodes(statement: &Statement) -> impl Iterator<Item = usize> + '_ {
    statement.iter().filter_map(|part| match part {
        Part::Node(node) => Some(*node),
        Part::Fixed(_) => None,
    })
}

/// A statement with hashes in place of the blank nodes, and with a mark for the node itself
fn write(statement: &Statement, hashes: &[Hash], itself: Option<usize>) -> Vec<u8> {
    let mut text = Vec::with_capacity(4 * 33);
    for part in statement {
        let (kind, hash) = match part {
            Part::Fixed(hash) => (0, *hash),
            Part::Node(node) if Some(*node) == itself => (1, Hash::default()),
            Part::Node(node) => (2, hashes[*node]),
        };
        text.push(kind);
        text.extend(hash);
    }
    text
}

fn hash(text: &[u8]) -> Hash {
    Sha256::digest(text).into()
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::formats::TriGReader;

    const BASE: &str = "http://e.org/.well-known/genid/";

    fn read(trig: &str) -> Vec<Quad> {
        TriGReader::new().parse_all_str(trig).unwrap()
    }

    fn skolemize(trig: &str) -> Result<BTreeSet<String>, String> {
        let mut quads = read(trig);
        Skolemizer::new(BASE)?.skolemize(&mut quads)?;
        assert!(!quads.iter().any(|quad| quad.to_string().contains("_:")));
        Ok(quads.iter().map(ToString::to_string).collect())
    }

    #[test]
    fn test_labels_order_and_other_data_do_not_matter() {
        for (a, b) in [
            ("_:b0 <urn:name> 'Alice' .", "_:x <urn:name> 'Alice' ."),
            (
                "_:a <urn:p> _:b . _:b <urn:p> _:c . _:c <urn:q> 1 .",
                "_:c <urn:p> _:a . _:b <urn:q> 1 . _:a <urn:p> _:b .",
            ),
            ("<urn:s> <urn:p> (1 1 2) .", "<urn:s> <urn:p> ( 1 1 2 ) ."),
            ("_:g { _:g <urn:p> _:a }", "_:a { _:a <urn:p> _:g }"),
        ] {
            let names = skolemize(a).unwrap();
            assert_eq!(names, skolemize(b).unwrap(), "{a}");
            let more = format!("[] <urn:other> 1 . {b}");
            assert!(skolemize(&more).unwrap().is_superset(&names), "{a}");
        }
        // The names must not change between versions, because they are stored.
        let name = "120d97d41dadbaff";
        assert!(skolemize("_:b0 <urn:name> 'Alice' .")
            .unwrap()
            .iter()
            .all(|quad| quad.starts_with(&format!("<{BASE}{name}"))));
    }

    #[test]
    fn test_different_statements_give_different_nodes() {
        for (trig, count) in [
            ("[] <urn:p> 1 . [] <urn:p> 2 .", 2),
            ("[] <urn:p> 1 . [] <urn:q> 1 .", 2),
            ("[] <urn:p> 'a' . [] <urn:p> 'a'@en . [] <urn:p> <a:a> .", 3),
            ("<urn:g> { [] <urn:p> 1 } [] <urn:p> 1 .", 2),
            ("_:a <urn:p> _:a . _:b <urn:p> _:c .", 3),
            // The nodes for 1 have the same statements, but only one is next to a 2.
            ("[] <urn:p> 1 . [ <urn:p> 1 ] <urn:q> [ <urn:p> 2 ] .", 3),
            ("<urn:s> <urn:p> (0 0 0 0 0 0) .", 6),
        ] {
            let mut quads = read(trig);
            let skolemizer = Skolemizer::new(BASE).unwrap();
            skolemizer.skolemize(&mut quads).unwrap();
            let names: HashSet<_> = quads
                .iter()
                .flat_map(|quad| {
                    [
                        quad.triple.subject.to_string(),
                        quad.triple.object.to_string(),
                    ]
                })
                .filter(|term| term.contains(BASE))
                .collect();
            assert_eq!(names.len(), count, "{trig}");
        }
    }

    #[test]
    fn test_nodes_with_the_same_statements_become_one() {
        for (twice, once) in [
            ("[] <urn:p> 1 . [] <urn:p> 1 .", "[] <urn:p> 1 ."),
            (
                "<urn:s> <urn:p> [ <urn:q> [ <urn:r> 1 ] ], [ <urn:q> [ <urn:r> 1 ] ] .",
                "<urn:s> <urn:p> [ <urn:q> [ <urn:r> 1 ] ] .",
            ),
            (
                "[] <urn:p> [ <urn:q> [ <urn:r> 1 ] ], [ <urn:q> [ <urn:r> 1 ] ] .",
                "[] <urn:p> [ <urn:q> [ <urn:r> 1 ] ] .",
            ),
        ] {
            assert_eq!(skolemize(twice).unwrap(), skolemize(once).unwrap());
        }
    }

    #[test]
    fn test_an_export_gets_the_same_names_again() {
        let skolemizer = Skolemizer::new(BASE).unwrap();
        for (trig, merged) in [
            ("_:a <urn:p> _:a, _:b . _:b <urn:p> _:a, _:b .", "_:a <urn:p> _:a ."),
            // The first nodes to become one make others equal.
            (
                "_:s <urn:q> _:c, _:a, _:b . _:c <urn:p> _:c . _:a <urn:p> _:a, _:b . _:b <urn:p> _:a, _:b .",
                "_:s <urn:q> _:c . _:c <urn:p> _:c .",
            ),
            ("[] <urn:p> [ <urn:q> 1 ], [ <urn:q> 1 ] .", "[] <urn:p> [ <urn:q> 1 ] ."),
        ] {
            let names = skolemize(trig).unwrap();
            assert_eq!(names, skolemize(merged).unwrap(), "{trig}");
            let mut quads = read(trig);
            skolemizer.skolemize(&mut quads).unwrap();
            let mut triples: Vec<_> = quads.into_iter().map(|quad| quad.triple).collect();
            skolemizer.deskolemize(&mut triples);
            let export: String = triples.iter().map(|triple| format!("{triple}\n")).collect();
            assert!(!export.contains(BASE), "{export}");
            assert_eq!(names, skolemize(&export).unwrap(), "{trig}");
        }
    }

    #[test]
    fn test_new_labels_are_not_in_use() {
        let mut quads = read("_:x <urn:p> 1 .");
        let skolemizer = Skolemizer::new(BASE).unwrap();
        skolemizer.skolemize(&mut quads).unwrap();
        let iri = quads[0].triple.subject.to_string();
        let hash = iri.trim_matches(['<', '>']).strip_prefix(BASE).unwrap();
        let text = format!("_:g{hash} <urn:p> {iri} . _:gg{hash} <urn:p> {iri} .");
        let mut triples: Vec<_> = read(&text).into_iter().map(|quad| quad.triple).collect();
        skolemizer.deskolemize(&mut triples);
        let new = triples[0].object.to_string();
        assert_eq!(new, triples[1].object.to_string());
        assert!(new.starts_with("_:"));
        assert!(triples
            .iter()
            .all(|triple| triple.subject.to_string() != new));
    }

    #[test]
    fn test_nodes_that_cannot_be_named_are_errors() {
        for trig in [
            "_:a <urn:p> _:b . _:b <urn:p> _:a .",
            "_:a <urn:p> _:b . _:b <urn:p> _:c . _:c <urn:p> _:a .",
        ] {
            let error = skolemize(trig).unwrap_err();
            assert!(error.contains("refer to each other"), "{error}");
        }
        let list = format!("<urn:s> <urn:p> ({}) .", "0 ".repeat(1200));
        assert!(skolemize(&list).unwrap_err().contains("too similar"));
    }

    #[test]
    fn test_the_order_of_statements_does_not_decide() {
        // `_:b` and `_:d` have the same statements, and only `_:c` belongs to `_:b`.
        let mut statements = [
            "_:a <urn:q> _:b .",
            "_:a <urn:q> _:d .",
            "_:b <urn:p> _:c .",
            "_:d <urn:p> _:e .",
            "_:c <urn:r> _:a .",
            "_:e <urn:r> _:a .",
        ];
        let names = skolemize(&statements.concat()).unwrap();
        assert_eq!(names.len(), 3);
        for _ in 0..statements.len() {
            statements.rotate_left(1);
            for i in 1..statements.len() {
                statements.swap(0, i);
                assert_eq!(skolemize(&statements.concat()).unwrap(), names);
            }
        }
    }

    #[test]
    fn test_statements_that_become_equal_are_left_out() {
        let mut quads = read(&"[] <urn:p> 1 . <urn:s> <urn:p> [] . ".repeat(1000));
        let skolemizer = Skolemizer::new(BASE).unwrap();
        skolemizer.skolemize(&mut quads).unwrap();
        assert_eq!(quads.len(), 2);
    }

    #[test]
    fn test_the_search_for_equal_nodes_is_limited() {
        // Each of the pairs can be chosen in two ways, and the cycle at the end fits none.
        let pairs: String = (0..200)
            .map(|i| {
                format!("_:s <urn:p{i}> _:a{i}, _:b{i} . _:a{i} <urn:q> 1 . _:b{i} <urn:q> 1 .\n")
            })
            .collect();
        assert!(skolemize(&pairs).is_ok());
        let cycle = "_:s <urn:z> _:x . _:s <urn:z> _:y . _:x <urn:p> _:y . _:y <urn:p> _:x .";
        assert!(skolemize(&format!("{pairs}{cycle}")).is_err());
    }

    #[test]
    fn test_blank_nodes_come_back() {
        let text = "_:a <urn:p> _:b . _:b <urn:q> 1 . <urn:s> <urn:p> <http://e.org/.well-known/genid/x> .";
        let mut quads = read(text);
        let skolemizer = Skolemizer::new(BASE).unwrap();
        skolemizer.skolemize(&mut quads).unwrap();
        let mut triples: Vec<_> = quads.into_iter().map(|quad| quad.triple).collect();
        let other = Skolemizer::new("http://other.org/").unwrap();
        let before = triples.clone();
        other.deskolemize(&mut triples);
        assert_eq!(triples, before);
        skolemizer.deskolemize(&mut triples);
        assert!(matches!(triples[0].subject, Subject::BlankNode(_)));
        assert_eq!(
            triples[0].object.to_string(),
            triples[1].subject.to_string()
        );
        assert!(matches!(triples[2].object, Object::Iri(_)));
    }

    #[test]
    fn test_the_base_must_be_an_iri_that_ends_a_path() {
        let long = format!("http://e.org/{}/", "a".repeat(MAX_BASE));
        for base in [
            "",
            "genid/",
            "1:/",
            "http://e.org/genid",
            "http://e.org/<>/",
            &long,
        ] {
            assert!(Skolemizer::new(base).is_err(), "{base}");
        }
    }
}
