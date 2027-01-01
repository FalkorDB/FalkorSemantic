# Command Reference

Complete reference for all FalkorSemantic Redis commands.

## Table of Contents

- [RDF.GRAPH](#rdfgraph) - Graph management
- [RDF.INSERT](#rdfinsert) - Insert RDF data
- [RDF.BULK_INSERT](#rdfbulk_insert) - Bulk import
- [RDF.PARSE](#rdfparse) - Check RDF data without storing it
- [RDF.NAMESPACES](#rdfnamespaces) - Namespace management
- [RDF.QUERY](#rdfquery) - SPARQL queries
- [RDF.UPDATE](#rdfupdate) - SPARQL Update
- [RDF.INFER](#rdfinfer) - RDFS and OWL inference
- [RDF.VALIDATE](#rdfvalidate) - SHACL validation
- [RDF.EXPORT](#rdfexport) - Export a dataset
- [RDF.DELETE](#rdfdelete) - Delete triples

---

## RDF.GRAPH

Manage RDF graphs.

### Syntax

```
RDF.GRAPH <subcommand> [arguments...]
```

### Subcommands

#### CREATE

Create a new RDF graph.

```
RDF.GRAPH CREATE <graph_name>
```

**Arguments:**
- `graph_name` - Name for the new graph (alphanumeric, underscores, hyphens)

**Returns:** `OK` on success

**Example:**
```bash
redis-cli RDF.GRAPH CREATE knowledge_base
# OK
```

#### DROP

Delete an RDF graph and all its data.

```
RDF.GRAPH DROP <graph_name>
```

**Aliases:** `DELETE`

**Arguments:**
- `graph_name` - Name of the graph to delete

**Returns:** `OK` on success

**Example:**
```bash
redis-cli RDF.GRAPH DROP temp_graph
# OK
```

#### LIST

List registered RDF graphs that the calling user can query, with statistics.
The result is not a complete inventory unless the caller can query every
registered graph.

```
RDF.GRAPH LIST
RDF.GRAPH_RO LIST
```

A read-only replica rejects `RDF.GRAPH`, because it can write. `RDF.GRAPH_RO` only reads and works there too.

**Returns:** Array of `[graph_name, node_count]` pairs

**Example:**
```bash
redis-cli RDF.GRAPH LIST
# 1) 1) "knowledge_base"
#    2) (integer) 1500
# 2) 1) "products"
#    2) (integer) 250
```

#### CLEAR

Remove all data from a graph without deleting it.

```
RDF.GRAPH CLEAR <graph_name>
```

**Aliases:** `EMPTY`

**Arguments:**
- `graph_name` - Name of the graph to clear

**Returns:** `[nodes_deleted, relationships_deleted]`

**Example:**
```bash
redis-cli RDF.GRAPH CLEAR knowledge_base
# 1) (integer) 1500
# 2) (integer) 3200
```

---

## RDF.INSERT

Insert RDF data into a graph.

### Syntax

```
RDF.INSERT <graph_key> <data> [FORMAT <format>] [BASE <iri>] [ATOMIC] [SKOLEMIZE <base>]
```

### Arguments

| Argument | Required | Description |
|----------|----------|-------------|
| `graph_key` | Yes | Target graph name |
| `data` | Yes | RDF data as string |
| `FORMAT` | No | Input format (auto-detected if omitted) |
| `BASE` | No | IRI of the document, which relative IRIs in it refer to. N-Triples and N-Quads have none |
| `ATOMIC` | No | Execute as single transaction (limited size, see [Atomic Insert](#atomic-insert)) |
| `SKOLEMIZE` | No | Store blank nodes as IRIs that start with this base, see [Stable Blank Nodes](#stable-blank-nodes) |

### Supported Formats

| Format | Description | Auto-detect Pattern |
|--------|-------------|---------------------|
| `turtle` | Turtle format | `@prefix`, `@base`, or `;` predicates |
| `ntriples` | N-Triples | Lines ending with ` .` |
| `nquads` | N-Quads with default and named graph statements | Quad syntax |
| `trig` | TriG with default and named graph statements | Graph blocks |
| `rdfxml` | RDF/XML, also `rdf+xml` | `<?xml`, another `<!DOCTYPE`, or `<rdf:RDF` with an attribute |
| `jsonld` | JSON-LD 1.1 with default and named graph statements | Starts with `{` or `[` |
| `n3` | Notation3, also `notation3` | None, needs `FORMAT` |
| `rdfa` | HTML with RDFa 1.1 attributes, also `html` | `<!DOCTYPE html` or `<html` |

RDF/XML documents must be in UTF-8. Relative IRIs need `BASE` or an `xml:base`. Entity declarations are
supported if their values have no references (`&`) or markup (`<`), and all references to them can
expand to 20 times the size of the document plus 1 MiB, so that a short document cannot use much
memory. Elements can be nested 1,024 levels deep. The content of `rdf:parseType="Literal"` is stored in the form of
[Exclusive XML Canonicalization](https://www.w3.org/TR/xml-exc-c14n/). Files that end in `.rdf`
or `.owl` are read as RDF/XML.

JSON-LD documents can use contexts by IRI, such as `"@context": "https://schema.org/"`. The server
has two ways to find them. Without either, such a document is an error. The first needs no network:
put a copy of each context into a directory on the server, and set
`RDF_JSONLD_CONTEXT_DIR` to it. The file `index.json` in this directory maps the exact IRI to the
file name:

```json
{ "https://schema.org/": "schemaorg.jsonld" }
```

Contexts that these files refer to need an entry too. The module does not include copies of any
context, so an operator who needs one without a network has to put it there.

For a context without an entry, the server asks other servers if the environment variable
`RDF_REMOTE_DOCUMENTS` has its exact IRI. The IRIs in it are separated by spaces, and it is empty by
default. If a server answers with a redirect, or with a page that links to its context, the target
must be in the list too. For `https://schema.org/`, use:

```bash
RDF_REMOTE_DOCUMENTS="https://schema.org/ https://schema.org/docs/jsonldcontext.jsonld"
```

- The server keeps each context for one hour, or for the number of seconds in
  `RDF_JSONLD_CONTEXT_TTL`. It keeps at most 32 MiB.
- While it fetches contexts, only the client that sent the command waits, for at most 30 seconds. A
  command can fetch at most 64 MiB of contexts.
- In transactions (`MULTI`) and scripts, a context that is not kept from before is an error.

Relative IRIs need `BASE` or an `@base`: without one, their statements are left out without an error,
as the JSON-LD specification requires. A document can have at most 128 nested arrays and objects.
Use one `@context` for all objects, because each large context in a document takes time and memory.
Files that end in `.jsonld` or `.json` are read as JSON-LD.

RDFa is read from HTML pages as browsers see them, also if tags are missing. A property without a
subject belongs to the page itself, so most pages need `BASE` with their address, or a
`<base href>` with an absolute IRI. Without one, a page with such properties or with relative IRIs is an error.

```bash
redis-cli RDF.INSERT mykg '<!DOCTYPE html>
<body vocab="https://schema.org/">
<p typeof="Person" resource="#alice">I am <b property="name">Alice</b>.</p>
' BASE https://example.org/about
```

A `vocab` attribute also stores a statement of the page with `rdfa:usesVocabulary`. Values that are
no IRI, such as addresses with spaces, and names without a vocabulary or a known
prefix are ignored, as RDFa requires. Only statements in attributes are read, not JSON-LD in
`<script>`. A page can have 1,048,576 elements, texts and attributes together, elements can be nested
512 levels deep, and all values can have at most 256 MiB. Files that end in `.html`, `.htm` or
`.xhtml` are read as RDFa. XHTML is read with the rules of HTML, and needs `FORMAT rdfa` if it
starts with `<?xml`.

Notation3 is read as far as RDF can represent it. A formula `{ … }` becomes a named graph with a
blank node as its name, `=>` becomes `log:implies` between two such graphs, and `=` becomes
`owl:sameAs`. The rules are stored and not executed; see [`RDF.INFER`](#rdfinfer) for inference.

```bash
redis-cli RDF.INSERT mykg '
@prefix : <http://example.org/> .
:alice a :Woman .
{ :alice a :Woman } => { :alice a :Person } .
{ ?x a :Woman } => { ?x a :Person } .
' FORMAT n3
# 1) (integer) 4
# 2) (integer) 4
# 3) (integer) 0
# 4) (integer) 3
```

RDF has no variables, no literals as subjects, and only IRIs as predicates. A statement with one of
these is left out, with the whole formula or list that it is in and all statements about that. If a
list has an IRI, this only affects statements in the same formula. The
fourth number of the reply says how many statements are left out: here the three of the second rule.
`@forAll` and `@forSome` are errors. Files that end in `.n3` are read as Notation3.

TriG and N-Quads deduplicate statements within each graph, not across graphs.
Named statements are stored independently of the default graph. SPARQL
reads them with `GRAPH`, `FROM` and `FROM NAMED`.

Turtle, TriG, N-Triples and N-Quads can have the
[triple terms](RDF_MAPPING.md#triple-terms) of RDF 1.2 (RDF-star): `<<( s p o )>>` as an object, and
in Turtle and TriG also `<< s p o >>`, `~ reifier` and `{| … |}`. They can be nested 32 levels deep.
RDF/XML can have `rdf:parseType="Triple"` and `rdf:annotation`. RDF 1.2 ignores a property with
`rdf:parseType="Triple"` unless the document states `rdf:version="1.2"`. JSON-LD and RDF/JSON have no
syntax for triple terms here, and writing a graph with them in RDF/XML or RDF/JSON is an error. `SKOLEMIZE` with blank nodes in triple terms is an error.

The terms of a document, with full IRIs, can have at most 200 times the size of the document plus
16 MiB. Only documents that use very long prefixes or base IRIs many times reach this limit.

### Returns

Array: `[triples_parsed, statements_executed, errors]`, and for `n3` also the number of statements
that are left out

### Examples

#### Basic Turtle Insert

```bash
redis-cli RDF.INSERT mykg '
@prefix ex: <http://example.org/> .
@prefix foaf: <http://xmlns.com/foaf/0.1/> .

ex:alice foaf:name "Alice" ;
         foaf:age 30 ;
         foaf:knows ex:bob .
ex:bob foaf:name "Bob" .
'
# 1) (integer) 4
# 2) (integer) 4
# 3) (integer) 0
```

#### N-Triples Insert

```bash
redis-cli RDF.INSERT mykg '
<http://example.org/alice> <http://xmlns.com/foaf/0.1/name> "Alice" .
<http://example.org/alice> <http://xmlns.com/foaf/0.1/age> "30"^^<http://www.w3.org/2001/XMLSchema#integer> .
' FORMAT ntriples
```

#### JSON-LD Insert

```bash
redis-cli RDF.INSERT mykg '{
  "@context": {
    "name": "http://xmlns.com/foaf/0.1/name",
    "knows": "http://xmlns.com/foaf/0.1/knows"
  },
  "@id": "http://example.org/alice",
  "name": "Alice",
  "knows": {
    "@id": "http://example.org/bob"
  }
}' FORMAT jsonld
```

#### Atomic Insert

```bash
redis-cli RDF.INSERT mykg '
@prefix ex: <http://example.org/> .
ex:a ex:rel ex:b .
ex:b ex:rel ex:c .
ex:c ex:rel ex:d .
' ATOMIC
```

`ATOMIC` writes everything in one transaction: if any triple fails, nothing is stored and the
reply is `[triples_parsed, 0, 1]`. The transaction is limited to 600 generated query lines,
roughly 150 subjects with one edge each. Larger input is rejected before writing. Without
`ATOMIC`, each subject is stored in one transaction and has a limit of 1,000 generated query lines.
Several subjects can share a transaction.
Split an oversized subject across requests only if separate commits are acceptable, and keep
type labels with their required properties. If clients rely on Cypher array properties, keep
each complete RDF list in one request and verify that the expected array was stored.

#### Blank Nodes of N-Triples

Most formats get new blank nodes with each import. N-Triples does not: `RDF.INSERT` and
`RDF.BULK_INSERT` store its labels as they are, so `_:n` is the same node in all N-Triples documents of
a graph. This way:

- `SKIP` can continue an import, and the rest of the file reaches the nodes that are stored already.
- Importing a file again adds nothing.
- One dataset can be sent in several `RDF.INSERT` commands.

If two documents use the same label for different nodes, import them into separate graphs, rename the
labels of one, or import it with `FORMAT turtle`. N-Triples is valid Turtle, so its blank nodes are new
then. A Turtle file is parsed as a whole, and `SKIP` cannot continue it.

#### Stable Blank Nodes

Each import normally makes new blank nodes, except for N-Triples, so importing the same data twice stores them twice. With
`SKOLEMIZE`, blank nodes become IRIs, and the same data always gets the same ones:

```bash
redis-cli RDF.INSERT mykg '
[] <http://example.org/name> "Alice" .
' SKOLEMIZE https://example.org/.well-known/genid/
```

The base is an IRI that ends with `/` or `#` and has at most 256 bytes. Use an address that you control, and
only for this: `DESKOLEMIZE` also converts other IRIs that have the base and 64 hexadecimal digits. The rest of the IRI is a
hash of all statements that the blank node is connected to, directly or through other blank nodes.

- Changed data gets other IRIs. An import does not update or remove what an earlier version stored.
- Blank nodes with the same statements become one node, also within a document. Two people of whom
  only the name "Alice" is known are the same node.
- Blank nodes that have no difference but cannot be one node are an error, such as two nodes that
  only refer to each other. So are nodes that take too long to compare, such as those of a list with
  a thousand equal values. Nothing is stored then.
- Lists are stored as statements and not also as array properties.
- `DESCRIBE` adds the statements of the blank nodes that it finds, but not those of IRIs. So it leaves
  out the statements of these nodes, also with `DESKOLEMIZE`. Use `CONSTRUCT` for a complete export.

`RDF.QUERY` with `DESKOLEMIZE` and the same base returns them as blank nodes. To convert a graph that
is stored already, export its default graph with `CONSTRUCT` and import it into a new graph key.
`RDF.BULK_INSERT` has no `SKOLEMIZE`.

---

## RDF.BULK_INSERT

Set `RDF_BULK_INSERT_ALLOWED_DIR` in the server environment to enable file imports. The command accepts regular files inside that directory. Use a dedicated import directory containing only files that bulk-import users may read, with filesystem writes restricted to trusted operators.

Bulk import RDF data from a file or large dataset.

### Syntax

```
RDF.BULK_INSERT <graph_key> <file_path> [FORMAT <format>] [BASE <iri>] [BATCH <size>] [SKIP <lines>] [MAXERRORS <count>] [STOPONERROR]
```

### Arguments

| Argument | Required | Description |
|----------|----------|-------------|
| `graph_key` | Yes | Target graph name |
| `file_path` | Yes | Path to RDF file |
| `FORMAT` | No | Input format (auto-detected from extension if omitted) |
| `BASE` | No | IRI of the document, which relative IRIs in it refer to |
| `BATCH` | No | Triples to group, count and check for errors together (default: 1000) |
| `SKIP` | No | LF- or CRLF-terminated lines to skip in line-based input |
| `MAXERRORS` | No | Start no new batch once there are this many errors |
| `STOPONERROR` | No | Start no new batch after an error |

### Returns

Array: `[triples_parsed, statements_executed, errors, batches_processed, last_successful_line]`, and
for `n3` also the number of [statements that are left out](#supported-formats)

A batch is written with one query of several steps: one for each kind of node, and usually two for
each predicate with literals and one for each other predicate and each type. If there are more than
100 steps, or FalkorDB is older than 6.4.1, each step is a query, so other clients can see a subject
before all of its data is stored, and what the queries stored before a failure stays in the graph.
Instead, each subject in the default graph and each statement in a named graph is written in its own
transaction if this needs no more queries than the steps, if a query fails, or if the graph has
constraints. If a
statement fails then, the other statements in its batch still run. Each successful statement adds one to `statements_executed`,
and each failed statement adds one to `errors`. A subject query that exceeds 1,000 generated
lines is rejected before that batch writes anything. A batch that fails during mapping counts each
of its triples as an error. If you reduce `BATCH` to avoid an oversized subject query, keep type
labels with their required properties and keep complete RDF lists in one batch if clients depend
on their Cypher array properties. A list split across batches can load without errors but not
produce the array. TriG imports do this for you: a default-graph list with a single reference
stays in one batch with that reference, even when the batch exceeds `BATCH`, because the list is
written as a single array property. Every other quad stays in the batch it would have had without
this, so lists that are shared, cyclic, whose blank nodes are used elsewhere, or that cannot become
an array property keep ordinary batching.

Larger batches are faster, for example `BATCH 5000`. Without constraints, imports are also several
times faster than with them.

Use LF or CRLF line endings for N-Triples and N-Quads files; normalize CR-only files before
loading. Each line that cannot be parsed adds one to `errors`. Turtle and TriG files are parsed
completely before the first batch: if that fails, the command returns an error instead of the
counters, and nothing is stored. A streamed file read error returns a command error and can
leave already committed batches in the graph.

`batches_processed` counts the batches without a failed statement. For line-based imports,
`last_successful_line` is a conservative `SKIP` checkpoint: later successful batches do not
advance it past a failure. It stays 0 for Turtle and TriG. When resuming, use the same input and
destination graph and reconcile intervening graph writes: replay can reapply changes from
statements that already committed.

For a full rebuild, fix the cause and load a fresh graph from the RDF file and authoritative
sources for any other data the original graph held. Replaying Turtle into a partially populated
graph duplicates blank nodes because each load assigns fresh identities. The same
applies to TriG and N-Quads. Before the first write,
verify that the replacement's Valkey ACLs restrict access to authorized users, or build it in
isolation. Keep it protected throughout recovery. Pause writes to the original before the final
catch-up and keep them paused through verification and cutover. If you cannot pause writes,
reconcile all writes through the switch. Verify the replacement's data, FalkorDB constraints, and
access controls before switching clients.

Other clients can work between two batches, and can see a part of the import. If they change the same data
meanwhile, the import can undo it: a later batch adds a statement again that they deleted. Pause such writes
until the import ends. In a transaction (`MULTI`) or a script, or if four other imports
are running, the server does nothing else until the import ends. A JSON-LD import that must fetch a context
is refused in a transaction or script, but does not stop other clients while four others run.

After an error, `STOPONERROR` starts no new batch, and neither does `MAXERRORS` once its count is
reached. The batch in progress still finishes; after a line that cannot be parsed, it holds the
triples read before that line. The reply reports what was stored until then.

N-Quads stream in line-based batches; TriG is parsed in full before writes. Each
TriG or N-Quads import scopes blank nodes (including blank graph names) to that
import, across all its batches. Because a resumed import cannot reconnect blank
nodes stored by an earlier attempt, `SKIP` on N-Quads is refused before writing
when any line after the skipped ones has a blank node; reload the whole file into
a fresh graph instead.

### Example

```bash
redis-cli RDF.BULK_INSERT dbpedia /data/dbpedia-persons.nt FORMAT ntriples BATCH 50000
# 1) (integer) 5000000
# 2) (integer) 5000000
# 3) (integer) 0
# 4) (integer) 100
# 5) (integer) 5000000
```

---

## RDF.PARSE

Check RDF data without storing it. The command reads the data exactly as `RDF.INSERT` does.

### Syntax

```
RDF.PARSE <data> [FORMAT <format>] [BASE <iri>]
```

`FORMAT` and `BASE` are the same as for [RDF.INSERT](#rdfinsert). Without `FORMAT`, the format is
detected.

**Returns:** `OK` if the data is valid, and otherwise the error that `RDF.INSERT` would give

**Example:**
```bash
redis-cli RDF.PARSE '<urn:s> <urn:p> <urn:o> .' FORMAT ntriples
# OK
```

- It creates no keys and needs no graph.
- `OK` means that the data is valid RDF in this format. An insert can still fail for other reasons,
  such as permissions, limits of FalkorDB, or a subject with too many statements for one query.
- It does not fetch JSON-LD contexts from other servers. If the server has fetched the context
  before and still keeps it, or has a copy in `RDF_JSONLD_CONTEXT_DIR`, the data can be checked.
- The data and the base IRI can have at most 1 MiB together.
- Data is read in a thread, so that other clients do not wait, if it has more than 16 KiB together with its base
  IRI, if its terms have more than 1 MiB with their full IRIs, or if it needs a JSON-LD context from another
  document or more than 65,536 copies of terms of contexts. A context with 100 terms on 700 objects needs
  70,000. In a transaction or script, such data is an error. At the same time, the server reads at most 1 MiB in
  threads. Each command counts as at least 64 KiB. More is an error, and the client can try again.
- The data can have at most 200,000 statements. Each item of a list counts as two.
- Reading usually needs 10 to 50 times as much memory as the data has bytes, but up to about 420 MB for 1 MiB with only a
  list of numbers in JSON-LD, and about 1.5 GB for several shorter lists at the same time. The command needs no permission for a graph. If you do not trust all users with
  that, leave it out of their ACL rules.

---

## RDF.NAMESPACES

Manage namespace prefix mappings for a graph. Prefixes are stored on the server like the graph: they are
in snapshots and the append-only file, and replicas get them.

A read-only replica rejects this command, because it can write. To list the prefixes there, use
`RDF.NAMESPACES_RO <graph_key> LIST`, which only reads.

### Syntax

```
RDF.NAMESPACES <graph_key> <subcommand> [arguments...]
```

### Subcommands

#### LIST

List all registered namespace prefixes.

```
RDF.NAMESPACES <graph_key> LIST
```

**Returns:** Array of `[prefix, uri]` pairs

**Example:**
```bash
redis-cli RDF.NAMESPACES mykg LIST
# 1) 1) "foaf"
#    2) "http://xmlns.com/foaf/0.1/"
# 2) 1) "ex"
#    2) "http://example.org/"
# 3) 1) "rdf"
#    2) "http://www.w3.org/1999/02/22-rdf-syntax-ns#"
```

#### ADD

Add a namespace prefix mapping.

```
RDF.NAMESPACES <graph_key> ADD <prefix> <uri>
```

**Arguments:**
- `prefix` - Short prefix (e.g., `foaf`, `schema`)
- `uri` - Full namespace URI (must end with `/` or `#`)

**Returns:** `OK` on success

**Example:**
```bash
redis-cli RDF.NAMESPACES mykg ADD schema "http://schema.org/"
# OK
```

#### REMOVE

Remove a namespace prefix mapping.

```
RDF.NAMESPACES <graph_key> REMOVE <prefix>
```

**Aliases:** `DELETE`, `DEL`

**Returns:** `OK` on success

**Example:**
```bash
redis-cli RDF.NAMESPACES mykg REMOVE temp
# OK
```

### Use

`RDF.DELETE` uses these prefixes for its patterns. No prefix is registered by default, also not `rdf` or `xsd`.
Queries, updates and RDF data do not use them; declare their prefixes there.

---

## RDF.QUERY

Execute SPARQL queries.

### Syntax

```bash
RDF.QUERY <graph_key> <query> [FORMAT <format>] [TIMEOUT <ms>] [DESKOLEMIZE <base>] [FROM <iri> ...] [FROM_NAMED <iri> ...]
```

### Arguments

| Argument | Required | Description |
|----------|----------|-------------|
| `graph_key` | Yes | Graph to query |
| `query` | Yes | SPARQL query string |
| `FORMAT` | No | Output format (default: `json`) |
| `TIMEOUT` | No | Query timeout in milliseconds |
| `DESKOLEMIZE` | No | For `CONSTRUCT` and `DESCRIBE`: return the IRIs that `RDF.INSERT` with `SKOLEMIZE` and this base made as blank nodes |
| `FROM`, `FROM_NAMED` | No | A named graph of the key, as an absolute IRI without `<` and `>`. Can be repeated. With one of them, all `FROM` and `FROM NAMED` clauses of the query are ignored |

### Output Formats

| Format | Content-Type | Query Types |
|--------|--------------|-------------|
| `json` | application/sparql-results+json | SELECT, ASK |
| `xml` | application/sparql-results+xml | SELECT, ASK |
| `csv` | text/csv | SELECT |
| `tsv` | text/tab-separated-values | SELECT |
| `turtle` | text/turtle | CONSTRUCT, DESCRIBE (default) |
| `rdf+json` | application/rdf+json | CONSTRUCT, DESCRIBE |
| `rdf+xml` | application/rdf+xml | CONSTRUCT, DESCRIBE |

RDF/XML cannot represent every graph. `FORMAT rdf+xml` is an error if a predicate does not end in
an XML name, such as `<http://example.org/1>`, or a literal has a character that XML does not
allow, such as U+0001.

### Other Endpoints

`SERVICE` asks the endpoints whose IRIs are in the environment variable `RDF_SERVICE_ENDPOINTS` of the
server, and no others. See [Federated Queries](SPARQL.md#federated-queries).

### Queries at the Same Time

Queries run in the threads of FalkorDB, so a slow query does not block other clients. At most as many
run at the same time as the FalkorDB setting `THREAD_COUNT`, and never more than 64. Other queries wait,
which does not count for their `TIMEOUT`. A query sees all changes of another RDF command, or of a
transaction or script with RDF commands, or none of them. Only `RDF.BULK_INSERT` lets queries see each
batch that is complete.

Some queries need several steps, which all see the same graph: `DESCRIBE`, those with a
[property path](SPARQL.md#property-paths) that has `?`, `*` or `+`, and those with `MD5`, `SHA1`, `SHA256`,
`SHA384`, `SHA512` or `ENCODE_FOR_URI`. If the graph changes between two steps, such a query starts again and
blocks other clients until it ends. Writes of RDF commands to other graphs usually do not matter: the module only counts
the changes of 256 groups of graphs, so a few other graphs count as this one. For all
other writes to the server, such as `GRAPH.QUERY` or `SET`, the module cannot tell which data they change, so they
have the same effect as a change of the graph. A query also starts again if it has waited for slow commands of
other clients for more than a second and a third of its time, because it can have to wait before each step. The
time of both runs counts for the `TIMEOUT`.

These queries always block other clients until they end:

- with `SERVICE`, but only after the endpoints have answered
- in a transaction or script
- on replicas, which get the changes of a command one by one
- on servers before Redis 7.2, which cannot run them in another thread
- while more than 1,000 queries wait

### Returns

Query results in the specified format. If the time is over, the error starts with the code `TIMEOUT`.

### Examples

#### SELECT Query

```bash
redis-cli RDF.QUERY mykg '
PREFIX foaf: <http://xmlns.com/foaf/0.1/>
SELECT ?name ?age
WHERE {
  ?person foaf:name ?name .
  OPTIONAL { ?person foaf:age ?age }
}
ORDER BY ?name
LIMIT 10
'
```

**JSON Result:**
```json
{
  "head": {"vars": ["name", "age"]},
  "results": {
    "bindings": [
      {"name": {"type": "literal", "value": "Alice"}, "age": {"type": "literal", "value": "30", "datatype": "http://www.w3.org/2001/XMLSchema#integer"}},
      {"name": {"type": "literal", "value": "Bob"}}
    ]
  }
}
```

#### ASK Query

```bash
redis-cli RDF.QUERY mykg '
PREFIX foaf: <http://xmlns.com/foaf/0.1/>
ASK { ?person foaf:name "Alice" }
'
```

**Result:**
```json
{"boolean": true}
```

#### Query with Timeout

```bash
redis-cli RDF.QUERY mykg '
SELECT ?s ?p ?o WHERE { ?s ?p ?o }
' TIMEOUT 5000
```

---

## RDF.UPDATE

Execute a [SPARQL Update](SPARQL.md#sparql-11-update) request.

### Syntax

```bash
RDF.UPDATE <graph_key> <update> [TIMEOUT <ms>] [ATOMIC] [CREATE] [USING <iri> ...] [USING_NAMED <iri> ...]
```

### Arguments

| Argument | Required | Description |
|----------|----------|-------------|
| `graph_key` | Yes | Graph to change. If it does not exist, an update that inserts at least one statement creates it. An update whose operations can never insert, such as `DELETE` or `CLEAR`, is an error |
| `update` | Yes | One or more SPARQL Update operations, separated by `;` |
| `TIMEOUT` | No | Time for each `WHERE` pattern, and for the download of all documents of `LOAD`, in milliseconds (default: 30000) |
| `ATOMIC` | No | Change all or nothing, see [Atomic Update](#atomic-update) |
| `CREATE` | No | Create a graph that does not exist, even if the update inserts nothing |
| `USING`, `USING_NAMED` | No | A named graph that all `WHERE` patterns match, as an absolute IRI without `<` and `>`. Can be repeated. The update then cannot have `USING`, `WITH`, `ADD`, `COPY` or `MOVE` |

### Returns

`[operations, statements_deleted, statements_inserted]`. Statements that were already there,
or that were not there to delete, are not counted. `COPY` counts as two operations and `MOVE` as
three, because they consist of simpler ones. `ADD`, `COPY` and `MOVE` from a graph to itself do
nothing and count as zero. The number of the step in an error message counts them in the same way.

### Errors

Clients can rely on the first word of these errors. The rest of the text can change.

| Code | Meaning |
|------|---------|
| `PARTIAL` | An operation failed, and changes before the failure stay. The reason comes after the first `: ` and has its own code, such as `TIMEOUT` |
| `TIMEOUT` | The time was over, and nothing is changed |

### Example

```bash
redis-cli RDF.UPDATE mykg '
PREFIX ex: <http://example.org/>
INSERT DATA { ex:alice ex:status "new" } ;
DELETE { ?s ex:status "new" } INSERT { ?s ex:status "active" } WHERE { ?s ex:status "new" }
'
```

```text
1) (integer) 2
2) (integer) 1
3) (integer) 2
```

### Atomic Update

`ATOMIC` makes the changes on a copy of the graph, which then replaces the graph. If an operation
fails, nothing is changed. Other clients see all changes at once.

- The server needs memory for a second copy of the graph during the update, and copying takes time:
  about 0.5 seconds for 300,000 statements. Other commands wait.
- Each update writes the whole graph to the append-only file and to replicas, also if it changes only
  one statement. Without `ATOMIC`, they get only the changes.
- A Cypher query that writes to the graph at the same moment can fail with "graph was deleted or
  replaced while the query was running". It has changed nothing, and the client can send it again.
- The copy has the key `rdf:copy:<graph_key>`. Keys that start with `rdf:copy:` are reserved. Users
  need the same permissions as without `ATOMIC`, and none for this key.

---

## RDF.INFER

Add the statements that follow from RDFS and OWL statements in a graph.

### Syntax

```
RDF.INFER <graph_key> [RDFS] [OWL] [INTO <named_graph>] [TIMEOUT <ms>]
```

| Argument | Required | Description |
|----------|----------|-------------|
| `graph_key` | Yes | Name of the target graph |
| `RDFS` | No | Use the rules for `rdfs:subClassOf`, `rdfs:subPropertyOf`, `rdfs:domain` and `rdfs:range`. This is the default without `OWL` |
| `OWL` | No | Use the rules for `owl:sameAs`, `owl:equivalentClass`, `owl:equivalentProperty`, `owl:inverseOf`, `owl:SymmetricProperty` and `owl:TransitiveProperty` |
| `INTO` | No | IRI of the named graph for the results, see [Results in a Named Graph](#results-in-a-named-graph). Without it, they are in the default graph |
| `TIMEOUT` | No | Time limit in milliseconds (default: 60000). It is checked before each rule and in its query, but not while the results of a rule are stored |

### Return Value

Array with `[rounds, statements_inserted]`. All rules run in each round, until one finds nothing new. With
`INTO`, the second number is the number of statements in the named graph.

### Example

```bash
redis-cli RDF.INSERT mykg '
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix ex: <http://example.org/> .
ex:Dog rdfs:subClassOf ex:Animal .
ex:Rex a ex:Dog .
'
redis-cli RDF.INFER mykg
redis-cli RDF.QUERY mykg 'SELECT ?x { ?x a <http://example.org/Animal> }'
```

- The command changes a copy that replaces the graph at the end. An error or a timeout changes
  nothing. Other clients wait until it is done.
- Without `INTO`, new statements are ordinary ones. They are not marked, new data needs another run, and deleting
  a statement does not delete what followed from it.
- It reads the default graph only.
- A graph that gets new statements is listed in `RDF.GRAPH LIST` from then on.
- It leaves out statements that are always true, such as a class that is a subclass of itself.
- `owl:sameAs` copies all statements of each node to the nodes that are the same, so large groups of
  such nodes need much space.

For classes only, a query can do without: `?x a/rdfs:subClassOf* ex:Animal`.

### Results in a Named Graph

With `INTO`, the default graph stays as it is, and the results are in a named graph:

```bash
redis-cli RDF.INFER mykg RDFS OWL INTO http://example.org/inferred
```

- Each run replaces the graph. So after a change of the data, run the command again: results that no longer follow
  disappear. Between two runs, the graph can be out of date.
- A statement that the default graph has is not in the named graph, also if it follows from others.
- Do not write to this graph. The command marks its relationships with the property `inferred`, and inserting one of
  the statements removes its mark. If the graph has statements without the mark, the command is an error and changes
  nothing, so it never deletes your data. Use another name, or delete the graph with `DROP GRAPH <iri>`.
- An [export](#rdfexport) has the results, but not their marks. After an import of it, delete the graph once and
  [create it again](#restore-inferred-statements).

To query the data with the results, ask for each statement in both graphs:

```sparql
PREFIX ex: <http://example.org/>
SELECT ?x WHERE {
  { ?x a ex:Animal } UNION { GRAPH <http://example.org/inferred> { ?x a ex:Animal } }
}
```

For queries with many statements, `FROM` is simpler, but it needs named graphs only. Copy the default graph to one
after each change:

```bash
redis-cli RDF.UPDATE mykg 'COPY DEFAULT TO <http://example.org/data>'
redis-cli RDF.QUERY mykg '
PREFIX ex: <http://example.org/>
SELECT ?x FROM <http://example.org/data> FROM <http://example.org/inferred> { ?x a ex:Animal }'
```

---

## RDF.VALIDATE

Validate the default graph or a named graph with [SHACL](https://www.w3.org/TR/shacl/) shapes. The command
only reads.

### Syntax

```
RDF.VALIDATE <graph_key> [GRAPH <named_graph>] [SHAPES <named_graph>] [FORMAT <format>] [TIMEOUT <ms>]
```

| Argument | Required | Description |
|----------|----------|-------------|
| `graph_key` | Yes | Name of the target graph |
| `GRAPH` | No | IRI of the named graph to validate. Without it, this is the default graph. A graph without statements is an error, because a wrong name would otherwise look like valid data |
| `SHAPES` | No | IRI of the named graph with the shapes. Without it, they are in the default graph, also with `GRAPH` |
| `FORMAT` | No | Format of the report: `turtle` (default), `rdf+json` or `rdf+xml` |
| `TIMEOUT` | No | Time limit in milliseconds (default: 30000) |

### Return Value

Array with `[conforms, results, report]`. `conforms` is 1 or 0, `results` is the number of results,
and `report` is a SHACL validation report.

### Example

```bash
redis-cli RDF.INSERT mykg '
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix ex: <http://example.org/> .
ex:shapes {
  ex:PersonShape a sh:NodeShape ; sh:targetClass ex:Person ;
    sh:property [ sh:path ex:name ; sh:minCount 1 ; sh:maxCount 1 ; sh:datatype xsd:string ] .
}
ex:bob a ex:Person .
' FORMAT trig
redis-cli RDF.VALIDATE mykg SHAPES http://example.org/shapes
```

The report has one result for `ex:bob`, with `sh:MinCountConstraintComponent`.

- All targets, paths and constraints of SHACL Core are supported. `sh:sparql`, `sh:target`
  and `sh:entailment` are errors. Other extensions, such as own constraint components, are ignored.
  Run [`RDF.INFER`](#rdfinfer) first if the shapes need inferred statements.
- An invalid shape is an error, and there is no report.
- Each graph is read on its own: a class hierarchy in the default graph has no effect on the data of a named graph.
- If the graph of `SHAPES` has no statements, there are no shapes, so all data is valid.
- `sh:pattern` uses the [regular expressions of Rust](https://docs.rs/regex/latest/regex/#syntax),
  which have no backreferences. Large patterns are errors, and so are texts
  of more than 256 KiB for them, or 16 KiB if a pattern is complex.
- If a shape refers to itself for a node that it is checking, the node counts as valid there.
- At most 500,000 statements are read from each graph, with at most 67,108,864 characters in their
  terms, where a term counts for each statement that has it. A report has at most 100,000 results
  and 256 MiB of text. The shapes have at most 2,000,000 parts of paths and lists; what several
  shapes share counts for each. More is an error. Other clients wait until the command is done.
- `RDF.INSERT` does not validate. To check data first, insert it into another key or a named graph and validate
  it there.

---

## RDF.EXPORT

Return the default graph and all named graphs of a key as N-Quads, one page at a time. The command only reads.

### Syntax

```
RDF.EXPORT <graph_key> [CURSOR <cursor>] [COUNT <n>]
```

| Argument | Required | Description |
|----------|----------|-------------|
| `graph_key` | Yes | Name of the target graph |
| `CURSOR` | No | Where the page starts: `0` (default) or the cursor that the previous page returned |
| `COUNT` | No | The most statements of a page, from 1 to 10000 (default: 1000) |

### Return Value

Array with `[cursor, statements]`. Call the command again with the cursor until it is `0`. A page can have
fewer statements than `COUNT`, or none, while the cursor is not `0`.

### Example

[`scripts/export-dataset.sh`](../../scripts/export-dataset.sh) writes all pages to a file with `redis-cli`:

```bash
./scripts/export-dataset.sh mykg mykg.nq
```

To import the file, put it into the directory `RDF_BULK_INSERT_ALLOWED_DIR` of a server:

```bash
redis-cli RDF.BULK_INSERT othergraph /path/to/mykg.nq FORMAT nquads BATCH 200
```

- The export is complete only after a page with the cursor `0`. The script writes to a file with
  another name and renames it at the end, so `mykg.nq` is always complete.
- All statements of a subject follow each other in the file, so a large `BATCH` could be refused because one
  subject has too many statements in it.
- A blank node has the same label in all pages and graphs, so import all pages as one document. The labels
  are not kept by an import, as in RDF.
- Other clients can write between two pages. A statement that is stored during the whole export is returned
  once. One that is added or deleted meanwhile may be missing or not, and one that is deleted and added
  again can be there twice. To export the state of one moment, export a copy:
  `redis-cli GRAPH.COPY mykg mykg:export`, and `GRAPH.DELETE` it afterwards. The copy needs as much memory
  as the graph.
- Use a cursor only for the key, and on the server, that returned it. A graph that was replaced meanwhile
  needs a new export.
- Other clients wait while a page is read. Each page of a subject with very many statements reads all of them
  again, about half a second for 500,000, so a larger `COUNT` makes such an export much faster. A page with terms of more than 16,777,216 characters ends early,
  except that it has at least one statement.
- The statements are all that is exported: not empty named graphs, prefixes, or nodes and
  relationships that Cypher has created without RDF. A statement that Cypher has changed to one that RDF
  does not allow, such as one with a relative IRI, is an error.
- A label of a blank node that N-Quads does not allow is written as `escaped-` and the hexadecimal digits of its
  bytes. Such a label can come from RDF/XML, for example `b.`.

### Restore Inferred Statements

The file has the results of [`RDF.INFER ... INTO`](#results-in-a-named-graph) as ordinary statements. Queries find
them after an import, but the next `RDF.INFER` for the same named graph is an error, because it cannot tell them from
your own statements. Delete this graph after the import, and infer it again from the default graph:

```bash
redis-cli RDF.BULK_INSERT othergraph /path/to/mykg.nq FORMAT nquads BATCH 200
redis-cli RDF.UPDATE othergraph 'DROP GRAPH <http://example.org/inferred>'
redis-cli RDF.INFER othergraph RDFS OWL INTO http://example.org/inferred
```

- Use the same rules (`RDFS`, `OWL`) as before the export.
- `DROP GRAPH` deletes all statements of this graph, so check first that it has no statements of your own.
- From then on, `RDF.INFER` replaces the results as usual.
- Without `INTO`, the results are in the default graph. Neither the export nor the database can tell them from your own
  statements.

---

## RDF.DELETE

Use an explicit `<IRI>` for the exact IRI without a namespace lookup. Bare
`prefix:local` forms such as `urn:example` use a registered mapping when one
exists and return an error if the caller cannot read the mapping.

Delete triples matching a pattern.

The graph must be registered, else the error is `Graph '…' does not exist`. `RDF.INSERT` registers a graph when
it writes the first statement, but `RDF.BULK_INSERT` does not: run `RDF.GRAPH CREATE <graph_key>` before or after the
import. That command does not accept every key, such as one that starts with `-`. For those, insert a statement with
`RDF.INSERT`.

### Syntax

```
RDF.DELETE <graph_key> <subject> <predicate> <object> [GRAPH <named_graph>] [ORPHANS]
```

### Arguments

Use `*` as a wildcard for any component.

| Argument | Required | Description |
|----------|----------|-------------|
| `graph_key` | Yes | Graph to delete from |
| `subject` | Yes | Subject URI or `*` |
| `predicate` | Yes | Predicate URI or `*` |
| `object` | Yes | Object (URI, literal, or triple term `<<( <s> <p> <o> )>>` in N-Triples syntax) or `*` |
| `GRAPH` | No | Delete from a specific named graph using its raw IRI (without angle brackets) or stored blank graph identifier |
| `ORPHANS` | No | Remove safely identifiable, disconnected endpoints of deleted relationships |

Cleanup preserves unmarked legacy and application nodes. The `__FalkorSemanticOwned` label and
property, and the `__FalkorSemanticTyped` and `__FalkorSemanticProperties` labels, are reserved,
and so is the `__FalkorSemanticKey` property.
Cleanup is limited to endpoints matched by the current delete query and runs within that graph
query. Shared literal nodes and unmarked legacy or application nodes are kept.

### Returns

Number of relationships deleted, or `[relationships_deleted, nodes_deleted]` with `ORPHANS`.

### Examples

#### Delete Specific Triple

```bash
redis-cli RDF.DELETE mykg '<http://example.org/alice>' '<http://xmlns.com/foaf/0.1/age>' '"30"'
# (integer) 1
```

#### Delete All Triples About a Subject

```bash
redis-cli RDF.DELETE mykg '<http://example.org/alice>' '*' '*'
# (integer) 5
```

#### Delete All Triples with a Predicate

```bash
redis-cli RDF.DELETE mykg '*' '<http://example.org/deprecated>' '*'
# (integer) 12
```

---

## Error Handling

All commands return Redis errors for invalid operations:

| Error | Description |
|-------|-------------|
| `ERR Graph not found` | The specified graph doesn't exist |
| `ERR Invalid RDF format` | Cannot parse the input data |
| `ERR Parse error at line N` | Syntax error in RDF data |
| `ERR Invalid SPARQL query` | SPARQL syntax error |
| `ERR Query timeout` | Query exceeded timeout limit |
| `ERR Invalid namespace prefix` | Prefix contains invalid characters |
| `ERR Invalid URI` | URI is malformed |

---

## See Also

- [SPARQL Feature Matrix](SPARQL.md) - Detailed SPARQL support
- [RDF Mapping](RDF_MAPPING.md) - How RDF maps to property graphs
- [Examples](../examples/QUICKSTART.md) - Practical examples
