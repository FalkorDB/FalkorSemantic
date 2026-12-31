//! Cypher Query Generator
//!
//! Generates Cypher statements for inserting RDF data into `FalkorDB`.

use std::{collections::HashSet, fmt::Write};

use falkorsemantic_parser::rdf::{GraphName, Literal, Object, Quad, Subject, Triple};

use super::schema::{
    escape_cypher_literal, escape_cypher_string, is_reserved_property, literal_key, rdf_predicates,
    sanitize_identifier, uri_key, Edge, LiteralNode, PropertyValue, ResourceNode, NODE_KEY,
};
use crate::MapperError;

/// The array for each list that is one: its property name and values, by the `_:label` of the
/// first list node.
type ListArrays = std::collections::HashMap<String, (String, Vec<String>)>;

/// XSD date datatype IRI
const XSD_DATE: &str = "http://www.w3.org/2001/XMLSchema#date";
pub const NAMED_STATEMENT_TYPE: &str = "rdf:named";

/// The clause after the `MERGE` of a named statement `r`. `RDF.INFER` marks its results, and replaces
/// them later. If a user inserts one of them, it must stay.
pub(super) const KEEP_STATEMENT: &str = "ON MATCH SET r.inferred = null";

/// The namespace of the XML Schema datatypes.
const XSD: &str = "http://www.w3.org/2001/XMLSchema#";
/// `xsd:integer` and the types that XML Schema derives from it.
const XSD_INTEGER_TYPES: &[&str] = &[
    "integer",
    "nonPositiveInteger",
    "negativeInteger",
    "long",
    "int",
    "short",
    "byte",
    "nonNegativeInteger",
    "unsignedLong",
    "unsignedInt",
    "unsignedShort",
    "unsignedByte",
    "positiveInteger",
];

const XSD_DECIMAL: &str = "http://www.w3.org/2001/XMLSchema#decimal";
const XSD_DOUBLE: &str = "http://www.w3.org/2001/XMLSchema#double";
const XSD_FLOAT: &str = "http://www.w3.org/2001/XMLSchema#float";
const XSD_BOOLEAN: &str = "http://www.w3.org/2001/XMLSchema#boolean";

// FalkorDB 6.2.0 can crash on generated writes of about 1300 to 1750 lines.
// Bound individual writes and use a lower limit for an atomic request, which
// holds the transaction open for the whole input.
const MAX_SUBJECT_QUERY_LINES: usize = 1000;

/// Most lines a composed atomic query holds.
///
/// Lines measure query size because the generator writes at most one `MERGE`, with its `SET`s,
/// per line, and line breaks inside RDF values are escaped.
const MAX_ATOMIC_QUERY_LINES: usize = 600;

/// Separates two statements in one query. The aggregation drops every variable of the statement
/// before it, and always yields one row, so rows a `MERGE` multiplied do not reach the next one.
const SCOPE_BARRIER: &str = "\nWITH count(*) AS _scope\n";

/// Generates Cypher statements for RDF triples
#[derive(Debug, Default)]
pub struct CypherGenerator {
    /// Whether to use MERGE instead of CREATE for idempotent operations
    use_merge: bool,
    /// The triples of one subject after which a batch starts another statement for it
    max_subject_triples: Option<usize>,
}

impl CypherGenerator {
    /// Create a new Cypher generator
    #[must_use]
    pub const fn new() -> Self {
        Self {
            use_merge: true,
            max_subject_triples: None,
        }
    }

    /// Create a generator that uses CREATE instead of MERGE
    #[must_use]
    pub const fn with_create() -> Self {
        Self {
            use_merge: false,
            max_subject_triples: None,
        }
    }

    /// Split subjects in a batch after this number of triples. Without a number, a subject has one
    /// statement.
    #[must_use]
    pub const fn with_max_subject_triples(mut self, max: usize) -> Self {
        self.max_subject_triples = Some(max);
        self
    }

    /// Set whether to use MERGE (true) or CREATE (false)
    pub fn set_use_merge(&mut self, use_merge: bool) {
        self.use_merge = use_merge;
    }

    pub(super) const fn uses_merge(&self) -> bool {
        self.use_merge
    }

    const fn operation(&self) -> &str {
        if self.use_merge {
            "MERGE"
        } else {
            "CREATE"
        }
    }

    /// Write a node that `key` identifies. A new node also gets `values`.
    fn generate_node(&self, var: &str, label: &str, key: &str, values: &str) -> String {
        let new = if self.use_merge {
            "ON CREATE SET"
        } else {
            "SET"
        };
        format!(
            "{} ({var}:{label} {{{key}}}) {new} {var}:__FalkorSemanticOwned, \
             {var}.__FalkorSemanticOwned = true{values}",
            self.operation()
        )
    }

    fn generate_uri_node(&self, var: &str, uri: &str, is_blank: bool) -> String {
        let label = if is_blank { "BlankNode" } else { "Resource" };
        // A triple term contains the text of a literal.
        let text = escape_cypher_literal(uri);
        let node = match uri_key(uri) {
            None => self.generate_node(var, label, &format!("uri: '{text}'"), ""),
            // `MERGE` would use the index on `uri`, which cannot find it.
            Some(key) => self.generate_node(
                var,
                label,
                &format!("{NODE_KEY}: '{key}'"),
                &format!(", {var}.uri = '{text}'"),
            ),
        };
        // This is not part of the key, so that a node without it is found.
        format!("{node} SET {var}.isBlank = {is_blank}")
    }

    /// Generate Cypher for a triple
    ///
    /// Returns a single combined Cypher statement that handles the entire triple,
    /// ensuring variable bindings are preserved within the query.
    pub fn generate_triple(&self, triple: &Triple) -> Result<Vec<String>, MapperError> {
        // Build a single combined query for the triple
        let mut parts = Vec::new();

        // Create/merge subject node
        let subject_uri = self.subject_uri(&triple.subject);
        let subject_var = "s";
        let is_blank = matches!(triple.subject, Subject::BlankNode(_));
        parts.push(self.generate_uri_node(subject_var, &subject_uri, is_blank));

        // Generate based on object type
        match &triple.object {
            Object::Iri(iri) => {
                // Object is a resource
                let object_uri = iri.as_str();
                parts.push(self.generate_uri_node("o", object_uri, false));
                let is_type = triple.predicate.as_str() == rdf_predicates::RDF_TYPE;
                parts.push(self.generate_named_edge(
                    subject_var,
                    "o",
                    if is_type { "rel" } else { "" },
                    triple.predicate.as_str(),
                    triple.predicate.local_name(),
                ));
                if is_type {
                    parts.push(Self::generate_type_projection("s", "rel", iri.local_name()));
                }
            }
            Object::Triple(term) => {
                parts.push(self.generate_uri_node("o", &term.term_key(), false));
                parts.push(self.generate_edge(
                    subject_var,
                    "o",
                    triple.predicate.as_str(),
                    triple.predicate.local_name(),
                ));
            }
            Object::BlankNode(bn) => {
                // Object is a blank node
                let bn_id = format!("_:{}", bn.label());
                parts.push(self.generate_uri_node("o", &bn_id, true));
                parts.push(self.generate_edge(
                    subject_var,
                    "o",
                    triple.predicate.as_str(),
                    triple.predicate.local_name(),
                ));
            }
            Object::Literal(lit) => {
                parts.push(self.generate_literal_relationship("s", "o", &triple.predicate, lit));
            }
        }

        // Combine all parts into a single statement with newlines for readability
        let combined = parts.join("\n");
        Ok(vec![combined])
    }

    /// Generate Cypher for a quad (triple in a named graph)
    pub fn generate_quad(&self, quad: &Quad) -> Result<Vec<String>, MapperError> {
        let Some(graph) = &quad.graph else {
            return self.generate_triple(&quad.triple);
        };
        let graph_name = match graph {
            GraphName::Iri(iri) => iri.as_str().to_string(),
            GraphName::BlankNode(bn) => format!("_:{}", bn.label()),
        };
        let triple = &quad.triple;
        let is_blank = matches!(triple.subject, Subject::BlankNode(_));
        let subject = self.generate_uri_node("s", &self.subject_uri(&triple.subject), is_blank);
        let object = match &triple.object {
            Object::Iri(iri) => self.generate_uri_node("o", iri.as_str(), false),
            Object::BlankNode(bn) => {
                self.generate_uri_node("o", &format!("_:{}", bn.label()), true)
            }
            Object::Triple(term) => self.generate_uri_node("o", &term.term_key(), false),
            Object::Literal(literal) => self.generate_literal_node("o", literal),
        };
        // A separate edge type keeps legacy default-graph MERGE patterns from matching
        // named statements. Only default statements populate node-level projections.
        let keep = if self.use_merge { KEEP_STATEMENT } else { "" };
        Ok(vec![format!(
            "{subject}\n{object}\n{} (s)-[r:`{NAMED_STATEMENT_TYPE}` {{predicate: '{}', graph: '{}'}}]->(o) {keep}",
            self.operation(),
            escape_cypher_string(triple.predicate.as_str()),
            escape_cypher_literal(&graph_name)
        ).trim_end().to_owned()])
    }

    pub(super) fn subject_uri(&self, subject: &Subject) -> String {
        match subject {
            Subject::Iri(iri) => iri.as_str().to_string(),
            Subject::BlankNode(bn) => format!("_:{}", bn.label()),
        }
    }

    fn generate_edge(
        &self,
        from_var: &str,
        to_var: &str,
        predicate: &str,
        local_name: &str,
    ) -> String {
        self.generate_named_edge(from_var, to_var, "", predicate, local_name)
    }

    fn generate_named_edge(
        &self,
        from_var: &str,
        to_var: &str,
        edge_var: &str,
        predicate: &str,
        local_name: &str,
    ) -> String {
        let edge_type = sanitize_identifier(local_name);
        format!(
            "{} ({})-[{edge_var}:{}{{predicate: '{}'}}]->({})",
            self.operation(),
            from_var,
            edge_type,
            escape_cypher_string(predicate),
            to_var
        )
    }

    /// Native Cypher scalar for numeric and boolean literals, rendered from
    /// the parsed value so source spellings such as `010` or `.5` never reach
    /// the Cypher lexer.
    fn native_scalar_value(literal: &Literal) -> Option<String> {
        let finite_float = || {
            literal
                .as_float()
                .filter(|value| value.is_finite())
                .map(|value| format!("{value:?}"))
        };
        // The datatype alone decides, so an identifier such as "010" stays a string. Integers
        // outside the signed 64-bit range stay strings rather than rounded floats.
        match literal.explicit_datatype()?.as_str() {
            XSD_DECIMAL | XSD_DOUBLE | XSD_FLOAT => finite_float(),
            XSD_BOOLEAN => literal.as_bool().map(|value| value.to_string()),
            datatype => {
                let name = datatype.strip_prefix(XSD)?;
                XSD_INTEGER_TYPES
                    .contains(&name)
                    .then(|| literal.as_integer())?
                    .map(|value| value.to_string())
            }
        }
    }

    pub(super) fn array_element_value(literal: &Literal) -> String {
        Self::native_scalar_value(literal)
            .unwrap_or_else(|| format!("'{}'", escape_cypher_literal(literal.value())))
    }

    /// Whether the property for this literal is a Cypher date
    pub(super) fn is_date(literal: &Literal) -> bool {
        literal
            .explicit_datatype()
            .is_some_and(|datatype| datatype.as_str() == XSD_DATE)
            && literal.as_date().is_some()
    }

    fn literal_projection_value(literal: &Literal) -> String {
        if Self::is_date(literal) {
            return format!("date('{}')", escape_cypher_string(literal.value()));
        }
        Self::array_element_value(literal)
    }

    /// The label of the instances of a class, if they get one
    pub(super) fn type_label(local_name: &str) -> Option<String> {
        let label = sanitize_identifier(local_name);
        let is_reserved = matches!(label.as_str(), "Resource" | "BlankNode" | "Literal")
            || label.starts_with("__FalkorSemantic");
        (!is_reserved).then_some(label)
    }

    fn generate_type_projection(subject: &str, edge: &str, local_name: &str) -> String {
        let Some(label) = Self::type_label(local_name) else {
            return String::new();
        };
        format!(
            "SET {subject}:{label}, {subject}:__FalkorSemanticTyped, \
             {edge}.__FalkorSemanticTypeLabel = '{label}'"
        )
    }

    fn generate_literal_node(&self, var: &str, literal: &Literal) -> String {
        let datatype = literal.datatype();
        let mut values = format!(
            ", {var}.value = '{}', {var}.datatype = '{}'",
            escape_cypher_literal(literal.value()),
            escape_cypher_string(datatype.as_str())
        );
        if let Some(language) = literal.language_tag() {
            write!(
                values,
                ", {var}.language = '{}'",
                escape_cypher_string(&language.to_ascii_lowercase())
            )
            .unwrap();
        }
        // An index cannot find an empty or long value, so only the key is compared.
        let key = literal_key(literal.value(), datatype.as_str(), literal.language_tag());
        self.generate_node(var, "Literal", &format!("{NODE_KEY}: '{key}'"), &values)
    }

    /// Set a property of a subject. The edge records it, for `RDF.DELETE` to remove both.
    fn generate_property(subject: &str, edge: &str, property: &str, value: &str) -> String {
        format!(
            "SET {subject}.{property} = {value}, {subject}:__FalkorSemanticProperties, \
             {edge}.__FalkorSemanticProperty = '{property}', \
             {edge}.__FalkorSemanticValue = {subject}.{property}"
        )
    }

    fn generate_literal_relationship(
        &self,
        subject_var: &str,
        object_var: &str,
        predicate: &falkorsemantic_parser::rdf::Iri,
        literal: &Literal,
    ) -> String {
        let edge_var = format!("{object_var}Edge");
        let mut query = format!(
            "{}\n{}",
            self.generate_literal_node(object_var, literal),
            self.generate_named_edge(
                subject_var,
                object_var,
                &edge_var,
                predicate.as_str(),
                predicate.local_name()
            )
        );
        let property = sanitize_identifier(predicate.local_name());
        if !is_reserved_property(&property) {
            let value = Self::literal_projection_value(literal);
            query.push('\n');
            query.push_str(&Self::generate_property(
                subject_var,
                &edge_var,
                &property,
                &value,
            ));
        }
        query
    }

    /// Find the RDF collections that contain only simple values. Their statements are stored
    /// like all others, and the array is an additional property for Cypher users.
    ///
    /// RDF collections are represented as:
    /// - subject predicate _:head
    /// - _:head rdf:first value1
    /// - _:head rdf:rest _:node2
    /// - _:node2 rdf:first value2
    /// - _:node2 rdf:rest rdf:nil
    ///
    /// These are converted to array properties if all values are literals or IRIs.
    fn list_arrays(&self, triples: &[Triple], keep: &HashSet<String>) -> ListArrays {
        use std::collections::HashMap;

        // Map blank nodes to their rdf:first and rdf:rest values
        let mut first_map: HashMap<String, &Object> = HashMap::new();
        let mut rest_map: HashMap<String, &Object> = HashMap::new();
        // bn_id -> (subject_uri, sanitized_property_name)
        let mut collection_heads: HashMap<String, (String, String)> = HashMap::new();
        // Every reference to a blank node, keyed like the array property it could become.
        let mut references: Vec<(String, (String, String))> = Vec::new();
        // Statements pointing at each blank node, and statements about it.
        let mut incoming: HashMap<String, usize> = HashMap::new();
        let mut outgoing: HashMap<String, usize> = HashMap::new();

        // First pass: identify collection structure. A repeated statement is one RDF statement.
        let mut distinct: HashSet<&Triple> = HashSet::new();
        for triple in triples {
            if !distinct.insert(triple) {
                continue;
            }
            let subject_uri = self.subject_uri(&triple.subject);
            if let Subject::BlankNode(bn) = &triple.subject {
                *outgoing.entry(format!("_:{}", bn.label())).or_default() += 1;
            }
            if let Object::BlankNode(bn) = &triple.object {
                *incoming.entry(format!("_:{}", bn.label())).or_default() += 1;
            }

            if matches!(triple.object, Object::Literal(_)) {
                // Any literal, rdf:first included, sets a property that competes with a list.
                references.push((
                    String::new(),
                    (
                        subject_uri.clone(),
                        sanitize_identifier(triple.predicate.local_name()),
                    ),
                ));
            }

            if triple.predicate.as_str() == rdf_predicates::RDF_FIRST {
                // This is a rdf:first triple
                if let Subject::BlankNode(bn) = &triple.subject {
                    first_map.insert(format!("_:{}", bn.label()), &triple.object);
                }
            } else if triple.predicate.as_str() == rdf_predicates::RDF_REST {
                // This is a rdf:rest triple
                if let Subject::BlankNode(bn) = &triple.subject {
                    rest_map.insert(format!("_:{}", bn.label()), &triple.object);
                }
            } else if let Object::BlankNode(bn) = &triple.object {
                // This could be a collection head (subject predicate _:bn)
                let bn_id = format!("_:{}", bn.label());
                let key = (
                    subject_uri,
                    sanitize_identifier(triple.predicate.local_name()),
                );
                references.push((bn_id.clone(), key.clone()));
                // Check if this blank node is part of a collection
                // (it will be the head if it has rdf:first)
                collection_heads.insert(bn_id, key);
            }
        }

        // Second pass: build collections
        // A list becomes an array only when it is certainly one value of its subject: every node
        // is referred to once and has only its rdf:first and rdf:rest, and the property is not
        // one the mapper owns.
        // Lists that would set the same property of one subject stay as triples, rather than one
        // array replacing another. Every possible list counts, even one rejected below.
        let mut keys: HashMap<&(String, String), usize> = HashMap::new();
        for (bn_id, key) in &references {
            if bn_id.is_empty() || first_map.contains_key(bn_id) {
                *keys.entry(key).or_default() += 1;
            }
        }
        let mut arrays = ListArrays::new();

        for (head_bn_id, key) in collection_heads.iter().filter(|(bn_id, key)| {
            first_map.contains_key(*bn_id) && keys[key] == 1 && !is_reserved_property(&key.1)
        }) {
            // Try to build the collection
            let mut current_bn = head_bn_id.clone();
            let mut values = Vec::new();
            let mut collection_blank_nodes = HashSet::new();
            let mut is_simple_collection = true;

            loop {
                if !collection_blank_nodes.insert(current_bn.clone())
                    || keep.contains(&current_bn)
                    || incoming.get(&current_bn) != Some(&1)
                    || outgoing.get(&current_bn) != Some(&2)
                {
                    // Cyclic, shared or annotated chains are kept as they are.
                    is_simple_collection = false;
                    break;
                }

                // Get the rdf:first value
                if let Some(first_obj) = first_map.get(&current_bn) {
                    match first_obj {
                        Object::Literal(lit) => {
                            values.push(Self::array_element_value(lit));
                        }
                        Object::Iri(iri) => {
                            // Simple IRI value - store as string
                            values.push(format!("'{}'", escape_cypher_string(iri.as_str())));
                        }
                        Object::BlankNode(_) | Object::Triple(_) => {
                            // Nested blank node - not a simple collection
                            is_simple_collection = false;
                            break;
                        }
                    }
                } else {
                    // Missing rdf:first - malformed collection
                    is_simple_collection = false;
                    break;
                }

                // Get the rdf:rest value
                if let Some(rest_obj) = rest_map.get(&current_bn) {
                    match rest_obj {
                        Object::Iri(iri) if iri.as_str() == rdf_predicates::RDF_NIL => {
                            // End of collection
                            break;
                        }
                        Object::BlankNode(bn) => {
                            // Continue to next node
                            current_bn = format!("_:{}", bn.label());
                        }
                        _ => {
                            // Unexpected rdf:rest value
                            is_simple_collection = false;
                            break;
                        }
                    }
                } else {
                    // Missing rdf:rest - malformed collection
                    is_simple_collection = false;
                    break;
                }
            }

            if is_simple_collection && !values.is_empty() {
                arrays.insert(head_bn_id.clone(), (key.1.clone(), values));
            }
        }

        arrays
    }

    /// Generate a batch of statements for multiple triples
    ///
    /// Generate one complete statement per subject, preserving first appearance order
    /// for subjects with ordinary triples. Keeping one statement lets type labels and
    /// required properties be committed together.
    ///
    /// Execute statements separately or join them with [`Self::compose_atomic`].
    /// A statement over the write size limit is reported before any statements are returned.
    pub fn generate_batch(&self, triples: &[Triple]) -> Result<Vec<String>, MapperError> {
        self.subject_statements(&self.collect_subjects(triples, &HashSet::new()))
    }

    /// One complete statement for each subject, see [`Self::generate_batch`]
    pub(super) fn subject_statements(
        &self,
        subjects: &[SubjectData],
    ) -> Result<Vec<String>, MapperError> {
        subjects
            .iter()
            .map(|subject| {
                let query = self.generate_subject_query(subject);
                let lines = query.lines().count();
                if lines > MAX_SUBJECT_QUERY_LINES {
                    return Err(MapperError::SubjectTooLarge {
                        lines,
                        limit: MAX_SUBJECT_QUERY_LINES,
                    });
                }
                Ok(query)
            })
            .collect()
    }

    /// Whether a subject can have several statements
    pub(super) const fn splits_subjects(&self) -> bool {
        self.max_subject_triples.is_some()
    }

    /// Group triples by their subject, in the order of its first appearance. Every list that reaches
    /// a blank node in `keep` (`_:label`), such as nodes also used outside this batch, stays triples.
    pub(super) fn collect_subjects(
        &self,
        triples: &[Triple],
        keep: &HashSet<String>,
    ) -> Vec<SubjectData> {
        use std::collections::HashMap;

        let mut arrays = self.list_arrays(triples, keep);

        // Group triples by subject URI
        let mut subject_indices = HashMap::new();
        let mut subjects = Vec::new();

        for triple in triples {
            let subject_uri = self.subject_uri(&triple.subject);
            let is_blank = matches!(triple.subject, Subject::BlankNode(_));

            let index = subject_indices
                .entry(subject_uri.clone())
                .or_insert(subjects.len());
            let is_full = subjects.get(*index).is_some_and(|data: &SubjectData| {
                let triples = data.literal_relationships.len() + data.relationships.len();
                self.max_subject_triples.is_some_and(|max| triples >= max)
            });
            if is_full {
                *index = subjects.len();
            }
            if *index == subjects.len() {
                subjects.push(SubjectData::new(subject_uri, is_blank));
            }
            let data = &mut subjects[*index];

            match &triple.object {
                Object::Literal(lit) => data
                    .literal_relationships
                    .push((triple.predicate.clone(), lit.clone())),
                Object::Iri(iri) => data.relationships.push(RelationshipData {
                    predicate: triple.predicate.as_str().to_string(),
                    local_name: triple.predicate.local_name().to_string(),
                    target_uri: iri.as_str().to_string(),
                    target_is_blank: false,
                    array: None,
                    type_local_name: (triple.predicate.as_str() == rdf_predicates::RDF_TYPE)
                        .then(|| iri.local_name().to_string()),
                }),
                Object::Triple(term) => data.relationships.push(RelationshipData {
                    predicate: triple.predicate.as_str().to_string(),
                    local_name: triple.predicate.local_name().to_string(),
                    target_uri: term.term_key(),
                    target_is_blank: false,
                    array: None,
                    type_local_name: None,
                }),
                Object::BlankNode(bn) => data.relationships.push(RelationshipData {
                    predicate: triple.predicate.as_str().to_string(),
                    local_name: triple.predicate.local_name().to_string(),
                    target_uri: format!("_:{}", bn.label()),
                    target_is_blank: true,
                    array: arrays.remove(&format!("_:{}", bn.label())),
                    type_local_name: None,
                }),
            }
        }

        subjects
    }

    /// Join statements from [`Self::generate_batch`] into one query, which `FalkorDB` runs as one
    /// transaction.
    ///
    /// # Errors
    ///
    /// Returns [`MapperError::AtomicTooLarge`] when the query would be larger than `FalkorDB` can
    /// safely run.
    pub fn compose_atomic(&self, statements: &[String]) -> Result<String, MapperError> {
        let query = statements.join(SCOPE_BARRIER);
        let lines = query.lines().count();
        if lines > MAX_ATOMIC_QUERY_LINES {
            return Err(MapperError::AtomicTooLarge {
                lines,
                limit: MAX_ATOMIC_QUERY_LINES,
            });
        }
        Ok(query)
    }

    /// Generate a combined Cypher query for a subject with all its data
    fn generate_subject_query(&self, data: &SubjectData) -> String {
        let mut parts = Vec::new();

        // The base label is the same in all batches, also if only one of them has the type.
        parts.push(self.generate_uri_node("s", &data.uri, data.is_blank));

        for (idx, (predicate, literal)) in data.distinct_literals().into_iter().enumerate() {
            parts.push(self.generate_literal_relationship(
                "s",
                &format!("literal{idx}"),
                predicate,
                literal,
            ));
        }

        for (idx, rel) in data.distinct_relationships().enumerate() {
            let target_var = format!("o{idx}");
            parts.push(self.generate_uri_node(&target_var, &rel.target_uri, rel.target_is_blank));

            // MERGE relationship
            let edge = format!("rel{idx}");
            parts.push(self.generate_named_edge(
                "s",
                &target_var,
                if rel.type_local_name.is_some() || rel.array.is_some() {
                    &edge
                } else {
                    ""
                },
                &rel.predicate,
                &rel.local_name,
            ));
            if let Some(local_name) = &rel.type_local_name {
                parts.push(Self::generate_type_projection("s", &edge, local_name));
            }
            if let Some((property, values)) = &rel.array {
                let values = format!("[{}]", values.join(", "));
                parts.push(Self::generate_property("s", &edge, property, &values));
            }
        }

        parts.join("\n")
    }
}

/// Helper struct to collect data about a subject
#[derive(Debug)]
pub(super) struct SubjectData {
    pub(super) uri: String,
    pub(super) is_blank: bool,
    pub(super) literal_relationships: Vec<(falkorsemantic_parser::rdf::Iri, Literal)>,
    pub(super) relationships: Vec<RelationshipData>,
}

impl SubjectData {
    const fn new(uri: String, is_blank: bool) -> Self {
        Self {
            uri,
            is_blank,
            literal_relationships: Vec::new(),
            relationships: Vec::new(),
        }
    }

    /// The literals without repetitions, each at its last position, as the last one sets the
    /// property of the subject.
    pub(super) fn distinct_literals(&self) -> Vec<&(falkorsemantic_parser::rdf::Iri, Literal)> {
        let mut seen = HashSet::new();
        let mut literals: Vec<_> = self
            .literal_relationships
            .iter()
            .rev()
            .filter(|(predicate, literal)| {
                seen.insert((
                    predicate,
                    literal.value(),
                    literal.datatype(),
                    literal.language_tag().map(str::to_ascii_lowercase),
                ))
            })
            .collect();
        literals.reverse();
        literals
    }

    /// The relationships without repetitions, because `MERGE` does not find a relationship that
    /// the same part of a query created.
    pub(super) fn distinct_relationships(&self) -> impl Iterator<Item = &RelationshipData> {
        let mut seen = HashSet::new();
        self.relationships
            .iter()
            .filter(move |rel| seen.insert((&rel.predicate, &rel.target_uri, rel.target_is_blank)))
    }
}

/// Helper struct for relationship data
#[derive(Debug)]
pub(super) struct RelationshipData {
    pub(super) predicate: String,
    pub(super) local_name: String,
    pub(super) target_uri: String,
    pub(super) target_is_blank: bool,
    pub(super) type_local_name: Option<String>,
    /// The array property for a list that starts at the target.
    pub(super) array: Option<(String, Vec<String>)>,
}

/// Builder for constructing graph elements from RDF
#[derive(Debug, Default)]
pub struct GraphBuilder {
    /// Resource nodes indexed by URI
    resources: std::collections::HashMap<String, ResourceNode>,
    /// Literal nodes
    literals: Vec<LiteralNode>,
    /// Edges
    edges: Vec<(String, String, Edge, bool)>,
}

impl GraphBuilder {
    /// Create a new graph builder
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a triple to the graph
    pub fn add_triple(&mut self, triple: &Triple) {
        let subject_uri = match &triple.subject {
            Subject::Iri(iri) => iri.as_str().to_string(),
            Subject::BlankNode(bn) => format!("_:{}", bn.label()),
        };

        // Ensure subject node exists
        self.resources
            .entry(subject_uri.clone())
            .or_insert_with(|| match &triple.subject {
                Subject::Iri(iri) => ResourceNode::from_iri(iri.as_str().to_string()),
                Subject::BlankNode(bn) => ResourceNode::blank(bn.label().to_string()),
            });

        // Handle rdf:type
        if triple.predicate.as_str() == rdf_predicates::RDF_TYPE {
            if let Object::Iri(type_iri) = &triple.object {
                let label = sanitize_identifier(type_iri.local_name());
                if let Some(node) = self.resources.get_mut(&subject_uri) {
                    node.add_label(label);
                }
                return;
            }
        }

        // Handle object
        let (object_id, is_literal) = match &triple.object {
            Object::Iri(iri) => {
                let uri = iri.as_str().to_string();
                self.resources
                    .entry(uri.clone())
                    .or_insert_with(|| ResourceNode::from_iri(iri.as_str().to_string()));
                (uri, false)
            }
            Object::Triple(term) => {
                let uri = term.term_key();
                self.resources
                    .entry(uri.clone())
                    .or_insert_with(|| ResourceNode::from_iri(uri.clone()));
                (uri, false)
            }
            Object::BlankNode(bn) => {
                let id = format!("_:{}", bn.label());
                self.resources
                    .entry(id.clone())
                    .or_insert_with(|| ResourceNode::blank(bn.label().to_string()));
                (id, false)
            }
            Object::Literal(lit) => {
                // Store literal as a property on the subject node
                let prop_key = sanitize_identifier(triple.predicate.local_name());
                let prop_value = PropertyValue::new(
                    lit.value().to_string(),
                    lit.datatype().as_str().to_string(),
                    lit.language_tag().map(std::string::ToString::to_string),
                );
                if let Some(node) = self.resources.get_mut(&subject_uri) {
                    node.add_property(prop_key, prop_value);
                }
                // Also keep the literal in the literals collection for backwards compatibility
                self.literals.push(LiteralNode::new(
                    lit.value().to_string(),
                    lit.datatype().as_str().to_string(),
                    lit.language_tag().map(std::string::ToString::to_string),
                ));
                // Return early - no edge needed since it's stored as a property
                return;
            }
        };

        // Add edge (only for non-literal objects)
        let edge = Edge::new(
            triple.predicate.as_str().to_string(),
            triple.predicate.local_name().to_string(),
        );
        self.edges.push((subject_uri, object_id, edge, is_literal));
    }

    /// Get all resource nodes
    pub fn resources(&self) -> impl Iterator<Item = &ResourceNode> {
        self.resources.values()
    }

    /// Get all literal nodes
    pub fn literals(&self) -> impl Iterator<Item = &LiteralNode> {
        self.literals.iter()
    }

    /// Get all edges
    pub fn edges(&self) -> impl Iterator<Item = (&str, &str, &Edge, bool)> {
        self.edges
            .iter()
            .map(|(f, t, e, l)| (f.as_str(), t.as_str(), e, *l))
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use falkorsemantic_parser::rdf::Iri;

    fn test_iri(s: &str) -> Iri {
        Iri::new(s).unwrap()
    }

    #[test]
    fn test_cypher_resource_triple() {
        let gen = CypherGenerator::new();
        let triple = Triple::new(
            test_iri("http://example.org/Alice"),
            test_iri("http://example.org/knows"),
            test_iri("http://example.org/Bob"),
        );

        let statements = gen.generate_triple(&triple).unwrap();
        // Should return exactly one combined statement
        assert_eq!(statements.len(), 1);
        let stmt = &statements[0];
        // The combined statement should contain all three MERGE clauses
        assert!(stmt.contains("Alice"));
        assert!(stmt.contains("Bob"));
        assert!(stmt.contains("knows"));
        // Verify it contains multiple MERGE operations in one statement
        assert_eq!(stmt.matches("MERGE").count(), 3);
    }

    #[test]
    fn long_iris_are_found_by_their_key() {
        let statement = |length: usize| {
            let iri = Iri::new(format!("urn:{}", "x".repeat(length - 4))).unwrap();
            let triple = Triple::new(
                Subject::Iri(iri.clone()),
                Iri::new("urn:p").unwrap(),
                Object::Iri(iri),
            );
            let generator = CypherGenerator::new();
            [
                generator.generate_triple(&triple).unwrap().remove(0),
                generator.generate_batch(&[triple]).unwrap().remove(0),
            ]
        };
        for statement in statement(4096) {
            assert_eq!(statement.matches(":Resource {uri: 'urn:xx").count(), 2);
            assert!(!statement.contains(NODE_KEY));
        }
        for statement in statement(4097) {
            assert_eq!(
                statement
                    .matches(":Resource {__FalkorSemanticKey: '")
                    .count(),
                2
            );
            assert_eq!(statement.matches(".uri = 'urn:xx").count(), 2);
        }
    }

    #[test]
    fn test_cypher_literal_triple() {
        let gen = CypherGenerator::new();
        let triple = Triple::new(
            test_iri("http://example.org/Alice"),
            test_iri("http://example.org/name"),
            Literal::new("Alice"),
        );

        let statements = gen.generate_triple(&triple).unwrap();
        // Should return exactly one combined statement
        assert_eq!(statements.len(), 1);
        let stmt = &statements[0];
        assert!(stmt.contains("Alice"));
        assert!(stmt.contains("SET s.name = 'Alice'"));
        assert!(stmt.contains(
            "MERGE (o:Literal {__FalkorSemanticKey: '5df69502535e38cc255d6d473db9e77b02eefbe4'}) ON CREATE SET "
        ));
        assert!(stmt.contains(
            ", o.value = 'Alice', o.datatype = 'http://www.w3.org/2001/XMLSchema#string'"
        ));
        assert!(
            stmt.contains("ON CREATE SET o:__FalkorSemanticOwned, o.__FalkorSemanticOwned = true")
        );
        assert!(stmt.contains("predicate: 'http://example.org/name'"));
    }

    #[test]
    fn test_cypher_rdf_type() {
        let gen = CypherGenerator::new();
        let triple = Triple::new(
            test_iri("http://example.org/Alice"),
            test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
            test_iri("http://example.org/Person"),
        );

        let statements = gen.generate_triple(&triple).unwrap();
        assert!(statements.iter().any(|s| s.contains(":Person")));
    }

    #[test]
    fn test_ownership_and_statement_markers() {
        let subject = test_iri("http://example.org/Alice");
        let edge = Triple::new(
            subject.clone(),
            test_iri("http://example.org/knows"),
            test_iri("http://example.org/Bob"),
        );
        let literal = Triple::new(
            subject.clone(),
            test_iri("http://example.org/name"),
            Literal::new("false"),
        );
        let rdf_type = Triple::new(
            subject,
            test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
            test_iri("http://example.org/Person"),
        );
        let gen = CypherGenerator::new();
        let edge_query = &gen.generate_triple(&edge).unwrap()[0];
        assert!(edge_query
            .contains("ON CREATE SET s:__FalkorSemanticOwned, s.__FalkorSemanticOwned = true"));
        assert!(edge_query
            .contains("ON CREATE SET o:__FalkorSemanticOwned, o.__FalkorSemanticOwned = true"));
        assert!(gen.generate_triple(&literal).unwrap()[0].contains(":__FalkorSemanticProperties"));
        assert!(gen.generate_triple(&rdf_type).unwrap()[0].contains(":__FalkorSemanticTyped"));

        let batch = gen
            .generate_batch(&[edge.clone(), literal, rdf_type])
            .unwrap();
        assert!(batch
            .iter()
            .any(|s| s.contains(":__FalkorSemanticProperties")));
        assert!(batch.iter().any(|s| s.contains(":__FalkorSemanticTyped")));
        let create = CypherGenerator::with_create()
            .generate_triple(&edge)
            .unwrap();
        assert!(create[0].contains("SET s:__FalkorSemanticOwned, s.__FalkorSemanticOwned = true"));
        assert!(!create[0].contains("ON CREATE SET"));
    }

    #[test]
    fn test_blank_node_with_rdf_type() {
        use falkorsemantic_parser::rdf::BlankNode;

        let gen = CypherGenerator::new();
        let blank_node = BlankNode::new("b1");
        let triple = Triple {
            subject: Subject::BlankNode(blank_node),
            predicate: test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
            object: Object::Iri(test_iri("http://www.w3.org/2006/vcard/ns#Address")),
        };

        let statements = gen.generate_triple(&triple).unwrap();
        assert_eq!(statements.len(), 1);
        let stmt = &statements[0];

        // The blank node should use BlankNode as primary label for MERGE (to prevent duplicates)
        // and Address as an additional label via SET
        assert!(
            stmt.contains("MERGE (s:BlankNode"),
            "Statement should MERGE with BlankNode label to prevent duplicates. Statement: {}",
            stmt
        );

        assert!(
            stmt.contains("SET s:Address"),
            "Statement should SET Address as additional label. Statement: {}",
            stmt
        );

        // Blank nodes should still be identifiable as blank via the isBlank property
        assert!(
            stmt.contains("isBlank = true"),
            "Statement should mark node as blank. Statement: {}",
            stmt
        );
    }

    #[test]
    fn test_blank_node_batch_with_type() {
        use falkorsemantic_parser::rdf::BlankNode;

        let gen = CypherGenerator::new();
        let blank_node = BlankNode::new("b1");

        // Create multiple triples for the same blank node
        let triples = vec![
            // Type triple
            Triple {
                subject: Subject::BlankNode(blank_node.clone()),
                predicate: test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
                object: Object::Iri(test_iri("http://www.w3.org/2006/vcard/ns#Address")),
            },
            // Property triple
            Triple {
                subject: Subject::BlankNode(blank_node.clone()),
                predicate: test_iri("http://www.w3.org/2006/vcard/ns#street-address"),
                object: Object::Literal(Literal::new("123 Main St")),
            },
        ];

        let statements = gen.generate_batch(&triples).unwrap();
        assert_eq!(statements.len(), 1); // Should combine into one statement

        let stmt = &statements[0];
        println!("Batch statement: {}", stmt);

        // The blank node should use BlankNode as primary label for MERGE (to prevent duplicates)
        // and Address as an additional label via SET
        assert!(
            stmt.contains("MERGE (s:BlankNode"),
            "Batch statement should use BlankNode as primary label to prevent duplicates. Statement: {}",
            stmt
        );

        assert!(
            stmt.contains("s:Address"),
            "Batch statement should add Address as additional label. Statement: {}",
            stmt
        );

        // Should have the property (sanitized to use underscore)
        assert!(
            stmt.contains("street_address") || stmt.contains("street-address"),
            "Should contain property"
        );
        assert!(
            stmt.contains("123 Main St"),
            "Should contain property value"
        );

        // Should mark as blank
        assert!(stmt.contains("isBlank = true"), "Should mark as blank");
    }

    #[test]
    fn test_blank_node_with_multiple_types_deterministic() {
        use falkorsemantic_parser::rdf::BlankNode;

        let gen = CypherGenerator::new();
        let blank_node = BlankNode::new("b1");

        // Create triples with multiple types in different orders
        // The primary label should always be the alphabetically first one
        let triples = vec![
            // Type triple - ZebraType (should not be primary)
            Triple {
                subject: Subject::BlankNode(blank_node.clone()),
                predicate: test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
                object: Object::Iri(test_iri("http://example.org/ZebraType")),
            },
            // Type triple - AppleType (should be primary - alphabetically first)
            Triple {
                subject: Subject::BlankNode(blank_node.clone()),
                predicate: test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
                object: Object::Iri(test_iri("http://example.org/AppleType")),
            },
            // Type triple - MangoType (should be additional)
            Triple {
                subject: Subject::BlankNode(blank_node.clone()),
                predicate: test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
                object: Object::Iri(test_iri("http://example.org/MangoType")),
            },
        ];

        let statements = gen.generate_batch(&triples).unwrap();
        assert_eq!(statements.len(), 1);

        let stmt = &statements[0];
        println!("Multiple types statement: {}", stmt);

        // BlankNode should be the primary label for MERGE (to prevent duplicates)
        assert!(
            stmt.contains("MERGE (s:BlankNode"),
            "Should use BlankNode as primary label to prevent duplicates. Statement: {}",
            stmt
        );

        // All types should be added as additional labels (sorted alphabetically)
        assert!(
            stmt.contains("s:AppleType"),
            "Should add AppleType as additional label"
        );
        assert!(
            stmt.contains("s:MangoType"),
            "Should add MangoType as additional label"
        );
        assert!(
            stmt.contains("s:ZebraType"),
            "Should add ZebraType as additional label"
        );
    }

    #[test]
    fn test_blank_node_multiple_batches_no_duplicates() {
        use falkorsemantic_parser::rdf::BlankNode;

        let gen = CypherGenerator::new();
        let blank_node = BlankNode::new("b1");

        // Batch 1: Blank node with Address type
        let batch1 = vec![Triple {
            subject: Subject::BlankNode(blank_node.clone()),
            predicate: test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
            object: Object::Iri(test_iri("http://www.w3.org/2006/vcard/ns#Address")),
        }];

        // Batch 2: Same blank node with Location type
        let batch2 = vec![Triple {
            subject: Subject::BlankNode(blank_node.clone()),
            predicate: test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
            object: Object::Iri(test_iri("http://www.w3.org/2006/vcard/ns#Location")),
        }];

        let stmt1 = gen.generate_batch(&batch1).unwrap();
        let stmt2 = gen.generate_batch(&batch2).unwrap();

        println!("Batch 1 statement: {}", stmt1[0]);
        println!("Batch 2 statement: {}", stmt2[0]);

        // Both should use BlankNode as primary label, ensuring they MERGE to the same node
        assert!(
            stmt1[0].contains("MERGE (s:BlankNode {uri: '_:b1'})"),
            "Batch 1 should use BlankNode as primary label"
        );
        assert!(
            stmt2[0].contains("MERGE (s:BlankNode {uri: '_:b1'})"),
            "Batch 2 should use BlankNode as primary label"
        );

        // The labels should be added via SET
        assert!(
            stmt1[0].contains("s:Address"),
            "Batch 1 should add Address label"
        );
        assert!(
            stmt2[0].contains("s:Location"),
            "Batch 2 should add Location label"
        );
    }

    #[test]
    fn test_escape_cypher_string() {
        assert_eq!(escape_cypher_string("hello"), "hello");
        assert_eq!(escape_cypher_string("it's"), "it\\'s");
        assert_eq!(escape_cypher_string("line\nbreak"), "line\\nbreak");
    }

    #[test]
    fn test_graph_builder() {
        let mut builder = GraphBuilder::new();

        let triple = Triple::new(
            test_iri("http://example.org/Alice"),
            test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
            test_iri("http://example.org/Person"),
        );
        builder.add_triple(&triple);

        let resources: Vec<_> = builder.resources().collect();
        assert_eq!(resources.len(), 1);
        assert!(resources[0].labels.contains(&"Person".to_string()));
    }

    #[test]
    fn test_simple_collection_with_literals() {
        use falkorsemantic_parser::rdf::BlankNode;

        let gen = CypherGenerator::new();

        // Build a simple collection: alice favoriteCourses ("Databases" "AI" "DistributedSystems")
        // This generates:
        // alice favoriteCourses _:b1
        // _:b1 rdf:first "Databases"
        // _:b1 rdf:rest _:b2
        // _:b2 rdf:first "AI"
        // _:b2 rdf:rest _:b3
        // _:b3 rdf:first "DistributedSystems"
        // _:b3 rdf:rest rdf:nil

        let bn1 = BlankNode::new("b1");
        let bn2 = BlankNode::new("b2");
        let bn3 = BlankNode::new("b3");

        let triples = vec![
            Triple::new(
                test_iri("http://example.org/alice"),
                test_iri("http://example.org/favoriteCourses"),
                bn1.clone(),
            ),
            Triple::new(
                bn1.clone(),
                test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#first"),
                Literal::new("Databases"),
            ),
            Triple::new(
                bn1.clone(),
                test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#rest"),
                bn2.clone(),
            ),
            Triple::new(
                bn2.clone(),
                test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#first"),
                Literal::new("AI"),
            ),
            Triple::new(
                bn2.clone(),
                test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#rest"),
                bn3.clone(),
            ),
            Triple::new(
                bn3.clone(),
                test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#first"),
                Literal::new("DistributedSystems"),
            ),
            Triple::new(
                bn3.clone(),
                test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#rest"),
                test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#nil"),
            ),
        ];

        let statements = gen.generate_batch(&triples).unwrap();

        // One statement for alice with an array property, and one for each list node
        assert_eq!(statements.len(), 4);
        let stmt = &statements[0];

        // Check that it contains alice
        assert!(stmt.contains("alice"), "Statement should contain alice");

        // Check that it contains the favoriteCourses property
        assert!(
            stmt.contains("favoriteCourses"),
            "Statement should contain favoriteCourses"
        );

        // Check that it contains the expected course values in order,
        // without relying on an exact array string representation
        assert!(
            stmt.contains("Databases"),
            "Statement should contain value 'Databases': {}",
            stmt
        );
        assert!(
            stmt.contains("AI"),
            "Statement should contain value 'AI': {}",
            stmt
        );
        assert!(
            stmt.contains("DistributedSystems"),
            "Statement should contain value 'DistributedSystems': {}",
            stmt
        );

        let pos_db = stmt
            .find("Databases")
            .expect("Statement should contain value 'Databases'");
        let pos_ai = stmt
            .find("AI")
            .expect("Statement should contain value 'AI'");
        let pos_ds = stmt
            .find("DistributedSystems")
            .expect("Statement should contain value 'DistributedSystems'");
        assert!(
            pos_db < pos_ai && pos_ai < pos_ds,
            "Course values should appear in order: Databases, AI, DistributedSystems. Statement: {}",
            stmt
        );

        // The list itself is stored too, and its first statement owns the array.
        assert!(stmt.contains("rel0.__FalkorSemanticProperty = 'favoriteCourses'"));
        for node in &statements[1..] {
            assert!(node.contains("22-rdf-syntax-ns#first'"), "{node}");
            assert!(node.contains("22-rdf-syntax-ns#rest'"), "{node}");
        }
    }

    #[test]
    fn test_numeric_collection_elements_use_native_values() {
        let triples = falkorsemantic_parser::TurtleParser::new()
            .parse(
                "<urn:s> <urn:p> (010 09 .5 1.E+03 \
                 \"INF\"^^<http://www.w3.org/2001/XMLSchema#double> true 99999999999999999999) .",
            )
            .unwrap();
        let statements = CypherGenerator::new().generate_batch(&triples).unwrap();
        assert!(
            statements
                .concat()
                .contains("[10, 9, 0.5, 1000.0, 'INF', true, '99999999999999999999']"),
            "{statements:#?}"
        );
    }

    #[test]
    fn test_typed_collection_elements_follow_their_datatype() {
        let triples = falkorsemantic_parser::TurtleParser::new()
            .parse(
                "@prefix xsd: <http://www.w3.org/2001/XMLSchema#> . \
                 <urn:s> <urn:p> (\"1\"^^xsd:boolean \"5\"^^xsd:double \"7\"^^xsd:decimal \
                 \"x\"^^xsd:integer 42) .",
            )
            .unwrap();
        let statements = CypherGenerator::new().generate_batch(&triples).unwrap();
        assert!(
            statements.concat().contains("[true, 5.0, 7.0, 'x', 42]"),
            "{statements:#?}"
        );
    }

    #[test]
    fn test_plain_and_xsd_string_spellings_project_identically() {
        // "010" and "010"^^xsd:string are the same RDF term, so they must
        // produce the same native property and collection values.
        let project = |object: &str| {
            let triples = falkorsemantic_parser::TurtleParser::new()
                .parse(&format!(
                    "<https://example.org/s> <https://example.org/p> {object} ; \
                     <https://example.org/list> ({object}) ."
                ))
                .unwrap();
            let statements = CypherGenerator::new().generate_batch(&triples).unwrap();
            // The parser gives each document its own blank node labels.
            let label = statements[1].split('\'').nth(1).unwrap().to_string();
            statements.join("\n").replace(&label, "_:list")
        };
        assert_eq!(
            project("\"010\""),
            project("\"010\"^^<http://www.w3.org/2001/XMLSchema#string>")
        );

        let xsd = "http://www.w3.org/2001/XMLSchema#";
        for (object, value) in [
            ("\"010\"".to_string(), "'010'"),
            ("\"1.5\"".to_string(), "'1.5'"),
            ("\"true\"".to_string(), "'true'"),
            ("\"5\"@en".to_string(), "'5'"),
            (format!("\"010\"^^<{xsd}string>"), "'010'"),
            (format!("\"2020\"^^<{xsd}gYear>"), "'2020'"),
            ("\"7\"^^<urn:type>".to_string(), "'7'"),
            ("010".to_string(), "10"),
            ("1.5".to_string(), "1.5"),
            ("true".to_string(), "true"),
            (format!("\"010\"^^<{xsd}int>"), "10"),
            (format!("\"-3\"^^<{xsd}negativeInteger>"), "-3"),
            (format!("\"x\"^^<{xsd}long>"), "'x'"),
        ] {
            let cypher = project(&object);
            assert!(cypher.contains(&format!("SET s.p = {value},")), "{cypher}");
            assert!(
                cypher.contains(&format!("SET s.list = [{value}],")),
                "{cypher}"
            );
        }
    }

    #[test]
    fn test_simple_collection_with_iris() {
        use falkorsemantic_parser::rdf::BlankNode;

        let gen = CypherGenerator::new();

        // Build a collection with IRIs: alice knows (bob charlie david)
        let bn1 = BlankNode::new("b1");
        let bn2 = BlankNode::new("b2");
        let bn3 = BlankNode::new("b3");

        let triples = vec![
            Triple::new(
                test_iri("http://example.org/alice"),
                test_iri("http://example.org/knows"),
                bn1.clone(),
            ),
            Triple::new(
                bn1.clone(),
                test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#first"),
                test_iri("http://example.org/bob"),
            ),
            Triple::new(
                bn1.clone(),
                test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#rest"),
                bn2.clone(),
            ),
            Triple::new(
                bn2.clone(),
                test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#first"),
                test_iri("http://example.org/charlie"),
            ),
            Triple::new(
                bn2.clone(),
                test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#rest"),
                bn3.clone(),
            ),
            Triple::new(
                bn3.clone(),
                test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#first"),
                test_iri("http://example.org/david"),
            ),
            Triple::new(
                bn3.clone(),
                test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#rest"),
                test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#nil"),
            ),
        ];

        let statements = gen.generate_batch(&triples).unwrap();

        // One statement for alice with an array property, and one for each list node
        assert_eq!(statements.len(), 4);
        let stmt = &statements[0];

        // Check that knows is a property
        assert!(
            stmt.contains("knows"),
            "Statement should contain knows property"
        );

        // Check that all expected IRIs appear, in order, within an array-like context
        assert!(
            stmt.contains("http://example.org/bob"),
            "Statement should contain bob IRI: {}",
            stmt
        );
        assert!(
            stmt.contains("http://example.org/charlie"),
            "Statement should contain charlie IRI: {}",
            stmt
        );
        assert!(
            stmt.contains("http://example.org/david"),
            "Statement should contain david IRI: {}",
            stmt
        );

        // Ensure the IRIs appear in the correct order
        let bob_pos = stmt
            .find("http://example.org/bob")
            .expect("bob IRI not found");
        let charlie_pos = stmt
            .find("http://example.org/charlie")
            .expect("charlie IRI not found");
        let david_pos = stmt
            .find("http://example.org/david")
            .expect("david IRI not found");
        assert!(
            bob_pos < charlie_pos && charlie_pos < david_pos,
            "IRIs should appear in order [bob, charlie, david]: {}",
            stmt
        );
    }

    #[test]
    fn test_empty_collection() {
        let gen = CypherGenerator::new();

        // Empty collection: alice favoriteCourses ()
        // This generates: alice favoriteCourses rdf:nil
        let triples = vec![Triple::new(
            test_iri("http://example.org/alice"),
            test_iri("http://example.org/favoriteCourses"),
            test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#nil"),
        )];

        let statements = gen.generate_batch(&triples).unwrap();

        // Empty collections are handled as regular relationships (not arrays)
        // since they point directly to rdf:nil without any blank nodes
        // This creates alice node and rdf:nil node with a relationship
        assert!(
            statements.len() >= 1,
            "Should generate at least one statement"
        );

        // Check that alice is created
        let combined = statements.join("\n");
        assert!(
            combined.contains("alice") || combined.contains("example.org/alice"),
            "Should contain alice: {}",
            combined
        );
    }

    #[test]
    fn test_nested_collection_not_converted() {
        use falkorsemantic_parser::rdf::BlankNode;

        let gen = CypherGenerator::new();

        // Nested collection (not simple): alice data (_:nested)
        // _:b1 rdf:first _:nested (this is a blank node, not a literal/IRI)
        // _:b1 rdf:rest rdf:nil

        let bn1 = BlankNode::new("b1");
        let bn_nested = BlankNode::new("nested");

        let triples = vec![
            Triple::new(
                test_iri("http://example.org/alice"),
                test_iri("http://example.org/data"),
                bn1.clone(),
            ),
            Triple::new(
                bn1.clone(),
                test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#first"),
                bn_nested.clone(),
            ),
            Triple::new(
                bn1.clone(),
                test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#rest"),
                test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#nil"),
            ),
        ];

        let statements = gen.generate_batch(&triples).unwrap();

        // Should NOT convert to array since it contains a blank node
        // Should create multiple statements for the collection structure
        assert!(
            statements.len() > 1,
            "Nested collections should not be converted to arrays"
        );

        // The output should contain blank node references
        let combined = statements.join("\n");
        assert!(
            combined.contains("BlankNode") || combined.contains("_:"),
            "Should preserve blank node structure for nested collections"
        );
    }

    #[test]
    fn test_cyclic_collection_is_kept_as_triples() {
        use falkorsemantic_parser::rdf::{BlankNode, Literal};

        let gen = CypherGenerator::new();
        let (a, b) = (BlankNode::new("a"), BlankNode::new("b"));
        let first = || test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#first");
        let rest = || test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#rest");
        // _:a -> _:b -> _:a never reaches rdf:nil.
        let triples = vec![
            Triple::new(
                test_iri("http://example.org/s"),
                test_iri("http://example.org/items"),
                a.clone(),
            ),
            Triple::new(a.clone(), first(), Literal::new("x")),
            Triple::new(a.clone(), rest(), b.clone()),
            Triple::new(b.clone(), first(), Literal::new("y")),
            Triple::new(b, rest(), a),
        ];

        let statements = gen.generate_batch(&triples).unwrap();
        let combined = statements.join("\n");
        assert!(!combined.contains("s.items ="), "{combined}");
        assert_eq!(statements.len(), 3, "{combined}");
        let edges = |predicate: &str| {
            combined
                .matches(&format!("predicate: '{predicate}'"))
                .count()
        };
        let rdf = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
        assert_eq!(edges(&format!("{rdf}first")), 2, "{combined}");
        assert_eq!(edges(&format!("{rdf}rest")), 2, "{combined}");
        assert_eq!(edges("http://example.org/items"), 1, "{combined}");
    }

    /// Lists the mapper must keep as triples: an array would drop a reference, replace another
    /// array, or overwrite a property the mapper owns.
    #[test]
    fn test_collections_that_cannot_be_one_array_are_kept_as_triples() {
        use falkorsemantic_parser::rdf::{BlankNode, Literal};

        let gen = CypherGenerator::new();
        let rdf = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
        let list = |node: &BlankNode, value: &str| {
            vec![
                Triple::new(
                    node.clone(),
                    test_iri(&format!("{rdf}first")),
                    Literal::new(value),
                ),
                Triple::new(
                    node.clone(),
                    test_iri(&format!("{rdf}rest")),
                    test_iri(&format!("{rdf}nil")),
                ),
            ]
        };
        let refer = |subject: &str, predicate: &str, node: &BlankNode| {
            Triple::new(test_iri(subject), test_iri(predicate), node.clone())
        };
        let (h, k) = (BlankNode::new("h"), BlankNode::new("k"));
        let chain = |node: &BlankNode, value: &str, next: &BlankNode| {
            vec![
                Triple::new(
                    node.clone(),
                    test_iri(&format!("{rdf}first")),
                    Literal::new(value),
                ),
                Triple::new(node.clone(), test_iri(&format!("{rdf}rest")), next.clone()),
            ]
        };
        let cases = [
            (
                "shared head",
                [
                    vec![
                        refer("urn:s", "http://e.org/p", &h),
                        refer("urn:s", "http://e.org/q", &h),
                    ],
                    list(&h, "x"),
                ]
                .concat(),
                ["http://e.org/p", "http://e.org/q"].as_slice(),
            ),
            (
                "same subject and property",
                [
                    vec![
                        refer("urn:s", "http://a.org/p", &h),
                        refer("urn:s", "http://b.org#p", &k),
                    ],
                    list(&h, "x"),
                    list(&k, "y"),
                ]
                .concat(),
                ["http://a.org/p", "http://b.org#p"].as_slice(),
            ),
            // The tail _:k is also referenced on its own, so neither list owns it.
            (
                "independently referenced interior node",
                [
                    vec![
                        refer("urn:s", "http://e.org/p", &h),
                        refer("urn:t", "http://e.org/q", &k),
                    ],
                    chain(&h, "x", &k),
                    list(&k, "y"),
                ]
                .concat(),
                ["http://e.org/p", "http://e.org/q"].as_slice(),
            ),
            // _:k's rest is the shared head _:h, which an accepted chain must not consume.
            (
                "chain into a shared head",
                [
                    vec![
                        refer("urn:s", "http://e.org/p", &h),
                        refer("urn:s", "http://e.org/q", &h),
                        refer("urn:t", "http://e.org/r", &k),
                    ],
                    list(&h, "x"),
                    chain(&k, "y", &h),
                ]
                .concat(),
                ["http://e.org/p", "http://e.org/q", "http://e.org/r"].as_slice(),
            ),
            // The annotated list is not projectable, but it still competes for s.p.
            (
                "same property as an annotated list",
                [
                    vec![
                        refer("urn:s", "http://e.org/p", &h),
                        refer("urn:s", "http://e.org/p", &k),
                        Triple::new(k.clone(), test_iri("http://e.org/label"), Literal::new("l")),
                    ],
                    list(&h, "x"),
                    list(&k, "y"),
                ]
                .concat(),
                ["http://e.org/p", "http://e.org/label"].as_slice(),
            ),
            (
                "annotated list node",
                [
                    vec![
                        refer("urn:s", "http://e.org/p", &h),
                        Triple::new(h.clone(), test_iri("http://e.org/label"), Literal::new("l")),
                    ],
                    list(&h, "x"),
                ]
                .concat(),
                ["http://e.org/p", "http://e.org/label"].as_slice(),
            ),
            (
                "literal on the same property",
                [
                    vec![
                        refer("urn:s", "http://e.org/p", &h),
                        Triple::new(
                            test_iri("urn:s"),
                            test_iri("http://e.org/p"),
                            Literal::new("l"),
                        ),
                    ],
                    list(&h, "x"),
                ]
                .concat(),
                ["http://e.org/p"].as_slice(),
            ),
            (
                "rdf:first literal on the same property",
                [
                    vec![
                        refer("urn:s", "http://e.org/first", &h),
                        Triple::new(
                            test_iri("urn:s"),
                            test_iri(&format!("{rdf}first")),
                            Literal::new("l"),
                        ),
                    ],
                    list(&h, "x"),
                ]
                .concat(),
                ["http://e.org/first"].as_slice(),
            ),
            (
                "reserved property",
                [vec![refer("urn:s", "http://e.org/uri", &h)], list(&h, "x")].concat(),
                ["http://e.org/uri"].as_slice(),
            ),
        ];
        for (name, triples, predicates) in cases {
            let combined = gen.generate_batch(&triples).unwrap().join("\n");
            assert!(!combined.contains(" = ['"), "{name}: {combined}");
            for predicate in predicates {
                assert!(
                    combined.contains(&format!("predicate: '{predicate}'")),
                    "{name}: {predicate} missing in {combined}"
                );
            }
            assert!(
                combined.contains(&format!("predicate: '{rdf}first'")),
                "{name}: {combined}"
            );
        }

        // A single reference on an ordinary property is still projected, also when statements
        // are repeated.
        let single = [
            vec![refer("urn:s", "http://e.org/items", &h)],
            list(&h, "x"),
        ]
        .concat();
        let repeated = [single.clone(), single.clone()].concat();

        // A node used outside the batch keeps the list as triples.
        let keep = HashSet::from(["_:h".to_string()]);
        let combined = gen
            .generate_writes(&single, &keep, &[])
            .unwrap()
            .statements
            .join("\n");
        assert!(!combined.contains(" = ['"), "{combined}");
        assert!(
            combined.contains("predicate: 'http://e.org/items'"),
            "{combined}"
        );

        for triples in [single, repeated] {
            let combined = gen.generate_batch(&triples).unwrap().join("\n");
            assert!(combined.contains("SET s.items = ['x']"), "{combined}");
            assert!(
                combined.contains("predicate: 'http://e.org/items'"),
                "{combined}"
            );
            assert!(combined.contains(&format!("{rdf}first")), "{combined}");
        }
    }

    #[test]
    fn test_cypher_date_literal() {
        use falkorsemantic_parser::rdf::xsd;

        let gen = CypherGenerator::new();
        let triple = Triple::new(
            test_iri("http://example.org/university"),
            test_iri("http://example.org/established"),
            Literal::with_datatype("1995-10-01", xsd::date()),
        );

        let statements = gen.generate_triple(&triple).unwrap();
        assert_eq!(statements.len(), 1);
        let stmt = &statements[0];
        // Should use date() function for xsd:date type
        assert!(
            stmt.contains("SET s.established = date('1995-10-01')"),
            "Statement should contain date() function, got: {}",
            stmt
        );
    }

    #[test]
    fn test_cypher_integer_literal() {
        use falkorsemantic_parser::rdf::xsd;

        let gen = CypherGenerator::new();
        let triple = Triple::new(
            test_iri("http://example.org/university"),
            test_iri("http://example.org/ranking"),
            Literal::with_datatype("42", xsd::integer()),
        );

        let statements = gen.generate_triple(&triple).unwrap();
        assert_eq!(statements.len(), 1);
        let stmt = &statements[0];
        // Integer should be unquoted
        assert!(
            stmt.contains("SET s.ranking = 42"),
            "Statement should contain unquoted integer, got: {}",
            stmt
        );
    }

    #[test]
    fn test_cypher_batch_with_date() {
        use falkorsemantic_parser::rdf::xsd;

        let gen = CypherGenerator::new();

        // Example from the issue: university with establishment date
        let triples = vec![
            // ex:university a foaf:Organization
            Triple::new(
                test_iri("http://example.org/university"),
                test_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
                test_iri("http://xmlns.com/foaf/0.1/Organization"),
            ),
            // ex:university foaf:name "Tech University"
            Triple::new(
                test_iri("http://example.org/university"),
                test_iri("http://xmlns.com/foaf/0.1/name"),
                Literal::new("Tech University"),
            ),
            // ex:university ex:established "1995-10-01"^^xsd:date
            Triple::new(
                test_iri("http://example.org/university"),
                test_iri("http://example.org/established"),
                Literal::with_datatype("1995-10-01", xsd::date()),
            ),
            // ex:university ex:ranking "42"^^xsd:int
            Triple::new(
                test_iri("http://example.org/university"),
                test_iri("http://example.org/ranking"),
                Literal::with_datatype("42", xsd::integer()),
            ),
        ];

        let statements = gen.generate_batch(&triples).unwrap();
        assert_eq!(
            statements.len(),
            1,
            "Should generate one statement for the subject"
        );

        let stmt = &statements[0];

        // Verify it contains the Organization label
        assert!(
            stmt.contains(":Organization"),
            "Should have Organization label"
        );

        // Verify date is stored with date() function
        assert!(
            stmt.contains("date('1995-10-01')"),
            "Date should use date() function, got: {}",
            stmt
        );

        assert!(
            stmt.contains("s.ranking = 42"),
            "Integer property should not be quoted, got: {}",
            stmt
        );

        // Verify string is quoted
        assert!(
            stmt.contains("'Tech University'"),
            "String should be quoted, got: {}",
            stmt
        );
    }

    #[test]
    fn test_invalid_xsd_date_as_string() {
        use falkorsemantic_parser::rdf::xsd;

        let gen = CypherGenerator::new();

        // Test case: literal with xsd:date datatype but invalid date value
        // Should be treated as string, not as unquoted integer
        let triple = Triple::new(
            test_iri("http://example.org/entity"),
            test_iri("http://example.org/prop"),
            Literal::with_datatype("42", xsd::date()),
        );

        let statements = gen.generate_triple(&triple).unwrap();
        assert_eq!(statements.len(), 1);
        let stmt = &statements[0];

        // Should be quoted as string since xsd:date datatype contract must be maintained
        assert!(
            stmt.contains("SET s.prop = '42'"),
            "Invalid xsd:date should be quoted as string, got: {}",
            stmt
        );
        // Should NOT be unquoted integer
        assert!(
            !stmt.contains("SET s.prop = 42"),
            "Invalid xsd:date should not be treated as integer, got: {}",
            stmt
        );
    }

    fn edge(subject: &str, object: &str) -> Triple {
        Triple::new(
            test_iri(&format!("http://example.org/{subject}")),
            test_iri("http://example.org/knows"),
            test_iri(&format!("http://example.org/{object}")),
        )
    }

    #[test]
    fn test_compose_atomic_refuses_oversized_query() {
        let gen = CypherGenerator::new();
        let at_limit = vec!["RETURN 1"; MAX_ATOMIC_QUERY_LINES].join("\n");
        assert!(gen.compose_atomic(std::slice::from_ref(&at_limit)).is_ok());

        let error = gen
            .compose_atomic(&[format!("{at_limit}\nRETURN 1")])
            .unwrap_err();
        assert!(matches!(
            error,
            MapperError::AtomicTooLarge {
                lines: 601,
                limit: 600
            }
        ));
    }

    #[test]
    fn test_line_breaks_in_values_do_not_add_query_lines() {
        let gen = CypherGenerator::new();
        let lines = |value: &str| {
            let triples = [
                Triple::new(
                    test_iri("http://example.org/a"),
                    test_iri("http://example.org/note"),
                    Literal::new(value),
                ),
                Triple::new(
                    test_iri("http://example.org/a"),
                    test_iri("http://example.org/knows"),
                    Iri::new_unchecked(format!("http://example.org/{value}")),
                ),
            ];
            gen.generate_batch(&triples).unwrap()[0].lines().count()
        };
        assert_eq!(lines("one\ntwo\r\nthree"), lines("one"));
    }

    #[test]
    fn test_batch_keeps_a_subject_in_one_create_statement() {
        let mut triples: Vec<_> = (0..150).map(|i| edge("a", &format!("o{i}x"))).collect();
        triples.push(edge("b", "a"));

        let mut configured = CypherGenerator::new();
        configured.set_use_merge(false);
        for generator in [CypherGenerator::with_create(), configured] {
            let statements = generator.generate_batch(&triples).unwrap();
            assert_eq!(statements.len(), 2);
            assert_eq!(statements[0].matches("CREATE (s:").count(), 1);
            assert_eq!(statements[0].matches("{predicate: ").count(), 150);
            assert_eq!(statements[1].matches("{predicate: ").count(), 1);
        }
    }

    #[test]
    fn test_batch_rejects_an_oversized_subject() {
        let triples: Vec<_> = (0..600).map(|i| edge("a", &format!("o{i}"))).collect();
        assert!(matches!(
            CypherGenerator::new().generate_batch(&triples),
            Err(MapperError::SubjectTooLarge { .. })
        ));
        let split = CypherGenerator::new().with_max_subject_triples(200);
        assert_eq!(split.generate_batch(&triples).unwrap().len(), 3);
        assert_eq!(split.generate_batch(&triples[..201]).unwrap().len(), 2);
        assert_eq!(split.generate_batch(&triples[..200]).unwrap().len(), 1);
    }
}
