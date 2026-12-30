# API Reference

Complete API documentation for FalkorSemantic Redis commands.

## Command Summary

| Command | Description |
|---------|-------------|
| [RDF.GRAPH](#rdfgraph) | Manage RDF graphs |
| [RDF.GRAPH_RO](COMMANDS.md#list) | List RDF graphs, also on read-only replicas |
| [RDF.INSERT](#rdfinsert) | Insert RDF triples |
| [RDF.BULK_INSERT](#rdfbulk_insert) | Bulk import RDF data |
| [RDF.NAMESPACES](#rdfnamespaces) | Manage namespace prefixes |
| [RDF.NAMESPACES_RO](COMMANDS.md#rdfnamespaces) | List namespace prefixes, also on read-only replicas |
| [RDF.QUERY](#rdfquery) | Execute SPARQL queries |
| [RDF.UPDATE](COMMANDS.md#rdfupdate) | Execute SPARQL Update requests |
| [RDF.INFER](COMMANDS.md#rdfinfer) | Store what follows from RDFS and OWL statements |
| [RDF.VALIDATE](COMMANDS.md#rdfvalidate) | Validate a graph with SHACL shapes |
| [RDF.EXPORT](COMMANDS.md#rdfexport) | Export a dataset as N-Quads |
| [RDF.DELETE](#rdfdelete) | Delete triples |

---

## RDF.GRAPH

### RDF.GRAPH CREATE

Create a new RDF graph.

**Syntax:**
```
RDF.GRAPH CREATE <graph_name>
```

**Parameters:**
| Parameter | Type | Description |
|-----------|------|-------------|
| graph_name | String | Graph identifier (alphanumeric, `-`, `_`) |

**Return Value:**
- Simple string: `OK`

**Errors:**
- `ERR Graph already exists` - Graph with this name exists
- `ERR Invalid graph name` - Name contains invalid characters

**Example:**
```
RDF.GRAPH CREATE knowledge_base
→ OK
```

**Time Complexity:** O(1)

---

### RDF.GRAPH DROP

Delete an RDF graph.

**Syntax:**
```
RDF.GRAPH DROP <graph_name>
```

**Aliases:** `RDF.GRAPH DELETE`

**Parameters:**
| Parameter | Type | Description |
|-----------|------|-------------|
| graph_name | String | Graph to delete |

**Return Value:**
- Simple string: `OK`

**Errors:**
- `ERR Graph not found` - Graph doesn't exist

**Example:**
```
RDF.GRAPH DROP old_graph
→ OK
```

**Time Complexity:** O(N) where N is the number of nodes/edges

---

### RDF.GRAPH LIST

List registered RDF graphs that the calling user can query. The result is
not a complete inventory unless the caller can query every registered graph.

**Syntax:**
```
RDF.GRAPH LIST
```

**Return Value:**
- Array of arrays: `[[graph_name, node_count], ...]`
- Graph names are bulk strings, preserving the exact key, including line breaks.

**Example:**
```
RDF.GRAPH LIST
→ 1) 1) "knowledge_base"
      2) (integer) 1500
   2) 1) "products"
      2) (integer) 250
```

**Time Complexity:** O(G) where G is number of graphs

---

### RDF.GRAPH CLEAR

Remove all data from a graph.

**Syntax:**
```
RDF.GRAPH CLEAR <graph_name>
```

**Aliases:** `RDF.GRAPH EMPTY`

**Parameters:**
| Parameter | Type | Description |
|-----------|------|-------------|
| graph_name | String | Graph to clear |

**Return Value:**
- Array: `[nodes_deleted, relationships_deleted]`

**Example:**
```
RDF.GRAPH CLEAR temp_graph
→ 1) (integer) 500
   2) (integer) 1200
```

**Time Complexity:** O(N + E) where N is nodes, E is edges

---

## RDF.INSERT

Insert RDF data into a graph.

**Syntax:**
```
RDF.INSERT <graph_key> <data> [FORMAT <format>] [BASE <iri>] [ATOMIC]
```

**Parameters:**
| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| graph_key | String | Yes | Target graph |
| data | String | Yes | RDF data |
| FORMAT | String | No | Input format |
| BASE | String | No | Absolute IRI that relative IRIs refer to. RDFa needs it for a page that describes itself, unless the page has an absolute IRI in `<base href>` |
| ATOMIC | Flag | No | Transactional insert (limited size) |

`ATOMIC` writes everything in one transaction: if any triple fails, nothing is stored and the
reply is `[triples_parsed, 0, 1]`. The transaction is limited to 600 generated query lines,
roughly 150 subjects with one edge each. Larger input is rejected before writing. Without
`ATOMIC`, each subject is stored in one transaction and has a limit of 1,000 generated query lines.
Several subjects can share a transaction.
Split an oversized subject across requests only if separate commits are acceptable, and keep
type labels with their required properties. If clients rely on Cypher array properties, keep
each complete RDF list in one request and verify that the expected array was stored.

TriG and N-Quads preserve default and named graph statements separately.

**Formats:**
| Value | Description | MIME Type |
|-------|-------------|-----------|
| `turtle` | Turtle format | text/turtle |
| `ntriples` | N-Triples | application/n-triples |
| `nquads` | N-Quads | application/n-quads |
| `trig` | TriG | application/trig |
| `rdfxml` | RDF/XML | application/rdf+xml |
| `jsonld` | JSON-LD 1.1 | application/ld+json |
| `n3` | Notation3, as far as RDF can represent it | text/n3 |
| `rdfa` | HTML with RDFa 1.1 | text/html |

If FORMAT is omitted, auto-detection is used based on content. Notation3 is not detected and needs
`FORMAT n3`.

**Return Value:**
- Array: `[triples_parsed, statements_executed, errors]`, and for `n3` also the number of statements
  that are left out

**Errors:**
- `ERR Parse error at line N: message` - Syntax error
- `ERR Invalid URI: <uri>` - Malformed URI
- `ERR Graph not found` - Target graph doesn't exist
- `ERR ATOMIC insert is too large for one transaction ...` - Refused before any write

**Examples:**

Turtle format:
```
RDF.INSERT mykg '@prefix ex: <http://example.org/> . ex:a ex:b ex:c .'
→ 1) (integer) 1
   2) (integer) 1
   3) (integer) 0
```

Explicit format:
```
RDF.INSERT mykg '<http://example.org/a> <http://example.org/b> "value" .' FORMAT ntriples
→ 1) (integer) 1
   2) (integer) 1
   3) (integer) 0
```

Atomic insert:
```
RDF.INSERT mykg '@prefix ex: <http://example.org/> . ex:a ex:b ex:c . ex:d ex:e ex:f .' ATOMIC
→ 1) (integer) 2
   2) (integer) 2
   3) (integer) 0
```

**Time Complexity:** O(T) where T is number of triples

---

## RDF.BULK_INSERT

Set `RDF_BULK_INSERT_ALLOWED_DIR` in the server environment to enable file imports. The command accepts regular files inside that directory. Use a dedicated import directory containing only files that bulk-import users may read, with filesystem writes restricted to trusted operators.

Bulk import RDF data from a file.

**Syntax:**
```
RDF.BULK_INSERT <graph_key> <file_path> [FORMAT <format>] [BATCH <size>] [SKIP <lines>] [MAXERRORS <count>] [STOPONERROR]
```

**Parameters:**
| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| graph_key | String | Yes | Target graph |
| file_path | String | Yes | Path to file |
| FORMAT | String | No | File format (auto-detected if omitted) |
| BATCH | Integer | No | Triples to group, count and check for errors together (default: 1000) |
| SKIP | Integer | No | LF- or CRLF-terminated lines to skip in line-based input |
| MAXERRORS | Integer | No | Start no new batch once there are this many errors |
| STOPONERROR | Flag | No | Start no new batch after an error |

**Return Value:**
- Array: `[triples_parsed, statements_executed, errors, batches_processed, last_successful_line]`, and
  for `n3` also the number of statements that are left out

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

Blank nodes in TriG and N-Quads, including blank graph names, are scoped to one import. `SKIP`
on N-Quads is therefore refused before writing when a line after the skipped ones has a blank
node.

For a full rebuild, fix the cause and load a fresh graph from the RDF file and authoritative
sources for any other data the original graph held. Replaying Turtle into a partially populated
graph duplicates blank nodes because each load assigns fresh identities. Before the first write,
verify that the replacement's Valkey ACLs restrict access to authorized users, or build it in
isolation. Keep it protected throughout recovery. Pause writes to the original before the final
catch-up and keep them paused through verification and cutover. If you cannot pause writes,
reconcile all writes through the switch. Verify the replacement's data, FalkorDB constraints, and
access controls before switching clients.

After an error, `STOPONERROR` starts no new batch, and neither does `MAXERRORS` once its count is
reached. The batch in progress still finishes; after a line that cannot be parsed, it holds the
triples read before that line. The reply reports what was stored until then.

**Errors:**
- `ERR File not found: path` - File doesn't exist
- `ERR Permission denied: path` - Cannot read file
- `ERR Parse error in batch N` - Syntax error

**Example:**
```
RDF.BULK_INSERT mykg /data/dbpedia.nt FORMAT ntriples BATCH 50000
→ 1) (integer) 5000000
   2) (integer) 5000000
   3) (integer) 0
   4) (integer) 100
   5) (integer) 5000000
```

**Time Complexity:** O(T) where T is number of triples

---

## RDF.NAMESPACES

Manage namespace prefix mappings.

### RDF.NAMESPACES LIST

List all namespace prefixes.

**Syntax:**
```
RDF.NAMESPACES <graph_key> LIST
```

**Return Value:**
- Array of arrays: `[[prefix, uri], ...]`

**Example:**
```
RDF.NAMESPACES mykg LIST
→ 1) 1) "rdf"
      2) "http://www.w3.org/1999/02/22-rdf-syntax-ns#"
   2) 1) "foaf"
      2) "http://xmlns.com/foaf/0.1/"
```

---

### RDF.NAMESPACES ADD

Add a namespace mapping.

**Syntax:**
```
RDF.NAMESPACES <graph_key> ADD <prefix> <uri>
```

**Parameters:**
| Parameter | Type | Description |
|-----------|------|-------------|
| prefix | String | Short prefix (letters, digits, `_`) |
| uri | String | Full namespace URI |

**Return Value:**
- Simple string: `OK`

**Errors:**
- `ERR Invalid prefix` - Prefix contains invalid characters
- `ERR Invalid URI` - URI is malformed

**Example:**
```
RDF.NAMESPACES mykg ADD schema "http://schema.org/"
→ OK
```

---

### RDF.NAMESPACES REMOVE

Remove a namespace mapping.

**Syntax:**
```
RDF.NAMESPACES <graph_key> REMOVE <prefix>
```

**Aliases:** `DELETE`, `DEL`

**Return Value:**
- Simple string: `OK`

**Example:**
```
RDF.NAMESPACES mykg REMOVE temp
→ OK
```

---

## RDF.QUERY

Execute a SPARQL query.

**Syntax:**
```
RDF.QUERY <graph_key> <query> [FORMAT <format>] [TIMEOUT <ms>]
```

**Parameters:**
| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| graph_key | String | Yes | Graph to query |
| query | String | Yes | SPARQL query |
| FORMAT | String | No | Output format (default: json) |
| TIMEOUT | Integer | No | Timeout in milliseconds |

**Output Formats:**
| Format | Content-Type | Query Types |
|--------|--------------|-------------|
| `json` | application/sparql-results+json | SELECT, ASK |
| `xml` | application/sparql-results+xml | SELECT, ASK |
| `csv` | text/csv | SELECT |
| `tsv` | text/tab-separated-values | SELECT |

**Return Value:**
- String containing query results in specified format

Most queries do not block other clients. See [Queries at the Same Time](COMMANDS.md#queries-at-the-same-time).

**Errors:**
- `ERR Invalid SPARQL query: message` - Syntax error
- `ERR Query timeout` - Exceeded timeout
- `ERR Graph not found` - Graph doesn't exist

**Examples:**

SELECT query:
```
RDF.QUERY mykg 'PREFIX foaf: <http://xmlns.com/foaf/0.1/> SELECT ?name WHERE { ?p foaf:name ?name }'
→ {"head":{"vars":["name"]},"results":{"bindings":[{"name":{"type":"literal","value":"Alice"}}]}}
```

ASK query:
```
RDF.QUERY mykg 'ASK { ?s ?p ?o }'
→ {"boolean":true}
```

With timeout:
```
RDF.QUERY mykg 'SELECT * WHERE { ?s ?p ?o }' TIMEOUT 5000
```

**Time Complexity:** O(varies) depending on query complexity

---

## RDF.DELETE

Delete triples matching a pattern.

An explicit `<IRI>` is used verbatim. For bare `prefix:local` forms such as
`urn:example`, a registered namespace takes precedence; a denied lookup
is an error, not permission to fall back to the bare IRI.

**Syntax:**
```
RDF.DELETE <graph_key> <subject> <predicate> <object> [GRAPH <named_graph>] [ORPHANS]
```

**Parameters:**
| Parameter | Type | Description |
|-----------|------|-------------|
| graph_key | String | Graph to modify |
| subject | String | Subject URI or `*` wildcard |
| predicate | String | Predicate URI or `*` wildcard |
| object | String | Object (URI/literal) or `*` wildcard |
| GRAPH | String | Named graph filter |
| ORPHANS | Flag | Remove safely identifiable, disconnected endpoints of deleted relationships |

Cleanup preserves unmarked legacy and application nodes. The `__FalkorSemanticOwned` label and
property, and the `__FalkorSemanticTyped` and `__FalkorSemanticProperties` labels, are reserved,
and so is the `__FalkorSemanticKey` property.
Cleanup is limited to endpoints matched by the current delete query and runs within that graph
query. Shared literal nodes and unmarked legacy or application nodes are kept.

**Return Value:**
- Integer: number of relationships deleted; with `ORPHANS`, `[relationships_deleted, nodes_deleted]`

**Example:**
```
RDF.DELETE mykg '<http://example.org/alice>' '*' '*'
→ (integer) 5
```

**Time Complexity:** O(M) where M is matching triples

---

## Error Codes

| Error | Description |
|-------|-------------|
| `ERR Graph not found` | Specified graph doesn't exist |
| `ERR Graph already exists` | Cannot create duplicate graph |
| `ERR Invalid graph name` | Graph name has invalid characters |
| `ERR Parse error` | RDF syntax error |
| `ERR Invalid URI` | Malformed URI |
| `ERR Invalid SPARQL query` | SPARQL syntax error |
| `ERR Query timeout` | Query exceeded time limit |
| `ERR Invalid prefix` | Namespace prefix invalid |
| `ERR File not found` | Bulk insert file missing |
| `ERR Permission denied` | Cannot read file |
| `ERR Out of memory` | Insufficient memory |

---

## Data Types

### URI Format
```
<http://example.org/resource>
```

### Literal Formats
```
"plain string"
"string with language"@en
"typed value"^^<http://www.w3.org/2001/XMLSchema#integer>
```

### Blank Node Format
```
_:identifier
```

---

## See Also

- [SPARQL Reference](SPARQL.md) - Detailed SPARQL support
- [RDF Mapping](RDF_MAPPING.md) - Data model details
- [Examples](../examples/QUICKSTART.md) - Usage examples
