[![CI](https://github.com/FalkorDB/FalkorSemantic/actions/workflows/ci.yml/badge.svg)](https://github.com/FalkorDB/FalkorSemantic/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/FalkorDB/FalkorSemantic)](https://github.com/FalkorDB/FalkorSemantic/releases/latest)
[![License: AGPL](https://img.shields.io/badge/license-AGPL--v3-blue)](https://opensource.org/licenses/agpl-v3)
[![Codecov](https://codecov.io/gh/falkordb/FalkorSemantic/branch/main/graph/badge.svg)](https://codecov.io/gh/falkordb/FalkorSemantic)

# FalkorSemantic

A high-performance Redis module that extends [FalkorDB](https://www.falkordb.com/) with RDF and SPARQL capabilities, bridging the property graph and semantic web worlds.
 
## Overview

FalkorSemantic is a Redis module that enables semantic web data processing with FalkorDB. It provides:

- **RDF Data Support**: Store and manage RDF triples in FalkorDB's graph engine
- **SPARQL Queries**: Query your data using the standard semantic web query language
- **Multiple Formats**: Import RDF in Turtle, N-Triples, N-Quads, TriG, RDF/XML, JSON-LD, Notation3, and RDFa in HTML (named graph support is limited — see command docs for details)
- **High Performance**: Leverage FalkorDB's speed for semantic workloads
- **Tested against the W3C suite**: A subset of SPARQL 1.1 Query, measured on every pull request with official W3C evaluation tests. Not every feature is supported; [COMPLIANCE.md](COMPLIANCE.md) shows what passes, fails and is missing

## Architecture

The project is organized as a Cargo workspace with four main crates:

- **`parser`**: Parses RDF formats (Turtle, N-Triples, N-Quads, TriG, RDF/XML, JSON-LD, N3, RDFa) and SPARQL queries
- **`mapper`**: Maps RDF triples to FalkorDB graph structures and translates SPARQL to Cypher
- **`storage`**: Dictionary and namespace storage for efficient IRI handling
- **`module`**: Redis module that exposes RDF/SPARQL commands

```text
┌─────────────────────────────────────────────────────┐
│                   Redis Module API                   │
│         (RDF.INSERT, RDF.QUERY, etc.)                │
├─────────────────────────────────────────────────────┤
│  ┌─────────────────┐    ┌─────────────────────────┐ │
│  │     Parser      │    │        Mapper           │ │
│  │  ├─ RDF         │    │  ├─ RDF → Graph         │ │
│  │  │  (Turtle,    │    │  └─ SPARQL → Cypher     │ │
│  │  │   N-Triples, │    │                         │ │
│  │  │   N-Quads,   │    │                         │ │
│  │  │   TriG)      │    │                         │ │
│  │  └─ SPARQL      │    │                         │ │
│  └────────┬────────┘    └───────────┬─────────────┘ │
│           └──────────────┬──────────┘               │
├──────────────────────────┼──────────────────────────┤
│              FalkorDB Core (Cypher Engine)          │
├─────────────────────────────────────────────────────┤
│                        Redis                         │
└─────────────────────────────────────────────────────┘
```

## Quick Start

### Prerequisites

- Docker (recommended), or
- Rust 1.96 or later (for building from source)

### Installation

#### Using Docker (Recommended)

```bash
docker run -d --name falkorsemantic -p 6379:6379 falkordb/falkorsemantic:edge
```

This gives you FalkorDB with full RDF/SPARQL support on `localhost:6379`.

#### Building from Source

```bash
git clone https://github.com/FalkorDB/FalkorSemantic.git
cd FalkorSemantic
make docker-build
make docker-run
```

#### Building the Module Only

```bash
cargo build --release --package falkorsemantic-module
# Requires a running FalkorDB instance to load into
```

### Basic Usage

```bash
# Insert RDF data (format is auto-detected, or specify with FORMAT)
redis-cli RDF.INSERT mykg '
  @prefix ex: <http://example.org/> .
  @prefix foaf: <http://xmlns.com/foaf/0.1/> .
  
  ex:alice foaf:name "Alice" ;
           foaf:knows ex:bob .
  ex:bob foaf:name "Bob" .
'

# Query with SPARQL
redis-cli RDF.QUERY mykg '
  PREFIX foaf: <http://xmlns.com/foaf/0.1/>
  SELECT ?name ?friendName
  WHERE {
    ?person foaf:name ?name ;
            foaf:knows ?friend .
    ?friend foaf:name ?friendName .
  }
'
```

## SPARQL HTTP endpoint

The optional `falkorsemantic-http` process serves existing datasets through the
[SPARQL 1.1 Protocol](https://www.w3.org/TR/sparql11-protocol/), with queries at
`/datasets/<dataset>/sparql` and updates at `/datasets/<dataset>/update`, and their graphs through the
[Graph Store HTTP Protocol](https://www.w3.org/TR/sparql11-http-rdf-update/) at
`/datasets/<dataset>/data`. It is not started with the
module, so existing commands are unchanged when it is not running. Build it with
`cargo build --release -p falkorsemantic-http`; the Docker image also contains
it at `/usr/local/bin/falkorsemantic-http`. Run one process per listener.

### Configuration

Start it with `falkorsemantic-http /path/to/config.json`:

```json
{
  "bind": "127.0.0.1:8080",
  "redis_url": "redis://sparql-http:<password>@127.0.0.1:6379/",
  "users": {
    "alice": { "token_sha256": "<sha256 hex of alice's token>" },
    "ingest": { "token_sha256": "<sha256 hex of ingest's token>" }
  },
  "datasets": {
    "example": { "graph": "mykg", "read": ["alice"], "write": ["ingest"] },
    "other": { "graph": "another-graph", "read": [] }
  },
  "max_request_bytes": 1048576,
  "query_timeout_ms": 30000,
  "max_concurrent_queries": 16,
  "max_concurrent_uploads": 32,
  "max_connections": 256,
  "allow_writes": false,
  "public_url": "https://sparql.example.org"
}
```

- `datasets` maps each public dataset name to one graph key. Other names return
  404.
- `bind`, `max_request_bytes`, `query_timeout_ms`, `max_concurrent_queries`,
  `max_concurrent_uploads` and `max_connections` are optional and default to the
  values above. The default listener is loopback-only.
- `allow_writes` lets callers with a `write` grant change whole graphs, and run updates if they also have the
  `read` grant. It is `false`
  by default, and every write then returns 403.
- `public_url` is the URL clients use to reach the service, for example through
  a reverse proxy. The endpoint URL under it,
  `<public_url>/datasets/<dataset>/sparql`, is the base IRI of queries without a
  `BASE` declaration, as the SPARQL Protocol requires. It defaults to
  `http://<bind>`, or to `https://<bind>` with `tls`.
- `tls` makes the listener use [HTTPS](#https). Without it, the listener uses HTTP.
- Unknown fields and grants to undeclared users are configuration errors.
  Restrict access to the file, because `redis_url` can hold a password.

### Access control

Access is deny-by-default and keyed by caller and dataset. Every query needs the
dataset's `read` grant, and so does fetching a graph. `write` is a separate grant
for changing graphs: a caller with only `write` can replace, extend and delete whole graphs, but
cannot query, fetch or run [updates](#updates), which need both grants. A grant covers the
dataset's default and named graphs. Requests are authenticated and authorized
before the query is read. A missing or invalid credential returns 401 with a
`WWW-Authenticate` challenge, and a caller without the grant gets 403.

Callers send a token as `Authorization: Bearer <token>`, or as the password of
HTTP Basic authentication with their user name. Tokens must be random secrets
of 32 to 1024 characters; others are refused, so ordinary passwords cannot
be used. Store only the token's SHA-256 digest. For example:

```sh
token=$(openssl rand -hex 32)
printf %s "$token" | sha256sum   # token_sha256
```

Behind a trusted reverse proxy that authenticates callers itself, name the
header that carries the user and the proxy's addresses:

```json
"trusted_proxy": { "header": "x-remote-user", "addresses": ["127.0.0.1"] }
```

The header is trusted only from those peer addresses and ignored from every
other address. The proxy must overwrite it on every request; a request with more
than one value is refused. Every process that can connect from a listed address
can name any user, so list loopback only when no untrusted local users or
processes share the host. Users without
`token_sha256` can then be identified only by the proxy.

These grants apply even though every request uses the single Valkey account in
`redis_url`. Give that account the least privilege it needs: only read
commands, on only the mapped keys, for example
`ACL SETUSER sparql-http on >password ~mykg ~another-graph +rdf.query +graph.ro_query`.
FalkorDB declares `GRAPH.RO_QUERY`'s key as read-write, so `%R~` key patterns
are not sufficient. With `allow_writes` the account also needs
`~rdf:graphs +rdf.update +graph.query +sismember +sadd +multi +exec +exists`.

### HTTPS

By default, the listener uses HTTP, which sends tokens and data in plain text. For access from other
machines, use one of these, and do not expose Valkey to untrusted networks.

**HTTPS without a proxy:** add the certificate and its private key as PEM files:

```json
"bind": "0.0.0.0:8443",
"tls": { "certificate": "/etc/falkorsemantic/fullchain.pem", "key": "/etc/falkorsemantic/privkey.pem" },
"public_url": "https://sparql.example.org:8443"
```

- `certificate` has the certificate of the server first, then the intermediate ones. `key` must not have a
  password. Only the user that runs the server should be able to read it.
- If a file is missing or invalid, or if the key does not belong to the certificate, the server does not start.
- The files are read once. Restart the server after you renew the certificate.
- The address in `bind` then only answers HTTPS, with TLS 1.2 or 1.3. Set `public_url` to the name in the
  certificate, because the address in `bind` is usually not the one that clients use.

**Behind a reverse proxy:** leave out `tls`, keep `bind` on a loopback address, let the proxy handle HTTPS,
and set `public_url` to the URL of the proxy. The proxy can also [authenticate the callers](#access-control).

### Queries

```sh
curl -G 'http://127.0.0.1:8080/datasets/example/sparql' \
  -H "Authorization: Bearer $token" \
  -H 'Accept: application/sparql-results+json' \
  --data-urlencode 'query=SELECT ?s ?o WHERE { ?s <http://example.org/knows> ?o } LIMIT 10'
```

All three query forms are supported: GET with `query`, POST with an
`application/x-www-form-urlencoded` body, and POST with an
`application/sparql-query` body. The `Accept` header selects the result format:

| Query | Media types (first is the default) |
|-------|------------------------------------|
| SELECT | `application/sparql-results+json`, `application/sparql-results+xml`, `text/csv`, `text/tab-separated-values` |
| ASK | `application/sparql-results+json`, `application/sparql-results+xml` |
| CONSTRUCT, DESCRIBE | `text/turtle`, `application/rdf+json`, `application/rdf+xml` |

Responses are always UTF-8, so a range whose `charset` is not `utf-8` does not
match. If the client accepts none of these, the endpoint returns 406. RDF/XML cannot represent
every graph; the client then gets the next format that it accepts, or 406. Methods other
than GET and POST return 405 with `Allow: GET, POST`.

`FROM` and `FROM NAMED`, or the parameters `default-graph-uri` and `named-graph-uri`, choose
among the [named graphs](docs/reference/SPARQL.md#named-graphs) of the dataset in the URL. With one of the parameters, all
clauses of the query are ignored, as SPARQL requires. A graph that this dataset does not have is empty: no
request can read another dataset, and nothing is downloaded.

The following are rejected with 400 before execution:
- SPARQL Update, which has [its own URL](#updates). `application/sparql-update` bodies return 415.
- A `default-graph-uri` or `named-graph-uri` that is not an absolute IRI.
- Queries or parameters that are not valid UTF-8 once percent-decoded, and
  request bodies that cannot be read.
- Queries that `RDF.QUERY` cannot parse or translate, such as `SERVICE` with an endpoint that
  is not allowed. With `SERVICE SILENT`, such a query runs, and the clause gives no values.

Other errors:
- 413: the request (method, URI, headers and body) exceeds `max_request_bytes`.
- 408: the body is not received within `query_timeout_ms`. Connections whose
  request headers or TLS handshake take longer than `query_timeout_ms` (at most 30 seconds) are
  closed.
- 504: a query exceeds `query_timeout_ms`.
- 503: `max_concurrent_uploads` request bodies are already being received, or
  `max_concurrent_queries` queries are already being parsed or run. At most half of them can have a
  `SERVICE` clause. An upload
  does not hold a query slot. A query keeps its slot until its response has
  been written to the connection (apart from a bounded write buffer), so
  buffered results are bounded by `max_concurrent_queries`. A
  query that timed out keeps its slot until Valkey answers, or for at most 2
  seconds past its deadline, after which the connection is replaced.

Each query that runs has its own connection to Valkey, and idle connections are kept for later ones. So
Valkey's `maxclients` must allow at least `max_concurrent_queries` connections for the server.

Beyond `max_connections` open connections, new ones wait to be accepted. A
connection is closed if the client does not read its response for
`query_timeout_ms` (at most 30 seconds), so clients that stop reading cannot
hold connections.

### Updates

`/datasets/<dataset>/update` runs SPARQL Update, if `allow_writes` is set. Callers need the `read` and the
`write` grant, because what an update reads can decide whether it succeeds:

```sh
curl 'http://127.0.0.1:8080/datasets/example/update' \
  -H "Authorization: Bearer $token" \
  --data-urlencode 'update=INSERT DATA { <http://example.org/a> <http://example.org/knows> <http://example.org/b> }'
```

Send a POST with the parameter `update` in an `application/x-www-form-urlencoded` body, or with an
`application/sparql-update` body. Success is 204 without a body. The limits and errors of queries apply.

- `using-graph-uri` and `using-named-graph-uri` choose the graphs that `WHERE` matches, like `USING` and
  `USING NAMED`. With one of them, the update cannot have `USING`, `WITH`, `ADD`, `COPY` or `MOVE`.
- An update can only read and change the dataset in the URL.
- A request with an `Origin` other than that of `public_url` needs a Bearer token, or gets 403. Browsers send the
  password of Basic authentication, or the session of a trusted proxy, also with forms of other sites.
- `LOAD` only gets documents that the operator of the server allows with `RDF_REMOTE_DOCUMENTS`, see
  [Loading Documents](docs/reference/SPARQL.md#loading-documents). Another document is an error 400 before anything is
  changed. If a document cannot be loaded, the answer is 502, and nothing is changed either. With
  `LOAD SILENT`, neither is an error: that operation does nothing, and the others run.
- An update is not one transaction. If an operation fails, the changes before it stay. The message has the number
  of the step that failed: an operation is one step, but `COPY` is two and `MOVE` three, and `ADD`, `COPY` and
  `MOVE` from a graph to itself are none. `CREATE` of a graph that exists returns 409, and other failures 502
  or 504.
- An update that returns 504 without the number of a step can still complete.

### Graphs

`/datasets/<dataset>/data` reads and changes whole graphs. Select one with
`?default` or `?graph=<absolute IRI, percent-encoded>`:

```sh
graph='http://127.0.0.1:8080/datasets/example/data?graph=http%3A%2F%2Fexample.org%2Fpeople'
curl -X PUT "$graph" -H "Authorization: Bearer $write_token" \
  -H 'Content-Type: text/turtle' --data-binary @people.ttl
curl "$graph" -H "Authorization: Bearer $token" -H 'Accept: application/n-triples'
```

| Method | Grant | Effect | Success |
|--------|-------|--------|---------|
| GET, HEAD | `read` | Returns the graph | 200 |
| PUT | `write` | Replaces the graph, or changes nothing if it fails | 201 if the graph is new, else 204 |
| POST | `write` | Adds the statements to the graph | 201 if the graph is new, else 204 |
| DELETE | `write` | Removes all statements of the graph | 204 |

Uploads are `text/turtle`, `application/n-triples` or `application/rdf+xml`; other
types return 415. Relative IRIs resolve against the IRI of the graph, or against the
request URL for the default graph. Downloads are Turtle or N-Triples. The
limits and errors of queries apply, and `max_request_bytes` also limits an
upload.

- A named graph exists as long as it has statements, and the default graph as long
  as the dataset's graph key exists. Fetching or deleting a graph that does not
  exist returns 404.
- PUT copies the dataset's graph key, so its time and memory grow with the whole
  dataset. See `ATOMIC` in the [command reference](docs/reference/COMMANDS.md).
- POST is not one transaction. If it fails, some statements can be stored.
  Repeating it is safe unless the document has blank nodes, which are new in
  each request.
- A write that returns 504 can still complete. The time to insert grows faster than
  the number of new statements (#226), so raise `query_timeout_ms` before you upload
  many thousands at once.
- A graph of more than 100,000 statements or 16 MiB cannot be fetched at once.
  Use the query endpoint for parts of it.
- Not supported: identifying a graph by the request URL itself, and POST to the
  store without a graph, which would create one with a new IRI.

## Commands

### RDF.INSERT

Insert RDF triples into a graph. The first successful write registers the graph for
`RDF.GRAPH LIST`, `RDF.DELETE`, and `RDF.GRAPH DROP`. The `rdf:graphs` key is reserved for
the registry and must be absent or a set. Non-empty inserts require permission
to run `SISMEMBER` on `rdf:graphs`; the first write also requires `SADD` permission
on that key. Missing registry permissions are rejected before graph data is
written. `ATOMIC` covers the graph statements, not the subsequent registry
update; if registration fails after the write, the command reports that data was
written. `RDF.BULK_INSERT` does not automatically register graphs, and existing
graphs are not backfilled.

```
RDF.INSERT <graph> <data> [FORMAT <format>] [ATOMIC] [SKOLEMIZE <base>]
```

| Argument | Description |
|----------|-------------|
| `graph` | Name of the target graph |
| `data` | RDF data as a string |
| `FORMAT` | Optional format: `turtle`, `ntriples`, `nquads`, `trig`, `rdfxml`, `jsonld`, `n3`, `rdfa` (auto-detected if omitted, see the [patterns](docs/reference/COMMANDS.md#supported-formats)). RDF/XML that starts with another element than `<rdf:RDF` and has no XML declaration needs `FORMAT rdfxml`. |
| `BASE` | Optional IRI of the document, which relative IRIs in it refer to |
| `ATOMIC` | Optional flag to execute all inserts as a single transaction (limited size, see below) |
| `SKOLEMIZE` | Optional base IRI: store blank nodes as IRIs that are the same in each import, see [Stable Blank Nodes](docs/reference/COMMANDS.md#stable-blank-nodes) |

`ATOMIC` writes everything in one transaction: if any triple fails, nothing is stored and the
reply is `[triples_parsed, 0, 1]`. The transaction is limited to 600 generated query lines,
roughly 150 subjects with one edge each. Each element of an RDF list counts as a subject. Larger input is rejected before writing. Without
`ATOMIC`, each subject is stored in one transaction and has a limit of 1,000 generated query lines.
Several subjects can share a transaction.
Split an oversized subject across requests only if separate commits are acceptable, and keep
type labels with their required properties. If clients rely on Cypher array properties, keep
each complete RDF list in one request and verify that the expected array was stored.

TriG and N-Quads preserve default and named graph membership within the target
FalkorDB key. An identical statement is stored once per graph, not once per
dataset. Named statements are stored on `rdf:named` relationships with a
`predicate` and `graph` property; they do not populate default-graph Cypher node
properties or labels. Use `RDF.DELETE ... GRAPH <name>` with the raw graph IRI
(without angle brackets) to delete from one named graph. `RDF.DELETE` needs a
registered dataset; for `RDF.BULK_INSERT`, create it with `RDF.GRAPH CREATE`
first. SPARQL reads
named graphs with `GRAPH`, `FROM` and `FROM NAMED`. Empty TriG blocks do not create
standalone graph entries.

**Example:**
```bash
RDF.INSERT mykg '
<http://example.org/alice> <http://xmlns.com/foaf/0.1/name> "Alice" .
<http://example.org/alice> <http://xmlns.com/foaf/0.1/age> "30"^^<http://www.w3.org/2001/XMLSchema#integer> .
'
```

### RDF.BULK_INSERT

Set `RDF_BULK_INSERT_ALLOWED_DIR` in the server environment to enable file imports. The command accepts regular files inside that directory. Use a dedicated import directory containing only files that bulk-import users may read, with filesystem writes restricted to trusted operators.

Bulk insert RDF data from a file.

```
RDF.BULK_INSERT <graph> <file_path> [FORMAT <format>] [BATCH <size>] [SKIP <lines>] [MAXERRORS <count>] [STOPONERROR]
```

| Argument | Description |
|----------|-------------|
| `graph` | Name of the target graph |
| `file_path` | Path to the RDF file |
| `FORMAT` | Optional format (auto-detected from extension if omitted) |
| `BATCH` | Triples to group, count and check for errors together (default: 1000) |
| `SKIP` | Number of LF- or CRLF-terminated lines to skip in line-based input |
| `MAXERRORS` | Start no new batch once there are this many errors (default: unlimited) |
| `STOPONERROR` | Start no new batch after an error |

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
stays in one batch with that reference, even when the batch exceeds `BATCH`, because the array
property needs the complete list. Every other quad stays in the batch it would have had without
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

For a full rebuild, fix the cause and load a fresh graph from the RDF file and authoritative
sources for any other data the original graph held. Replaying Turtle into a partially populated
graph duplicates blank nodes because each load assigns fresh identities. The same
applies to TriG and N-Quads. Before the first write,
verify that the replacement's Valkey ACLs restrict access to authorized users, or build it in
isolation. Keep it protected throughout recovery. Pause writes to the original before the final
catch-up and keep them paused through verification and cutover. If you cannot pause writes,
reconcile all writes through the switch. Verify the replacement's data, FalkorDB constraints, and
access controls before switching clients.

After an error, `STOPONERROR` starts no new batch, and neither does `MAXERRORS` once its count is
reached. The batch in progress still finishes; after a line that cannot be parsed, it holds the
triples read before that line. The reply reports what was stored until then.

N-Quads stream in line-based batches; TriG is parsed in full before writes. Each
TriG or N-Quads import scopes blank nodes (including blank graph names) to that
import, across all its batches. Because a resumed import cannot reconnect blank
nodes stored by an earlier attempt, `SKIP` on N-Quads is refused before writing
when any line after the skipped ones has a blank node; reload the whole file into
a fresh graph instead.

**Example:**
```bash
RDF.BULK_INSERT dbpedia /data/dbpedia.nt FORMAT ntriples BATCH 50000
```

### RDF.PARSE

Check RDF data without storing it:

```
RDF.PARSE <data> [FORMAT <format>] [BASE <iri>]
```

It returns `OK`, or the error that `RDF.INSERT` would give for the data.

### RDF.QUERY

Execute a SPARQL query against an existing graph. Queries do not create missing graphs.

```text
RDF.QUERY <graph> <query> [FORMAT <format>] [TIMEOUT <ms>] [DESKOLEMIZE <base>] [FROM <iri> ...] [FROM_NAMED <iri> ...]
```

| Argument | Description |
|----------|-------------|
| `graph` | Name of the graph to query |
| `query` | SPARQL query string |
| `FORMAT` | SELECT/ASK: `json` (default), `xml`, `csv`, `tsv`. CONSTRUCT/DESCRIBE: `turtle` (default, alias `ttl`), `rdf+json` (alias `rdfjson`) or `rdf+xml` (alias `rdfxml`). |
| `TIMEOUT` | Query timeout in milliseconds |
| `DESKOLEMIZE` | For `CONSTRUCT` and `DESCRIBE`: return the IRIs that `SKOLEMIZE` with this base made as blank nodes |
| `FROM`, `FROM_NAMED` | Named graphs that replace all `FROM` and `FROM NAMED` clauses of the query |

Most queries run at the same time and do not block other clients. See
[Queries at the Same Time](docs/reference/COMMANDS.md#queries-at-the-same-time).

`SELECT` results are buffered and serialized into a single reply, not streamed. Narrow the `WHERE`
clause or use SPARQL `LIMIT` to reduce the number of rows returned.

`CONSTRUCT` returns an RDF graph from the default dataset graph. `GRAPH`, `FROM` and `FROM NAMED` read named graphs. Use a subquery for aggregates.
`DESCRIBE` returns the statements of each resource in the default dataset graph. If one leads to a blank node, the statements of that node are included too, and so on. It has the limits of `CONSTRUCT` and of [property paths](#property-paths), because it follows a path over blank nodes. If the pattern uses a random value such as `RAND()`, that path starts at every node of the graph, so a large graph can exceed these limits.
CONSTRUCT rejects more than 100,000 template instantiations or 16 MiB of instantiated term data or serialized output. Narrow the `WHERE` clause, use `LIMIT`, or reduce the template if the query exceeds a limit. The query timeout also covers template expansion and serialization.

**Example:**
```bash
RDF.QUERY mykg '
  PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
  SELECT ?class (COUNT(?s) AS ?count)
  WHERE { ?s rdf:type ?class }
  GROUP BY ?class
  ORDER BY DESC(?count)
  LIMIT 10
' FORMAT json
```

### RDF.UPDATE

Execute a SPARQL Update request.

```bash
RDF.UPDATE <graph> <update> [TIMEOUT <ms>] [ATOMIC] [CREATE] [USING <iri> ...] [USING_NAMED <iri> ...]
```

The result is `[operations, statements_deleted, statements_inserted]`. All operations are
supported. `LOAD` only gets documents that the operator of the server allows. With `ATOMIC`, an update that fails changes nothing. With `CREATE`,
a graph that does not exist is created even if the update inserts nothing. `USING` and `USING_NAMED` are the
named graphs that all `WHERE` patterns match. See the
[SPARQL reference](docs/reference/SPARQL.md#sparql-11-update) for details.

**Example:**
```bash
RDF.UPDATE mykg '
PREFIX ex: <http://example.org/>
DELETE { ?s ex:status "new" } INSERT { ?s ex:status "active" } WHERE { ?s ex:status "new" }
'
```

### RDF.DELETE

Delete triples matching a pattern. Use `*` as a wildcard.

```
RDF.DELETE <graph> <subject> <predicate> <object> [GRAPH <named_graph>] [ORPHANS]
```

| Argument | Description |
|----------|-------------|
| `graph` | Name of the target graph |
| `subject` | Subject IRI, blank node, or `*` wildcard |
| `predicate` | Predicate IRI or `*` wildcard |
| `object` | Object IRI, literal, or `*` wildcard |
| `GRAPH` | Optional: match only statements in the named graph. Pass the raw graph IRI or the stored blank graph identifier. Omit to match across all graphs in the key |
| `ORPHANS` | Optional: remove safely identifiable, disconnected endpoints of deleted relationships |

Quoted literal arguments use RDF escapes (such as `\"`, `\n`, and `\\`).
Use `\\` in the argument to match a literal backslash.

The result is the number of RDF relationships deleted, or
`[relationships_deleted, nodes_deleted]` with `ORPHANS`. For data imported
with projection metadata, deleting a literal updates its Cypher property
and deleting an `rdf:type` statement removes its label when no surviving
statement needs it. Re-import older RDF into a fresh graph to rebuild this
metadata; deletion cannot infer RDF statements from legacy properties or labels.

Cleanup preserves nodes without RDF ownership markers, including existing nodes created before
ownership tracking. The `__FalkorSemanticOwned` label and property, and the
`__FalkorSemanticTyped` and `__FalkorSemanticProperties` labels, are reserved,
and so is the `__FalkorSemanticKey` property.
Cleanup is limited to endpoints of relationships matched by the current delete query and runs
within that graph query. Shared literal nodes and unmarked legacy or application nodes are kept.

**Example:**
```bash
# Delete all triples about alice
RDF.DELETE mykg "<http://example.org/alice>" "*" "*"

# Delete and clean up orphaned nodes
RDF.DELETE mykg "<http://example.org/alice>" "*" "*" ORPHANS
```

### RDF.NAMESPACES

Manage namespace prefixes.

```
RDF.NAMESPACES <graph> LIST
RDF.NAMESPACES <graph> ADD <prefix> <uri>
RDF.NAMESPACES <graph> REMOVE <prefix>
```

### RDF.GRAPH

Manage RDF graphs.

```
RDF.GRAPH LIST
RDF.GRAPH CREATE <graph>
RDF.GRAPH DROP <graph>
RDF.GRAPH CLEAR <graph>
```

### Valkey ACLs

Grant callers the RDF commands and dataset graph keys they need. Module calls
also use the caller’s Valkey ACLs. For example, running `RDF.QUERY` requires
`GRAPH.RO_QUERY` and the key permissions that FalkorDB requires for that command.
FalkorDB 6.2 and 6.4 advertise `GRAPH.RO_QUERY` as requiring read/write key permissions.
Inserts and `RDF.GRAPH CREATE` and `CLEAR` require `GRAPH.QUERY` and
read/write access to the graph. Native command grants also allow direct use:
`GRAPH.RO_QUERY` can read native properties not exposed through RDF, and
`GRAPH.QUERY` allows Cypher writes. Registry commands can access membership in
the shared `rdf:graphs` set, and `SCAN` can enumerate key names. Do not grant
these to roles that need those capabilities hidden; `RDF.GRAPH LIST` itself
returns only graphs the caller may query.

Native `GRAPH.DELETE` does not clean up the RDF registry or namespaces. If a
dataset is deleted natively, clean up with `RDF.GRAPH DROP` before reusing its
name. After reuse, `DROP` would delete the replacement graph too.

For namespace delegation, grant exact mapping keys (`rdf:ns:<graph>:<prefix>`).
Escape literal `*`, `?`, `[`, `]`, and `\` with a backslash in ACL key patterns.
For example, pass `'~rdf:ns:a\*b:rdf'` as a single shell argument to grant the
`rdf` mapping of graph `a*b`. A wildcard for one graph can also match a
different graph whose name extends it with a colon.

Reserve `rdf:graphs` and the `rdf:ns:` key prefix for module
metadata, including when creating datasets through native FalkorDB commands.
Do not delegate namespace writes if a dataset uses a metadata key: Valkey
grants apply to the physical key regardless of the value's type.

In `RDF.DELETE`, a bare term like `urn:example` or
`mailto:a@example.org` first looks up the prefix. A missing mapping permits
literal IRI fallback; a denied lookup returns an error. Use an explicit
`<urn:example>` or `<mailto:a@example.org>` to select the exact IRI without a
namespace lookup. Before upgrading, wrap any bare literal IRIs in angle
brackets in delete jobs, including terms such as `http:example` that were
previously taken literally but can now match a registered prefix.

## SPARQL Support

FalkorSemantic supports a subset of SPARQL 1.1 Query. The tables below list features. For
measured results, see [COMPLIANCE.md](COMPLIANCE.md): it reports the W3C SPARQL 1.0, 1.1 and 1.2
query evaluation tests, except those for inference and result formats, separately from
the project's own syntax cases.

### Query Forms

| Form | Status | Notes |
|------|--------|-------|
| SELECT | ✅ | Including DISTINCT, ORDER BY, LIMIT/OFFSET |
| ASK | ✅ | Full support |
| CONSTRUCT | ✅ | Reads default and named graphs; Turtle or RDF/JSON output |
| DESCRIBE | ✅ | Statements of each resource and of the blank nodes they lead to |

### Graph Patterns

| Feature | Status | Notes |
|---------|--------|-------|
| Basic Graph Patterns | ✅ | |
| OPTIONAL | ✅ | |
| UNION | ✅ | At the top level and inside other patterns |
| MINUS | ✅ | |
| FILTER | ✅ | See supported functions below |
| BIND | ✅ | Variable tracked via Extend pattern |
| VALUES | ✅ | Single-variable and multi-variable support |
| Subqueries | ✅ | |
| Named Graphs (GRAPH) | ✅ | `GRAPH <iri>` and `GRAPH ?g` |
| Dataset (FROM, FROM NAMED) | ✅ | Named graphs of the queried key |

### Property Paths

A `*`, `+` or `?` path can read at most 1,000,000 statements, and all of them in a query can connect 1,000,000 pairs of nodes, so give one end of a path in a large graph.

| Path | Syntax | Status |
|------|--------|--------|
| Sequence | a/b | ✅ |
| Alternative | a\|b | ✅ |
| Inverse | ^a | ✅ |
| Zero-or-more | a* | ✅ |
| One-or-more | a+ | ✅ |
| Zero-or-one | a? | ✅ |
| Negated set | !a | ✅ |

### Functions & Expressions

| Feature | Status | Notes |
|---------|--------|-------|
| Comparison (=, !=, <, >, <=, >=) | ✅ | |
| Logical (&&, \|\|, !) | ✅ | |
| Arithmetic (+, -, *, /) | ✅ | Including unary plus/minus |
| `STR`, `IRI`, `BNODE`, `STRDT`, `STRLANG`, `STRLANGDIR` | ✅ | |
| `BOUND`, `IF`, `COALESCE` | ✅ | |
| `STRLEN`, `UCASE`, `LCASE` | ✅ | |
| `STRSTARTS`, `STRENDS`, `CONTAINS` | ✅ | |
| `STRBEFORE`, `STRAFTER`, `REGEX` | ✅ | |
| `SUBSTR`, `CONCAT`, `REPLACE` | ✅ | |
| `LANG`, `LANGMATCHES`, `DATATYPE`, `LANGDIR`, `hasLANGDIR` | ✅ | |
| `isIRI`, `isBlank`, `isLiteral`, `isNumeric` | ✅ | |
| `TRIPLE`, `SUBJECT`, `PREDICATE`, `OBJECT`, `isTRIPLE`, `hasLANG` | ✅ | SPARQL 1.2, with [triple terms](docs/reference/SPARQL.md#triple-terms) (RDF-star) |
| `ENCODE_FOR_URI`, `MD5`, `SHA1`, `SHA256`, `SHA384`, `SHA512` | ✅ | With [limits](docs/reference/SPARQL.md#hash-functions) |
| `ABS`, `CEIL`, `FLOOR`, `ROUND` | ✅ | |
| `YEAR`, `MONTH`, `DAY`, `HOURS`, `MINUTES`, `SECONDS`, `TZ`, `TIMEZONE`, `NOW` | ✅ | |
| `EXISTS` / `NOT EXISTS` | ✅ | |
| `IN` / `NOT IN` | ✅ | |
| `COUNT`, `SUM`, `AVG`, `MIN`, `MAX`, `GROUP_CONCAT`, `SAMPLE` | ✅ | Including `DISTINCT` |
| `GROUP BY` / `HAVING` | ✅ | |

## RDF to Graph Mapping

FalkorSemantic maps RDF triples to FalkorDB's property graph model:

| RDF | FalkorDB |
|-----|----------|
| Subject (IRI) | Node with `:Resource` label, `uri` property |
| Subject (Blank Node) | Node with `:BlankNode` label, `uri` property |
| Predicate | Edge with label (local name) |
| Object (IRI) | Node with `:Resource` label |
| Object (Literal) | Property on subject node and predicate edge to a `:Literal` node |
| rdf:type | Additional node label |

**Example:**

```turtle
# RDF (Turtle)
ex:alice a foaf:Person ;
         foaf:name "Alice" ;
         foaf:knows ex:bob .
```

```cypher
// FalkorDB equivalent
CREATE (alice:Resource:Person {uri: 'http://example.org/alice', name: 'Alice'})
CREATE (bob:Resource {uri: 'http://example.org/bob'})
CREATE (name:Literal {value: 'Alice', datatype: 'http://www.w3.org/2001/XMLSchema#string'})
CREATE (alice)-[:name {predicate: 'http://xmlns.com/foaf/0.1/name'}]->(name)
CREATE (alice)-[:knows {predicate: 'http://xmlns.com/foaf/0.1/knows'}]->(bob)
```

## Development

### Building

```bash
# Build all crates
cargo build

# Build specific crate
cargo build --package falkorsemantic-parser

# Build release version
cargo build --release
```

### Testing

```bash
# Run unit tests
cargo test --workspace

# Run the live behaviour gate, as CI does (requires Docker)
make test-integration
```

The live behaviour gate builds the module, loads it with FalkorDB in a container of its own and
checks exact insert, query and delete results. See
[Live behaviour gate](CONTRIBUTING.md#live-behaviour-gate).

On Linux, `bash scripts/run-coverage.sh` runs the same gate once against an
instrumented module and combines its profile with workspace unit-test profiles
in `target/coverage/lcov.info`. It requires Docker, `flock`, `timeout`, Rust
nightly with `llvm-tools-preview`, and `cargo-llvm-cov` 0.9.4 or later. The
report excludes test source. Keep new inline unit-test modules annotated with
`#[cfg_attr(coverage_nightly, coverage(off))]`.

If interrupted, identify leftover containers from this checkout with
`docker ps -a --filter "label=com.falkordb.falkorsemantic.coverage-worktree=$PWD"`.
Remove a confirmed leftover with
`flock -n target/.coverage.lock docker rm --force --volumes <container-id>`.

### Code Quality

```bash
# Format code
cargo fmt --all

# Run linter
cargo clippy --workspace -- -D warnings

# Security audit
cargo audit
```

## Project Structure

```
FalkorSemantic/
├── parser/              # RDF and SPARQL parsing
│   ├── src/
│   │   ├── rdf/        # RDF data types and parsers
│   │   │   ├── serializer/ # RDF serialization
│   │   │   └── ...     # IRIs, literals, triples, namespaces
│   │   ├── sparql/     # SPARQL query parser
│   │   ├── formats/    # Format readers (N-Triples, TriG, Turtle)
│   │   ├── results/    # SPARQL result serializers (JSON, XML, CSV, TSV)
│   │   └── export/     # RDF export utilities
│   └── Cargo.toml
├── mapper/              # Graph mapping and query translation
│   ├── src/
│   │   ├── graph/      # RDF to FalkorDB graph mapping
│   │   └── query/      # SPARQL to Cypher translation
│   └── Cargo.toml
├── storage/             # Storage utilities (dictionary, namespace, cache)
│   └── Cargo.toml
├── module/              # Redis module implementation
│   ├── src/
│   │   └── commands/   # RDF.* command handlers
│   └── Cargo.toml
├── tests-e2e/           # End-to-end tests
├── tests-compliance/    # Syntax cases, W3C test files and the compliance report
├── scripts/             # Utility scripts
├── .github/workflows/   # CI/CD pipelines
├── Dockerfile           # Production Docker image
├── docker/              # Docker entrypoint scripts
└── Cargo.toml          # Workspace configuration
```

## Client Examples

### Python

```python
import redis
import json

r = redis.Redis(host='localhost', port=6379)

# Insert data
r.execute_command('RDF.INSERT', 'mykg', '''
    @prefix ex: <http://example.org/> .
    ex:product1 ex:name "Widget" ; ex:price 29.99 .
''')

# Query
result = r.execute_command('RDF.QUERY', 'mykg', '''
    PREFIX ex: <http://example.org/>
    SELECT ?name ?price WHERE {
        ?product ex:name ?name ; ex:price ?price .
    }
''')
print(json.loads(result))
```

### Node.js

```javascript
import { createClient } from 'redis';

const client = createClient();
await client.connect();

await client.sendCommand(['RDF.INSERT', 'mykg', `
  @prefix schema: <http://schema.org/> .
  <http://example.org/event1> a schema:Event ;
    schema:name "Tech Conference" .
`]);

const result = await client.sendCommand(['RDF.QUERY', 'mykg', `
  PREFIX schema: <http://schema.org/>
  SELECT ?name WHERE { ?e schema:name ?name }
`]);
console.log(JSON.parse(result));
```

## Roadmap

- [x] Project structure and CI/CD
- [x] RDF parser implementation (Turtle, N-Triples, N-Quads, TriG, RDF/XML, JSON-LD, N3, RDFa)
- [x] RDF to graph mapping
- [x] SPARQL parser integration
- [x] SPARQL to Cypher translation
- [x] Core Redis commands (INSERT, QUERY, DELETE)
- [x] Property paths
- [x] Aggregates and GROUP BY
- [ ] Performance optimization
- [x] SPARQL Update
- [x] RDFS inference and some OWL rules ([`RDF.INFER`](docs/reference/COMMANDS.md#rdfinfer))
- [x] SHACL Core validation ([`RDF.VALIDATE`](docs/reference/COMMANDS.md#rdfvalidate))
- [x] Export of whole datasets as N-Quads ([`RDF.EXPORT`](docs/reference/COMMANDS.md#rdfexport))

## Contributing

We welcome contributions! Please see [CONTRIBUTING.md](CONTRIBUTING.md) for details on:

- Development setup
- Coding standards
- Testing requirements
- Pull request process

## License

This project is licensed under the GNU Affero General Public License v3.0 - see the [LICENSE](LICENSE) file for details.

## Acknowledgments

- Built with [valkey-module](https://crates.io/crates/valkey-module) using its Redis Module API compatibility feature
- Designed to work with [FalkorDB](https://github.com/FalkorDB/FalkorDB)
- SPARQL parsing via [spargebra](https://crates.io/crates/spargebra)
- RDF parsing via [oxttl](https://crates.io/crates/oxttl), [oxrdfxml](https://crates.io/crates/oxrdfxml), [oxjsonld](https://crates.io/crates/oxjsonld) and [html5ever](https://crates.io/crates/html5ever)

## Support

- **Issues**: [GitHub Issues](https://github.com/FalkorDB/FalkorSemantic/issues)
- **Discussions**: [GitHub Discussions](https://github.com/FalkorDB/FalkorSemantic/discussions)
- **Documentation**: [Wiki](https://github.com/FalkorDB/FalkorSemantic/wiki)

## Docker Image

The production Docker image is published to Docker Hub as [`falkordb/falkorsemantic`](https://hub.docker.com/r/falkordb/falkorsemantic).

| Tag | Description |
|-----|-------------|
| `edge` | Latest build from `main` branch |
| `x.y.z` | Specific release version |
| `latest` | Most recent tagged release |

```bash
docker run -d --name falkorsemantic -p 6379:6379 falkordb/falkorsemantic:edge
```

## CI/CD

The project uses GitHub Actions for continuous integration:

- ✅ Build verification on stable, beta, and nightly Rust
- ✅ Automated testing
- ✅ Code formatting checks
- ✅ Linting with Clippy
- ✅ Security audits
- ✅ Docker image build and publish

See the [CI workflow](.github/workflows/ci.yml) and [Docker workflow](.github/workflows/docker.yml) for details.
