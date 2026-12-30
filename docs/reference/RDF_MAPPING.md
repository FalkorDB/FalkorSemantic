# RDF to Property Graph Mapping

FalkorSemantic bridges the RDF/SPARQL world with FalkorDB's property graph model. This document explains how RDF concepts are mapped to property graph structures.

## Overview

| RDF Concept | Property Graph Mapping |
|-------------|------------------------|
| Subject (IRI) | Node with `:Resource` label |
| Subject (Blank Node) | Node with `:BlankNode` label |
| Predicate (IRI-to-IRI) | Edge with local name as label and full IRI in `predicate` property |
| Object (IRI) | Node with `:Resource` label |
| Object (Literal) | Predicate edge to a literal node, with a property projected onto the subject |
| rdf:type | Edge to the class resource, with a label projected onto the subject |
| Named Graph statement | `rdf:named` relationship with `predicate` and `graph` properties, in the same graph key. Results of `RDF.INFER … INTO` also have `inferred: true` |

In labels, relationship types and property names, characters other than ASCII letters, digits and `_`
become `_`. FalkorDB accepts at most 512 bytes for them. A longer name keeps its first 495 bytes,
followed by `_` and a hash of the whole local name with 16 digits.

## Detailed Mappings

### IRIs (Resources)

IRIs become nodes with the `:Resource` label and a `uri` property:

**RDF (N-Triples):**
```
<http://example.org/alice> <http://xmlns.com/foaf/0.1/knows> <http://example.org/bob> .
```

**Cypher:**
```cypher
MERGE (s:Resource {uri: 'http://example.org/alice'})
MERGE (o:Resource {uri: 'http://example.org/bob'})
MERGE (s)-[:knows{predicate: 'http://xmlns.com/foaf/0.1/knows'}]->(o)
```

### Blank Nodes

Blank nodes become nodes with the `:BlankNode` label:

**RDF (Turtle):**
```turtle
_:person1 foaf:name "Unknown Person" .
```

**Cypher:**
```cypher
MERGE (s:BlankNode {uri: '_:person1'}) SET s.isBlank = true
SET s.name = 'Unknown Person'
```

### Literals as Properties

Literals are stored as properties on the subject node and as predicate edges to
`:Literal` nodes for SPARQL queries. Literal nodes retain the lexical value,
datatype, and optional language tag.
Language tags are stored in lowercase. Deleting a literal matches its lexical
value, datatype, and language tag, so deleting `"42"` does not delete the
integer `42`.

**RDF (Turtle):**
```turtle
ex:alice foaf:name "Alice" ;
         foaf:age 30 .
```

**Cypher:**
```cypher
MERGE (alice:Resource {uri: 'http://example.org/alice'})
SET alice.name = 'Alice'
SET alice.age = 30
MERGE (name:Literal {__FalkorSemanticKey: '5df69502535e...'})
  ON CREATE SET name.value = 'Alice', name.datatype = 'http://www.w3.org/2001/XMLSchema#string'
MERGE (alice)-[:name {predicate: 'http://xmlns.com/foaf/0.1/name'}]->(name)
MERGE (age:Literal {__FalkorSemanticKey: '...'})
  ON CREATE SET age.value = '30', age.datatype = 'http://www.w3.org/2001/XMLSchema#integer'
MERGE (alice)-[:age {predicate: 'http://xmlns.com/foaf/0.1/age'}]->(age)
```

This approach:
- Enables efficient property lookups
- Preserves datatype information via Cypher types

The key is a hash of the value, datatype and language. Imports use it to find a literal of any length
with an [index](#indexes).

The datatype decides the type of the property, for single values and for the elements of
a collection:

| RDF datatype | Property |
|--------------|----------|
| `xsd:integer` and the types derived from it, such as `xsd:int` and `xsd:long` | Integer |
| `xsd:decimal`, `xsd:double`, `xsd:float` | Float |
| `xsd:boolean` | Boolean |
| `xsd:date` | Date (a string in a collection) |
| All others, including plain, `xsd:string` and language-tagged literals | String |

A value that the Cypher type cannot hold, such as an integer over 64 bits, is a string.
Version 0.1.0 stored strings that look like numbers or booleans, such as `"010"`, as the
integer `10`. Import the data into a fresh graph to change existing properties. SPARQL
results are the same in both cases.

Graphs inserted before literal edges were introduced must be re-inserted from
the original RDF data to make those literals queryable via SPARQL. The old
properties alone do not retain the full predicate IRI or literal metadata.
The statements of an RDF collection are stored like all others, one node for each
element. In the default graph, a simple collection is also projected as an array
property of its subject, for Cypher users. This needs a list that only one statement
refers to, whose nodes are each referred to once and have no statements besides
`rdf:first` and `rdf:rest`, and whose property is not `uri`, `isBlank` or
`__FalkorSemantic*`. No other list or literal in the same batch may set that property of
the same subject, and none of its nodes may be used in a named graph (or, for TriG bulk
imports, in another batch). Repeated identical statements count once. `RDF.DELETE`
removes the array when it deletes the statement that refers to the list, or any
`rdf:first` or `rdf:rest` statement of the list.
Graphs that were imported by version 0.1.0 have only the array: import the collections
again to query them with SPARQL.
The subject property reflects the last inserted value. If `RDF.DELETE`
removes that value, the property falls back to a surviving projected value
or is removed if none remains. Use SPARQL for the complete set of values.
Older graphs must be imported into a fresh graph to rebuild the projection
metadata needed for these updates.

Turtle numeric shorthand such as `01`, `+0.250`, or `1.E+03` is stored with its
original spelling as the RDF lexical form. Older module versions stored the
normalized value (`1`, `0.25`, `1000.0`) instead, so replaying the same Turtle
into a graph written by an older version adds a second, distinct literal term
rather than matching the existing one. Likewise, older versions kept the
backslash of escaped Turtle local names in the expanded IRI (`ex:a\_b` became
`…a\_b`); the escape is now decoded (`…a_b`), so a replay creates a second
resource instead of reusing the old one. Rebuild affected graphs from the
authoritative source into a fresh graph, as described in
[Rebuilding older graphs](#rebuilding-older-graphs), and verify lookups by IRI
before switching.

### Typed Literals

Datatype information is used for Cypher value types:

| XSD Type | Cypher Value Type |
|----------|-------------------|
| `xsd:string` | String |
| `xsd:integer` | Integer (unquoted); String if outside the signed 64-bit range |
| `xsd:decimal` | Float (unquoted) |
| `xsd:float` | Float (unquoted) |
| `xsd:double` | Float (unquoted) |
| `xsd:boolean` | Boolean (unquoted) |
| `xsd:dateTime` | String (ISO 8601) |
| `xsd:date` | Date (using `date()` function) |

**RDF:**
```turtle
ex:product ex:price "29.99"^^xsd:decimal ;
           ex:inStock "true"^^xsd:boolean ;
           ex:quantity "100"^^xsd:integer .
ex:university ex:established "1995-10-01"^^xsd:date .
```

**Cypher:**
```cypher
MERGE (p:Resource {uri: 'http://example.org/product'})
SET p.price = 29.99
SET p.inStock = true
SET p.quantity = 100
MERGE (uni:Resource {uri: 'http://example.org/university'})
SET uni.established = date('1995-10-01')
```

### Language-Tagged Literals

Each value is a literal node with its language, and SPARQL returns all of them. The property of the
subject has no language and holds the last value.

**RDF:**
```turtle
ex:paris rdfs:label "Paris"@en ;
         rdfs:label "パリ"@ja .
```

**Cypher:**
```cypher
MERGE (paris:Resource {uri: 'http://example.org/paris'})
MERGE (en:Literal {value: 'Paris', datatype: 'http://www.w3.org/1999/02/22-rdf-syntax-ns#langString', language: 'en'})
MERGE (paris)-[:label {predicate: 'http://www.w3.org/2000/01/rdf-schema#label'}]->(en)
MERGE (ja:Literal {value: 'パリ', datatype: 'http://www.w3.org/1999/02/22-rdf-syntax-ns#langString', language: 'ja'})
MERGE (paris)-[:label {predicate: 'http://www.w3.org/2000/01/rdf-schema#label'}]->(ja)
SET paris.label = 'パリ'
```

#### Base direction

A text of RDF 1.2 can have a base direction, as in `"مرحبا"@ar--rtl`. Its datatype is
`rdf:dirLangString`, and its node has the direction in the property `language`, written as in Turtle:
`ar--rtl`. So a text with a direction, one with another direction and one without are different
literals. Your own Cypher queries can get the language alone with `split(n.language, '--')[0]`.

### rdf:type Mapping

An `rdf:type` statement with an IRI object creates an edge to the class
resource and projects the class's local name as a label on the subject:

**RDF:**
```turtle
ex:alice a foaf:Person ;
         a ex:Employee .
```

**Cypher:**
```cypher
MERGE (alice:Resource {uri: 'http://example.org/alice'})
MERGE (person:Resource {uri: 'http://xmlns.com/foaf/0.1/Person'})
MERGE (employee:Resource {uri: 'http://example.org/Employee'})
MERGE (alice)-[:type {predicate: 'http://www.w3.org/1999/02/22-rdf-syntax-ns#type'}]->(person)
MERGE (alice)-[:type {predicate: 'http://www.w3.org/1999/02/22-rdf-syntax-ns#type'}]->(employee)
SET alice:Person:Employee
```

Deletion matches the full class IRI. If multiple class IRIs project to the same
label, the label remains until the last of those statements is deleted. Re-import
legacy RDF into a fresh graph; old labels do not identify their class IRIs.

### Rebuilding older graphs

Treat projected property keys and labels on RDF subjects as RDF-managed.
Use distinct keys or labels for application data: `RDF.DELETE` cannot
distinguish an independently written label or identical value from an RDF projection.

Keep the old graph intact and import the authoritative RDF from the beginning
into a fresh graph. If a bulk import reports errors, replay the full import
into a fresh graph when rebuilding. Older module versions could advance
`last_successful_line` past failed input, and retrying in the same graph may
leave partial results from prior attempts. Check import counts and representative
SPARQL and Cypher results before switching to the new graph.

Do not write to the rebuilt graph with a module version that predates
projection-aware deletion. Version 0.1.0 and older also leave the array of a
collection when they delete a part of its list, in every graph that has collections
from a later version. If rolling back, switch back to the old graph or
restore from a known-good snapshot rather than running the older module against
the rebuilt graph.

### Multi-Valued Properties

RDF allows multiple values for the same predicate. Each literal is a node, and the property of the
subject holds the last one. IRIs and blank nodes are nodes too, and do not change the property.

**RDF:**
```turtle
ex:alice foaf:interest "Reading" ;
         foaf:interest "Hiking" .
```

**Cypher:**
```cypher
MERGE (alice:Resource {uri: 'http://example.org/alice'})
MERGE (reading:Literal {value: 'Reading', datatype: 'http://www.w3.org/2001/XMLSchema#string'})
MERGE (alice)-[:interest {predicate: 'http://xmlns.com/foaf/0.1/interest'}]->(reading)
MERGE (hiking:Literal {value: 'Hiking', datatype: 'http://www.w3.org/2001/XMLSchema#string'})
MERGE (alice)-[:interest {predicate: 'http://xmlns.com/foaf/0.1/interest'}]->(hiking)
SET alice.interest = 'Hiking'
```

To read all values with Cypher, follow the edges:

```cypher
MATCH (:Resource {uri: 'http://example.org/alice'})
      -[:interest {predicate: 'http://xmlns.com/foaf/0.1/interest'}]->(i:Literal)
RETURN i.value
```

### Relationship Properties

When a predicate connects two resources, it becomes an edge:

**RDF:**
```turtle
ex:alice foaf:knows ex:bob .
ex:bob foaf:knows ex:charlie .
```

**Cypher:**
```cypher
MERGE (alice:Resource {uri: 'http://example.org/alice'})
MERGE (bob:Resource {uri: 'http://example.org/bob'})
MERGE (charlie:Resource {uri: 'http://example.org/charlie'})
CREATE (alice)-[:knows]->(bob)
CREATE (bob)-[:knows]->(charlie)
```

### Reified Statements

RDF reification (statements about statements) needs no special mapping. The `rdf:Statement` is a node
like others, with edges to the subject, predicate and object of the statement:

**RDF:**
```turtle
ex:statement1 a rdf:Statement ;
    rdf:subject ex:alice ;
    rdf:predicate ex:says ;
    rdf:object "Hello" ;
    ex:source ex:twitter .
```

**Cypher:**
```cypher
MERGE (stmt:Resource {uri: 'http://example.org/statement1'})
MERGE (alice:Resource {uri: 'http://example.org/alice'})
MERGE (says:Resource {uri: 'http://example.org/says'})
MERGE (twitter:Resource {uri: 'http://example.org/twitter'})
MERGE (hello:Literal {value: 'Hello', datatype: 'http://www.w3.org/2001/XMLSchema#string'})
MERGE (stmt)-[:subject {predicate: 'http://www.w3.org/1999/02/22-rdf-syntax-ns#subject'}]->(alice)
MERGE (stmt)-[:predicate {predicate: 'http://www.w3.org/1999/02/22-rdf-syntax-ns#predicate'}]->(says)
MERGE (stmt)-[:object {predicate: 'http://www.w3.org/1999/02/22-rdf-syntax-ns#object'}]->(hello)
MERGE (stmt)-[:source {predicate: 'http://example.org/source'}]->(twitter)
SET stmt:Statement, stmt.object = 'Hello'
```

The edge for the `rdf:type` statement is left out here. Describing a statement does not state it:
`ex:alice ex:says "Hello"` is only in the graph if it was imported too. An edge from `ex:alice` with
properties could not express that, and such a property could not refer to the node of a source.

### Triple Terms

A triple term of [RDF 1.2](https://www.w3.org/TR/rdf12-concepts/#section-triple-terms) (RDF-star) is
a statement as the object of another one. It is stored as one `Resource` node with its text as the
`uri`:

**RDF:**
```turtle
ex:alice ex:age 42 {| ex:source ex:census |} .
```

This is short for these statements:

```turtle
ex:alice ex:age 42 .
_:r rdf:reifies <<( ex:alice ex:age 42 )>> ;
    ex:source ex:census .
```

**Cypher for the statement with the triple term:**
```cypher
MERGE (r:BlankNode {uri: '_:r'}) SET r.isBlank = true
MERGE (term:Resource {uri: '<<( <http://example.org/alice> <http://example.org/age> "42"^^<http://www.w3.org/2001/XMLSchema#integer> )>>'}) SET term.isBlank = false
MERGE (r)-[:reifies {predicate: 'http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies'}]->(term)
```

The text is like N-Triples, but without escapes. A literal has its language tag in lowercase,
or otherwise its datatype, also `xsd:string`. The node has no edges to its parts. A pattern with a variable, such as
`?r rdf:reifies <<( ?person ex:age ?age )>>`, reads the parts from the text of each `rdf:reifies`
object, so it is slower than one with a complete term, which finds its node.

## SPARQL to Cypher Translation

The Cypher in this section is simplified. The real queries also return the kind, datatype and language of
each term. Patterns read the relationships, not the properties of the subject, because a property
has only one of the values.

### Basic Triple Pattern

**SPARQL:**
```sparql
SELECT ?name
WHERE {
  ?person foaf:name ?name .
}
```

**Cypher:**
```cypher
MATCH (person)-[:name {predicate: 'http://xmlns.com/foaf/0.1/name'}]->(name)
RETURN name
```

A pattern whose object is an IRI, such as `?person foaf:knows ?friend`, looks the same.

### OPTIONAL Pattern

**SPARQL:**
```sparql
SELECT ?name ?email
WHERE {
  ?person foaf:name ?name .
  OPTIONAL { ?person foaf:mbox ?email }
}
```

**Cypher:**
```cypher
MATCH (person)-[:name {predicate: 'http://xmlns.com/foaf/0.1/name'}]->(name)
OPTIONAL MATCH (person)-[:mbox {predicate: 'http://xmlns.com/foaf/0.1/mbox'}]->(email)
RETURN name, email
```

### FILTER Pattern

**SPARQL:**
```sparql
SELECT ?name ?age
WHERE {
  ?person foaf:name ?name ;
          foaf:age ?age .
  FILTER (?age >= 18)
}
```

**Cypher:**
```cypher
MATCH (person)-[:name {predicate: 'http://xmlns.com/foaf/0.1/name'}]->(name),
      (person)-[:age {predicate: 'http://xmlns.com/foaf/0.1/age'}]->(age)
WHERE toInteger(age.value) >= 18
RETURN name, age
```

Literals are stored as text. The real condition also checks the datatype and that the text is valid for it.

### UNION Pattern

**SPARQL:**
```sparql
SELECT ?name
WHERE {
  { ?person foaf:name ?name }
  UNION
  { ?person rdfs:label ?name }
}
```

**Cypher:**
```cypher
MATCH (person)-[:name {predicate: 'http://xmlns.com/foaf/0.1/name'}]->(name)
RETURN name
UNION ALL
MATCH (person)-[:label {predicate: 'http://www.w3.org/2000/01/rdf-schema#label'}]->(name)
RETURN name
```

### Property Path Translation

| SPARQL Path | Translation |
|-------------|-------------|
| `foaf:knows/foaf:name` | Two statements that share a node |
| `foaf:knows\|foaf:member` | `CALL { ... UNION ALL ... }` |
| `^foaf:knows` | The statement with its ends swapped |
| `!foaf:knows` | A statement with any other predicate |
| `foaf:knows?`, `foaf:knows*`, `foaf:knows+` | See below |

Cypher can only list every route between two nodes, and a graph can have exponentially many.
So `RDF.QUERY` first reads the steps of a `?`, `*` or `+` path with queries of their own, from the
nodes it has reached if one end is known, and gives the ids of the connected nodes to the main query as a parameter.

**SPARQL (transitive):**
```sparql
SELECT ?ancestor
WHERE {
  ex:alice foaf:knows+ ?ancestor .
}
```

**Cypher (simplified):**
```cypher
// Steps
MATCH (x)-[r:knows {predicate: 'http://xmlns.com/foaf/0.1/knows'}]->(y)
RETURN DISTINCT null, id(x), id(y)

// Main query, where $path_0 holds the nodes that ex:alice reaches
UNWIND $path_0 AS id
MATCH (ancestor) WHERE id(ancestor) = id
RETURN ancestor
```

### Aggregation

**SPARQL:**
```sparql
SELECT ?type (COUNT(?instance) AS ?count)
WHERE {
  ?instance a ?type .
}
GROUP BY ?type
ORDER BY DESC(?count)
LIMIT 10
```

**Cypher:**
```cypher
MATCH (instance)-[:type {predicate: 'http://www.w3.org/1999/02/22-rdf-syntax-ns#type'}]->(type)
WITH type, count(instance) AS count
RETURN type, count
ORDER BY count DESC
LIMIT 10
```

See [Aggregates](SPARQL.md#aggregates) for what is supported.

## Namespace Handling

Statements are stored with full IRIs, and results contain full IRIs. Prefixes only shorten the input:

- `PREFIX` in a query or update, and prefixes in RDF data, are valid for that query or document only. They
  are not stored.
- [`RDF.NAMESPACES`](COMMANDS.md#rdfnamespaces) stores prefixes for a graph, which `RDF.DELETE` uses. Each has a
  key of its own: `rdf:ns:{graph}:{prefix}`.

## Schema Considerations

### Labels

| Label | Description |
|-------|-------------|
| `:Resource` | All IRI-identified nodes |
| `:BlankNode` | Blank nodes |
| `:Literal` | Literals |
| Custom labels | From `rdf:type` local names |

### Properties

| Property | Type | Description |
|----------|------|-------------|
| `uri` | String | Full IRI for resources, blank node identifier for blank nodes |
| `isBlank` | Boolean | Whether the node is a blank node |
| `value`, `datatype`, `language` | String | The parts of a literal; `language` only if it has one |
| `__FalkorSemanticKey` | String | Hash that identifies a literal, or a node with a `uri` over 4,096 bytes |
| `{localname}` | Various | Literal values (predicate local name) |

### Indexes

`RDF.INSERT`, `RDF.BULK_INSERT`, `RDF.UPDATE`, `RDF.INFER` and `RDF.GRAPH CREATE` create these indexes if
the graph does not have them, so the time of an import does not grow with the size of the graph:

| Label | Properties |
|-------|------------|
| `:Resource` | `uri`, `__FalkorSemanticKey` |
| `:BlankNode` | `uri`, `__FalkorSemanticKey` |
| `:Literal` | `__FalkorSemanticKey` |
| `rdf:named` (relationships) | `graph`, with FalkorDB 6.4.1 or newer |

FalkorDB 6.4 builds new indexes in the background, but not during a transaction (`MULTI`) or a script. Imports
into a new graph wait for the indexes, but cannot do so there, which makes large ones very slow. Run
`RDF.GRAPH CREATE` first, outside of the transaction or script.

Before version 6.4, FalkorDB cannot find an empty string, or one over 4,096 bytes, with an index. With such a
version, this matters for your own Cypher queries:

- `MATCH (n:Resource {uri: $iri})` does not find an IRI over 4,096 bytes. To search without the index,
  use `MATCH (n:Resource) WHERE n.uri + '' = $iri`.
- Do not create an index on `value` of `:Literal`, as Cypher queries would miss empty and long literals.

With every version, your own Cypher must follow these rules:

- SPARQL queries only find a relationship that you create with Cypher if it has the type that an import gives
  it, and the full IRI in `predicate`. A statement in a named graph has the type `rdf:named`, and the IRI of the
  graph in `graph`. In the default graph, the type comes from the part of the predicate's IRI after its last
  `#`, or its last `/` if it has no `#`:
  - Each character other than an ASCII letter, digit or `_` becomes `_`: `first-name` gives `first_name`.
  - If the part starts with anything other than an ASCII letter or `_`, the type also gets a `_` before it:
    `2nd` gives `_2nd`, and `-knows` gives `__knows`.
  - Without such a part, the type is `_unnamed`, as for `urn:knows`.
- A node for an IRI needs the label `:Resource`, or SPARQL queries do not find it by its IRI.
- Literals that you create with Cypher have no key, so an import of the same literal adds a second node.
  Write RDF data with the `RDF.*` commands.

FalkorDB also uses the index on `graph` for a query such as
``MATCH (:Resource {uri: $iri})-[r:`rdf:named`]->() WHERE r.graph = $graph``, and then reads all statements of the
graph instead of the few of the node. In your own Cypher for large graphs, write `r.graph + '' = $graph` in such
a query. SPARQL queries do this themselves.

#### Graphs of Older Versions

Version 0.1.0 stored no keys and created no indexes. The first command that writes statements to such a
graph adds both, which takes about 10 seconds for a million nodes and blocks other clients meanwhile. To
choose the time, insert one statement that the graph already has. Queries work with and without the
keys. An older version of the module does not know the keys. If it writes to the graph afterwards, remove
the index on `:Literal(__FalkorSemanticKey)` before you use the new version again, which then adds the
missing keys. The index on `graph` is also created by the first command that writes statements.

You can create more indexes for your own Cypher queries, such as on a property:

```cypher
CREATE INDEX FOR (n:Resource) ON (n.name)
```

## Limitations

1. **RDF 1.2** - [Triple terms](#triple-terms) and texts with a [base direction](#base-direction) are supported. JSON-LD input drops the direction, as JSON-LD 1.1 requires by default, and N-Triples cannot have `VERSION`
2. **Blank node scoping** - Blank nodes are graph-local. Labels of [N-Triples](COMMANDS.md#blank-nodes-of-n-triples) are kept, so documents with the same label share the node
3. **Quad storage** - Named graph statements are `rdf:named` relationships in the same FalkorDB graph and do not set native properties or labels
4. **Inference** - Queries do not infer. [`RDF.INFER`](COMMANDS.md#rdfinfer) stores the statements that follow from some RDFS and OWL rules, in the default graph or a named graph

## Best Practices

### Use Consistent Predicates

```turtle
# Good - consistent property
ex:alice foaf:name "Alice" .
ex:bob foaf:name "Bob" .

# Avoid - mixed properties for same concept
ex:alice foaf:name "Alice" .
ex:bob rdfs:label "Bob" .
```

### Leverage rdf:type for Labels

```turtle
# Creates useful labels for querying
ex:alice a foaf:Person, ex:Employee .
```

Enables queries like:
```cypher
MATCH (p:Person:Employee) RETURN p
```

### Use Namespaces

```turtle
# Good - uses prefixes
@prefix ex: <http://example.org/> .
ex:alice ex:knows ex:bob .

# Avoid - long URIs everywhere
<http://example.org/alice> <http://example.org/knows> <http://example.org/bob> .
```

## See Also

- [SPARQL Feature Matrix](SPARQL.md) - Query capabilities
- [Command Reference](COMMANDS.md) - Insert and query commands
- [Performance Guide](../guides/PERFORMANCE.md) - Optimization tips
