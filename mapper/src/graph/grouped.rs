//! Writes of many statements with few queries.
//!
//! [`CypherGenerator::generate_batch`] has a query for each subject, and `FalkorDB` parses and plans
//! each one. The queries here each write one kind of data for all subjects, with a list of rows as
//! their parameter. They leave the same graph. [`GroupedQuery::queries`] joins them to one query, if
//! there are not too many.

use std::collections::{HashMap, HashSet};

use falkorsemantic_parser::rdf::{GraphName, Literal, Object, Quad, Subject, Triple};

use super::cypher::{CypherGenerator, SubjectData, KEEP_STATEMENT, NAMED_STATEMENT_TYPE};
use super::schema::{
    escape_cypher_literal, escape_cypher_string, is_reserved_property, literal_key,
    sanitize_identifier, uri_key, NODE_KEY,
};
use crate::MapperError;

/// Two ways to write the same data
#[derive(Debug)]
pub struct Writes {
    /// One statement for each subject and for each statement of a named graph, or several for a large
    /// subject. They can run in any number of transactions.
    pub statements: Vec<String>,
    /// Steps that leave the same graph. Run their [`GroupedQuery::queries`] in this order. If one
    /// fails, some of the data can be stored. Then run the `statements`, which only add what is missing.
    ///
    /// This is `None` for a generator that uses `CREATE`.
    pub grouped: Option<Vec<GroupedQuery>>,
}

/// One step of a write, for a list of rows
#[derive(Debug, PartialEq, Eq)]
pub struct GroupedQuery {
    /// The rows in Cypher
    list: String,
    /// The clauses that write a `row`
    write: String,
    /// The number of rows that it must write at least
    rows: usize,
}

/// Most steps to join. With more, `FalkorDB` needs too long to plan the query.
const MAX_JOINED_STEPS: usize = 100;

impl GroupedQuery {
    /// Whether [`Self::queries`] can join the steps to one query, which is one transaction.
    #[must_use]
    pub const fn can_join(steps: &[Self]) -> bool {
        steps.len() <= MAX_JOINED_STEPS
    }

    /// The queries for these steps, or one query if they are `joined`. Each returns a number of rows, which must be at least the
    /// number here. Otherwise, a step did not find some of its nodes.
    #[must_use]
    pub fn queries(steps: &[Self], joined: bool) -> Vec<(String, usize)> {
        let size = if joined { steps.len().max(1) } else { 1 };
        steps.chunks(size).map(Self::join).collect()
    }

    /// One query for all steps. After one that wrote too few rows, the others write nothing.
    fn join(steps: &[Self]) -> (String, usize) {
        use std::fmt::Write;

        let mut query = "CYPHER".to_owned();
        for (index, step) in steps.iter().enumerate() {
            write!(query, " rows_{index}=[{}]", step.list).unwrap();
        }
        let mut last = 0;
        for (index, step) in steps.iter().enumerate() {
            if index == 0 {
                query.push_str(" UNWIND $rows_0 AS row ");
            } else {
                write!(
                    query,
                    " WITH count(*) AS written \
                     UNWIND CASE WHEN written >= {last} THEN $rows_{index} ELSE [] END AS row "
                )
                .unwrap();
            }
            query.push_str(&step.write);
            last = step.rows;
        }
        query.push_str(" RETURN count(*)");
        (query, last)
    }
}

const OWNED: &str = "ON CREATE SET n:__FalkorSemanticOwned, n.__FalkorSemanticOwned = true";
/// `WITH` between the clauses makes `FalkorDB` use the index for both nodes. With one `MATCH` after
/// the other, it reads all nodes.
const ENDS: &str = "WITH row[0] AS a, row[1] AS b, row[2] AS v";

/// The queries of one step, by the text after the parameter
#[derive(Debug, Default)]
struct Step {
    order: Vec<String>,
    rows: HashMap<String, Vec<String>>,
}

impl Step {
    fn push(&mut self, query: String, row: String) {
        if let Some(rows) = self.rows.get_mut(&query) {
            rows.push(row);
        } else {
            self.order.push(query.clone());
            self.rows.insert(query, vec![row]);
        }
    }

    fn into_queries(mut self) -> impl Iterator<Item = GroupedQuery> {
        self.order.into_iter().filter_map(move |query| {
            let rows = self.rows.remove(&query)?;
            Some(GroupedQuery {
                list: rows.join(","),
                write: query,
                rows: rows.len(),
            })
        })
    }
}

/// How to find a node: a pattern without its variable, where the key is `%`, and the quoted key
struct Node {
    pattern: String,
    key: String,
}

/// Where a relationship is written
struct Edge {
    round: usize,
    query: String,
}

/// The steps in their order. Labels are last, so a node has its properties when it gets them.
#[derive(Debug, Default)]
struct Steps {
    nodes: Step,
    /// The relationships in rounds, see [`Self::edge`]
    edges: Vec<Step>,
    properties: Step,
    labels: Step,
    seen: HashSet<(&'static str, String)>,
}

fn quote(text: &str) -> String {
    format!("'{}'", escape_cypher_literal(text))
}

impl Node {
    fn matching(&self, var: &str, key: &str) -> String {
        format!("MATCH ({var}:{})", self.pattern.replace('%', key))
    }
}

impl Steps {
    fn uri_node(&mut self, uri: &str, is_blank: bool) -> Node {
        let label = if is_blank { "BlankNode" } else { "Resource" };
        let hash = uri_key(uri);
        let is_new = self.seen.insert((label, uri.to_owned()));
        let uri = quote(uri);
        // An index on `uri` cannot find a long one.
        let Some(hash) = hash else {
            if is_new {
                let query =
                    format!("MERGE (n:{label} {{uri: row}}) {OWNED} SET n.isBlank = {is_blank}");
                self.nodes.push(query, uri.clone());
            }
            return Node {
                pattern: format!("{label} {{uri: %}}"),
                key: uri,
            };
        };
        let key = format!("'{hash}'");
        if is_new {
            let query = format!(
                "MERGE (n:{label} {{{NODE_KEY}: row[0]}}) {OWNED}, n.uri = row[1] \
                 SET n.isBlank = {is_blank}"
            );
            self.nodes.push(query, format!("[{key},{uri}]"));
        }
        Node {
            pattern: format!("{label} {{{NODE_KEY}: %}}"),
            key,
        }
    }

    fn literal_node(&mut self, literal: &Literal) -> Node {
        let datatype = literal.datatype();
        let hash = literal_key(literal.value(), datatype.as_str(), literal.language_tag());
        let key = format!("'{hash}'");
        if self.seen.insert(("Literal", hash)) {
            let mut query = format!(
                "MERGE (n:Literal {{{NODE_KEY}: row[0]}}) {OWNED}, n.value = row[1], \
                 n.datatype = row[2]"
            );
            let mut row = format!(
                "[{key},{},'{}'",
                quote(literal.value()),
                escape_cypher_string(datatype.as_str())
            );
            if let Some(language) = literal.language_tag() {
                query.push_str(", n.language = row[3]");
                row.push_str(&format!(
                    ",'{}'",
                    escape_cypher_string(&language.to_ascii_lowercase())
                ));
            }
            self.nodes.push(query, row + "]");
        }
        Node {
            pattern: format!("Literal {{{NODE_KEY}: %}}"),
            key,
        }
    }

    /// `set` is what to do with the relationship `e`, and `value` is `v` in it.
    ///
    /// `last` is the last relationship that sets the same property. After a deletion, the property
    /// gets the value of the oldest one that is left, so they must be created in their order. If
    /// this one needs another query, it is in the next round.
    fn edge(
        &mut self,
        from: &Node,
        to: &Node,
        predicate: (&str, &str),
        (set, value): (&str, &str),
        last: Option<&Edge>,
    ) -> Edge {
        let (predicate, local_name) = predicate;
        let name = sanitize_identifier(local_name);
        let query = format!(
            "{ENDS} {} WITH s, b, v {} WITH s, o, v \
             MERGE (s)-[e:{}{{predicate: '{}'}}]->(o){set}",
            from.matching("s", "a"),
            to.matching("o", "b"),
            name,
            escape_cypher_string(predicate),
        );
        let round = last.map_or(0, |last| last.round + usize::from(last.query != query));
        self.round(round)
            .push(query.clone(), format!("[{},{},{value}]", from.key, to.key));
        Edge { round, query }
    }

    fn round(&mut self, round: usize) -> &mut Step {
        if self.edges.len() <= round {
            self.edges.resize_with(round + 1, Step::default);
        }
        &mut self.edges[round]
    }

    fn property(&mut self, subject: &Node, property: &str, value: &str, is_date: bool) {
        self.properties.push(
            format!(
                "WITH row[0] AS a, row[1] AS v {} \
                 SET s.{property} = {}, s:__FalkorSemanticProperties",
                subject.matching("s", "a"),
                value_expression(is_date)
            ),
            format!("[{},{value}]", subject.key),
        );
    }

    fn named_statement(&mut self, triple: &Triple, subject: &str, graph: &GraphName) {
        let from = self.uri_node(subject, matches!(triple.subject, Subject::BlankNode(_)));
        let to = match &triple.object {
            Object::Iri(iri) => self.uri_node(iri.as_str(), false),
            Object::BlankNode(node) => self.uri_node(&format!("_:{}", node.label()), true),
            Object::Triple(term) => self.uri_node(&term.term_key(), false),
            Object::Literal(literal) => self.literal_node(literal),
        };
        let graph = match graph {
            GraphName::Iri(iri) => iri.as_str().to_owned(),
            GraphName::BlankNode(node) => format!("_:{}", node.label()),
        };
        let row = format!(
            "[{},{},['{}',{}]]",
            from.key,
            to.key,
            escape_cypher_string(triple.predicate.as_str()),
            quote(&graph)
        );
        if self
            .seen
            .insert(("", format!("{}{}{row}", from.pattern, to.pattern)))
        {
            self.round(0).push(
                format!(
                    "{ENDS} {} WITH s, b, v {} WITH s, o, v \
                     MERGE (s)-[r:`{NAMED_STATEMENT_TYPE}` {{predicate: v[0], graph: v[1]}}]->(o) \
                     {KEEP_STATEMENT}",
                    from.matching("s", "a"),
                    to.matching("o", "b"),
                ),
                row,
            );
        }
    }
}

/// A parameter cannot contain a date.
const fn value_expression(is_date: bool) -> &'static str {
    if is_date {
        "date(v)"
    } else {
        "v"
    }
}

impl CypherGenerator {
    /// Map `triples` of the default graph and those `quads` that are in a named graph. A triple gets
    /// the per-subject mapping, including collection arrays. A named statement is mapped on its own and
    /// never changes the properties of nodes.
    ///
    /// Lists that reach a blank node in `keep` (`_:label`) stay triples, for nodes that statements
    /// outside these triples also use.
    ///
    /// # Errors
    ///
    /// Returns [`MapperError::SubjectTooLarge`] if a statement would be too large to run.
    pub fn generate_writes(
        &self,
        triples: &[Triple],
        keep: &HashSet<String>,
        quads: &[Quad],
    ) -> Result<Writes, MapperError> {
        let subjects = self.collect_subjects(triples, keep);
        let mut statements = self.subject_statements(&subjects)?;
        for quad in quads.iter().filter(|quad| !quad.is_default_graph()) {
            statements.extend(self.generate_quad(quad)?);
        }
        let grouped = self.uses_merge().then(|| {
            if self.splits_subjects() {
                // The last value of a property would be unknown.
                let whole = Self::new().collect_subjects(triples, keep);
                self.group_subjects(&whole, quads)
            } else {
                self.group_subjects(&subjects, quads)
            }
        });
        Ok(Writes {
            statements,
            grouped,
        })
    }

    /// The steps for [`Writes::grouped`]
    fn group_subjects(&self, subjects: &[SubjectData], quads: &[Quad]) -> Vec<GroupedQuery> {
        let mut steps = Steps::default();
        for data in subjects {
            let subject = steps.uri_node(&data.uri, data.is_blank);
            // A later value of a property replaces an earlier one, also of another predicate.
            // The properties keep the order of their last values.
            let mut properties: HashMap<String, (usize, String, bool)> = HashMap::new();
            let mut position = 0;
            let mut last_edges: HashMap<String, Edge> = HashMap::new();
            let mut set_property = |property: String, value: String, is_date: bool| {
                position += 1;
                properties.insert(property, (position, value, is_date));
            };
            for (predicate, literal) in data.distinct_literals() {
                let object = steps.literal_node(literal);
                let names = (predicate.as_str(), predicate.local_name());
                let property = sanitize_identifier(predicate.local_name());
                if is_reserved_property(&property) {
                    steps.edge(&subject, &object, names, ("", "null"), None);
                    continue;
                }
                let is_date = CypherGenerator::is_date(literal);
                let value = if is_date {
                    quote(literal.value())
                } else {
                    Self::array_element_value(literal)
                };
                let set = property_of_edge(&property, is_date);
                let last = last_edges.get(&property);
                let edge = steps.edge(&subject, &object, names, (&set, &value), last);
                last_edges.insert(property.clone(), edge);
                set_property(property, value, is_date);
            }
            for rel in data.distinct_relationships() {
                let object = steps.uri_node(&rel.target_uri, rel.target_is_blank);
                let names = (rel.predicate.as_str(), rel.local_name.as_str());
                let label = rel.type_local_name.as_deref().and_then(Self::type_label);
                if let Some(label) = label {
                    let set = " SET e.__FalkorSemanticTypeLabel = v";
                    steps.edge(&subject, &object, names, (set, &format!("'{label}'")), None);
                    steps.labels.push(
                        format!(
                            "{} SET s:{label}, s:__FalkorSemanticTyped",
                            subject.matching("s", "row")
                        ),
                        subject.key.clone(),
                    );
                } else if let Some((property, values)) = &rel.array {
                    let value = format!("[{}]", values.join(","));
                    let set = property_of_edge(property, false);
                    let last = last_edges.get(property);
                    let edge = steps.edge(&subject, &object, names, (&set, &value), last);
                    last_edges.insert(property.clone(), edge);
                    set_property(property.clone(), value, false);
                } else {
                    steps.edge(&subject, &object, names, ("", "null"), None);
                }
            }
            let mut properties: Vec<_> = properties.into_iter().collect();
            properties.sort_unstable_by_key(|(_, (position, ..))| *position);
            for (property, (_, value, is_date)) in properties {
                steps.property(&subject, &property, &value, is_date);
            }
        }
        for quad in quads {
            if let Some(graph) = &quad.graph {
                let subject = self.subject_uri(&quad.triple.subject);
                steps.named_statement(&quad.triple, &subject, graph);
            }
        }
        let Steps {
            nodes,
            edges,
            properties,
            labels,
            ..
        } = steps;
        std::iter::once(nodes)
            .chain(edges)
            .chain([properties, labels])
            .flat_map(Step::into_queries)
            .collect()
    }
}

/// The edge records the property that it sets, for `RDF.DELETE` to remove both.
fn property_of_edge(property: &str, is_date: bool) -> String {
    format!(
        " SET e.__FalkorSemanticProperty = '{property}', e.__FalkorSemanticValue = {}",
        value_expression(is_date)
    )
}

#[cfg(test)]
mod tests {
    use falkorsemantic_parser::formats::{NQuadsReader, NTriplesReader};

    use super::*;

    fn grouped(data: &str) -> Vec<GroupedQuery> {
        let triples = NTriplesReader::new().parse_all_str(data).unwrap();
        CypherGenerator::new()
            .generate_writes(&triples, &HashSet::new(), &[])
            .unwrap()
            .grouped
            .unwrap()
    }

    #[test]
    fn properties_have_the_order_of_their_last_values() {
        let data = "<urn:s> <http://e/1#a> \"1\" .\n<urn:s> <http://e/b> \"2\" .\n\
                    <urn:s> <http://e/c> \"3\" .\n<urn:s> <http://e/2#a> \"4\" .\n";
        let queries = grouped(data);
        let texts: Vec<&str> = queries
            .iter()
            .map(|query| query.write.as_str())
            .filter(|write| write.contains(" SET s."))
            .collect();
        let names: Vec<_> = ["b", "c", "a"]
            .map(|name| format!(" SET s.{name} ="))
            .into();
        assert_eq!(texts.len(), names.len(), "{queries:?}");
        for (text, name) in texts.iter().zip(&names) {
            assert!(text.contains(name), "{texts:?}");
        }
    }

    #[test]
    fn subjects_share_their_queries() {
        let data: String = (0..50)
            .map(|i| {
                format!("<urn:{i}> <http://e/p> <urn:o> .\n<urn:{i}> <http://e/n> \"{i}\" .\n")
            })
            .collect();
        let queries = grouped(&data);
        let rows: Vec<_> = queries.iter().map(|query| query.rows).collect();
        // IRIs, literals, relationships to literals and to IRIs, and properties
        assert_eq!(rows, [51, 50, 50, 50, 50], "{queries:#?}");
    }

    #[test]
    fn steps_can_be_one_query() {
        let steps = |count: usize| {
            // One step writes all nodes, and there is one for each predicate.
            let data: String = (1..count)
                .map(|i| format!("<urn:s> <urn:p{i}> <urn:o> .\n"))
                .collect();
            let steps = grouped(&data);
            assert_eq!(steps.len(), count);
            steps
        };
        assert_eq!(GroupedQuery::queries(&[], true), []);
        assert_eq!(GroupedQuery::queries(&steps(2), false).len(), 2);
        let two = GroupedQuery::queries(&steps(2), true);
        assert_eq!(two.len(), 1);
        let (query, rows) = &two[0];
        assert!(
            query.starts_with("CYPHER rows_0=['urn:s','urn:o'] rows_1=[["),
            "{query}"
        );
        assert!(
            query.contains("WHEN written >= 2 THEN $rows_1 ELSE []"),
            "{query}"
        );
        assert_eq!((query.matches("RETURN count(*)").count(), *rows), (1, 1));

        assert!(GroupedQuery::can_join(&steps(MAX_JOINED_STEPS)));
        assert!(!GroupedQuery::can_join(&steps(MAX_JOINED_STEPS + 1)));
    }

    #[test]
    fn the_last_value_sets_the_property() {
        let queries = grouped(
            "<urn:s> <http://e/1#n> \"a\" .\n<urn:s> <http://e/2#n> \"b\" .\n\
             <urn:s> <http://e/1#n> \"2026-02-28\"^^<http://www.w3.org/2001/XMLSchema#date> .\n",
        );
        let properties: Vec<_> = queries
            .iter()
            .filter(|query| query.write.contains("SET s.n"))
            .collect();
        assert_eq!(properties.len(), 1, "{queries:#?}");
        assert_eq!(properties[0].rows, 1);
        assert!(properties[0].list.contains("['urn:s','2026-02-28']"));
        assert!(properties[0].write.contains("SET s.n = date(v)"));
    }

    #[test]
    fn values_of_a_property_are_written_in_their_order() {
        let queries = grouped(
            "<urn:a> <http://e/1#n> \"a1\" .\n<urn:a> <http://e/2#n> \"a2\" .\n\
             <urn:a> <http://e/1#n> \"a3\" .\n<urn:a> <http://e/1#n> \"a4\" .\n\
             <urn:b> <http://e/2#n> \"b1\" .\n<urn:b> <http://e/1#n> \"b2\" .\n\
             <urn:b> <http://e/1#other> \"b3\" .\n",
        );
        let position = |value: &str| {
            let value = format!(",'{value}']");
            let is_edge = |query: &GroupedQuery| query.write.contains("MERGE (s)-[e:");
            let step = queries
                .iter()
                .position(|query| is_edge(query) && query.list.contains(&value))
                .unwrap();
            (step, queries[step].list.find(&value))
        };
        for (first, second) in [("a1", "a2"), ("a2", "a3"), ("a3", "a4"), ("b1", "b2")] {
            assert!(position(first) < position(second), "{first} {second}");
        }
        // Another property needs no new round.
        assert!(position("b3") < position("b2"));
    }

    #[test]
    fn labels_are_last() {
        let queries = grouped(
            "<urn:s> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://e/Person> .\n\
             <urn:s> <http://e/name> \"x\" .\n",
        );
        let last = &queries.last().unwrap().write;
        assert!(
            last.contains("SET s:Person, s:__FalkorSemanticTyped"),
            "{last}"
        );
    }

    #[test]
    fn named_statements_are_stored_once_and_set_no_properties() {
        let data = "<urn:s> <http://e/n> \"x\" <urn:g> .\n".repeat(2)
            + "<urn:s> <http://e/n> \"x\" <urn:h> .\n";
        let quads = NQuadsReader::new().parse_all_str(&data).unwrap();
        let queries = CypherGenerator::new()
            .generate_writes(&[], &HashSet::new(), &quads)
            .unwrap()
            .grouped
            .unwrap();
        let last = queries.last().unwrap();
        assert!(last.write.contains("[r:`rdf:named` {"), "{queries:#?}");
        assert_eq!((queries.len(), last.rows), (3, 2));
    }

    #[test]
    fn a_limit_for_subjects_does_not_change_the_last_value() {
        let data = "<urn:s> <http://e/n> \"2026-01-01\"^^<http://www.w3.org/2001/XMLSchema#date> .\n\
                    <urn:s> <http://e/n> \"b\" .\n\
                    <urn:s> <http://e/n> \"2026-01-03\"^^<http://www.w3.org/2001/XMLSchema#date> .\n";
        let triples = NTriplesReader::new().parse_all_str(data).unwrap();
        let split = CypherGenerator::new().with_max_subject_triples(1);
        let writes = split
            .generate_writes(&triples, &HashSet::new(), &[])
            .unwrap();
        assert_eq!(writes.statements.len(), 3);
        assert_eq!(writes.grouped.unwrap(), grouped(data));
    }

    #[test]
    fn some_writes_need_the_statements() {
        let write = |generator: CypherGenerator, data: &str| {
            let triples = NTriplesReader::new().parse_all_str(data).unwrap();
            generator
                .generate_writes(&triples, &HashSet::new(), &[])
                .unwrap()
                .grouped
        };
        let data = "<urn:s> <urn:p> <urn:o> .\n";
        assert!(write(CypherGenerator::with_create(), data).is_none());
    }
}
