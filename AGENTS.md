# FalkorSemantic - Agent Documentation

This document provides comprehensive information about the FalkorSemantic project structure, commands, and architecture for AI agents and developers.

## Project Overview

**License**: GNU AFFERO GENERAL PUBLIC LICENSE v3

**Description**: A high-performance Redis module that extends FalkorDB with RDF and SPARQL capabilities, bridging the property graph and semantic web worlds. It provides RDF data support, SPARQL queries, multiple format support (Turtle, N-Triples, JSON-LD, N-Quads), and SPARQL 1.1 query support.

## Cargo Workspace Structure

### Workspace Configuration
- **Edition**: 2021
- **Version**: 0.2.1
- **Rust Minimum Version**: 1.96
- **Authors**: FalkorDB Team
- **Repository**: https://github.com/FalkorDB/FalkorSemantic

### Workspace Members (5 crates + 2 test crates)
1. **parser** - Parses RDF formats (Turtle, N-Triples, N-Quads, TriG, RDF/XML, JSON-LD, N3, RDFa) and SPARQL queries
2. **mapper** - Maps RDF triples to FalkorDB graph structures and translates SPARQL to Cypher
3. **storage** - Dictionary and namespace storage for efficient IRI handling
4. **module** - Redis module that exposes RDF/SPARQL commands (compiles to cdylib)
5. **tests-e2e** - End-to-end tests (requires Redis module loaded)
6. **tests-compliance** - Syntax cases, the W3C evaluation test files and the compliance report
7. **sparql-http** - HTTP server for the SPARQL Protocol and the Graph Store Protocol

### Core Dependencies
- **Module Development**: valkey-module 0.2 with `use-redismodule-api`
- **Async Runtime**: tokio 1.50 (full features)
- **Serialization**: serde 1.0 + serde_json 1.0
- **Error Handling**: thiserror 2.0
- **Logging**: log 0.4, env_logger 0.11
- **RDF Parsing**: oxttl 0.2, oxrdfxml 0.2, oxjsonld 0.2, html5ever 0.40
- **SPARQL Parsing**: spargebra 0.4, oxiri 0.2, oxrdf 0.3

## Available Make Targets

```text
Building:
  make build          - Build all crates
  make module         - Build Redis module in release mode
  make release        - Build optimized release version

Testing:
  make test           - Run unit tests
  make test-integration - Run the live behaviour gate, scripts/run-e2e-tests.sh (requires Docker)
  make test-all       - Run all tests

Code Quality:
  make fmt            - Format code with rustfmt
  make fmt-check      - Check code formatting
  make lint           - Run clippy linter
  make audit          - Run security audit
  make check          - Run fmt-check + lint + test (combined)

Docker:
  make clean          - Clean build artifacts
  make docker-build   - Build production Docker image
  make docker-run     - Run FalkorSemantic container (port 6379)
  make docker-stop    - Stop FalkorSemantic container
  make docker-test    - Build and smoke-test Docker image
  make docker-push    - Push image to Docker Hub

Utilities:
  make install-tools  - Install cargo-watch, cargo-audit, cargo-expand, rustfmt, clippy
  make redis-cli      - Open Redis CLI (port 6379)

Documentation:
  make docs           - Generate documentation
  make docs-open      - Generate and open documentation
```

## Redis Commands (13 Registered Commands)

All commands are registered in `module/src/lib.rs` and implemented in `module/src/commands/`.

### Core RDF Commands

| Command | Type | Args | Line | File | Description |
|---------|------|------|------|------|-------------|
| `rdf.parse` | readonly | 1 to 5 | 167 | lib.rs | Check RDF data like `rdf.insert`, without storing it |
| `rdf.insert` | write | 2 to ∞ | 168 | lib.rs | Insert RDF data with format support (Turtle, N-Triples, N-Quads, TriG, RDF/XML, JSON-LD, N3, RDFa) |
| `rdf.bulk_insert` | write | 2 to ∞ | 169 | lib.rs | Bulk insert from files with streaming & batch processing |
| `rdf.delete` | write | 2 to ∞ | 170 | lib.rs | Delete triples matching pattern with wildcard support |
| `rdf.namespaces` | write | 2 to ∞ | 171 | lib.rs | Manage namespace prefix mappings (LIST/ADD/REMOVE) |
| `rdf.graph` | write | 1 to ∞ | 172 | lib.rs | Manage RDF graphs (CREATE/DROP/LIST/CLEAR) |
| `rdf.graph_ro` | readonly | 1 | 174 | lib.rs | `LIST` of `rdf.graph`, also on read-only replicas |
| `rdf.namespaces_ro` | readonly | 2 | 173 | lib.rs | `LIST` of `rdf.namespaces`, also on read-only replicas |
| `rdf.query` | readonly | 2 to ∞ | 175 | lib.rs | Execute SPARQL queries (JSON/XML/CSV/TSV output) |
| `rdf.update` | write | 2 to 5 | 176 | lib.rs | Execute SPARQL Update requests |
| `rdf.infer` | write | 1 to 5 | 177 | lib.rs | Store what follows from RDFS and OWL statements |
| `rdf.validate` | readonly | 1 to 7 | 178 | lib.rs | Validate a graph with SHACL Core shapes |
| `rdf.export` | readonly | 1 to 5 | 179 | lib.rs | Export a dataset as N-Quads in pages |

### Command Syntax Summary

**rdf.insert**: `RDF.INSERT <graph_key> <data> [FORMAT <format>] [ATOMIC] [SKOLEMIZE <base>]`
- Supported formats: Turtle, N-Triples, N-Quads, TriG, RDF/XML, JSON-LD, N3, RDFa
- Supports batch processing and atomic transactions

**rdf.bulk_insert**: `RDF.BULK_INSERT <graph_key> <file_path> [FILE <file_path> ...]`
- Streams from files with batch processing
- Security: Path traversal prevention via canonicalization
- Env var: `RDF_BULK_INSERT_ALLOWED_DIR` for directory restriction
- Default batch size: 1000

**rdf.delete**: `RDF.DELETE <graph_key> <subject> <predicate> <object> [GRAPH <named_graph>] [ORPHANS]`
- Subject/predicate/object can be: full URI, prefixed name, literal, or wildcard (*)
- Options: GRAPH for scoping, ORPHANS to delete disconnected nodes

**rdf.query**: `RDF.QUERY <graph_key> <sparql_query> [FORMAT json|xml|csv|tsv] [TIMEOUT ms] [DESKOLEMIZE base] [FROM iri ...] [FROM_NAMED iri ...]`
- Default format: JSON Results Format
- Returns SELECT or ASK results

**rdf.infer**: `RDF.INFER <graph_key> [RDFS] [OWL] [INTO named_graph] [TIMEOUT ms]`
- Each rule is a SPARQL update in `rdf_infer.rs`; all run on a `WorkingCopy` until none finds a new statement

**rdf.export**: `RDF.EXPORT <graph_key> [CURSOR cursor] [COUNT n]`
- Returns the next cursor (`0` after the last page) and N-Quads; `scripts/export-dataset.sh` writes a whole dataset to a file

**rdf.validate**: `RDF.VALIDATE <graph_key> [GRAPH named_graph] [SHAPES named_graph] [FORMAT turtle|rdf+json|rdf+xml] [TIMEOUT ms]`
- The validator is in `parser/src/shacl/` and works on triples in memory

**rdf.update**: `RDF.UPDATE <graph_key> <sparql_update> [TIMEOUT ms] [ATOMIC] [CREATE] [USING iri ...] [USING_NAMED iri ...]`
- Evaluates `WHERE` once, then deletes and inserts the instantiated templates
- Returns `[operations, statements_deleted, statements_inserted]`
- `ATOMIC` works on a copy of the graph (`WorkingCopy` in `utils.rs`) that replaces the graph

**rdf.namespaces**: `RDF.NAMESPACES <graph_key> <subcommand> [args]`, `RDF.NAMESPACES_RO <graph_key> LIST`
- Subcommands: LIST, ADD, REMOVE (aliases: DELETE, DEL)

**rdf.graph**: `RDF.GRAPH <subcommand> [graph_key]`, `RDF.GRAPH_RO LIST`
- Subcommands: CREATE, DROP (aliases: DELETE), LIST, CLEAR (aliases: EMPTY)

## Module Command Files

| File | Lines | Purpose |
|------|-------|---------|
| mod.rs | 17 | Command module exports |
| rdf_insert.rs | 400+ | RDF data insertion with format parsing |
| rdf_bulk_insert.rs | 600+ | Bulk file ingestion with streaming |
| rdf_query.rs | 300+ | SPARQL query execution |
| rdf_update.rs | 400+ | SPARQL Update execution |
| rdf_infer.rs | 200+ | RDFS and OWL rules |
| rdf_validate.rs | 150+ | SHACL validation |
| rdf_export.rs | 250+ | Export as N-Quads in pages |
| rdf_delete.rs | 700+ | Triple pattern deletion |
| rdf_namespaces.rs | 200+ | Namespace prefix management |
| rdf_parse.rs | 126 | Check of RDF data without storing it, large data in a thread |
| indexes.rs | 170+ | Indexes that imports need, and keys for graphs of older versions |
| rdf_graph.rs | 300+ | Graph lifecycle management |
| paths.rs | 50+ | Resolves paths without memory of libc; `Path::canonicalize` can abort the server, so Clippy rejects it |
| scheduling.rs | 800+ | Threads for commands, the main thread, and limits for commands at the same time |
| service.rs | 200+ | Endpoints of `SERVICE`, and the HTTP client |
| utils.rs | 50+ | Helper utilities |

## Docker Image

**Image**: `falkordb/falkorsemantic` (Docker Hub)
**Base**: `falkordb/falkordb:6.4.2` (Valkey 9.2 server)
**Dockerfile**: Multi-stage build (Rust 1.100.1 builder + FalkorDB runtime)
**Entrypoint**: `docker/run-semantic.sh` — loads FalkorDB module first, then FalkorSemantic (load order matters)

### Tags
- `edge` — latest build from `main` branch
- `x.y.z` / `x.y` — semver release tags
- `latest` — most recent tagged release

### CI/CD
- **Workflow**: `.github/workflows/docker.yml`
- **Triggers**: push to `main` (→ `:edge`), semver tags (→ `:version`, `:latest`), PRs (smoke and upgrade tests, nothing is published)
- **Registry**: Docker Hub via `DOCKER_USERNAME` / `DOCKER_PASSWORD` secrets

## SPARQL to Cypher Translation

File: `mapper/src/query/translator.rs`

### Implemented Features (SUPPORTED)
- ✅ **Query Types**: SELECT, ASK, CONSTRUCT, DESCRIBE
- ✅ **Graph Patterns**: BGP (Basic Graph Patterns), Join, Left Join (OPTIONAL)
- ✅ **Set Operations**: UNION, at the top level and inside other patterns
- ✅ **Grouping and subqueries**: GROUP BY, HAVING, aggregates, nested SELECT
- ✅ **Filtering**: FILTER expressions with comprehensive operator support
- ✅ **Variable Binding**: Extend patterns with derived variables
- ✅ **Projections**: SELECT * and specific variable projections
- ✅ **Ordering**: ORDER BY with ASC/DESC
- ✅ **Pagination**: LIMIT and OFFSET (SKIP in Cypher)
- ✅ **Expressions**: Comparison operators (=, !=, <, >, <=, >=), boolean logic (&&, ||, !), arithmetic, string functions, type checking
- ✅ **Functions**: STR(), LANG(), LANGMATCHES(), NOT EXISTS, COUNT, SUM, AVG, MIN, MAX, GROUP_CONCAT, SAMPLE, data type functions
- ✅ **Base direction of texts** (RDF 1.2): the property `language` has it, as in `ar--rtl`. `Literal::language_tag()` gives both, for storage and identity; `language()` gives the language alone
- ✅ **Triple terms** (RDF 1.2): stored as one `Resource` node; `parser/src/sparql/triple_terms.rs` rewrites patterns with variables in them
- ✅ **Pattern Matching**: Full triple pattern translation with IRI/literal handling
- ✅ **Negation**: MINUS and NOT EXISTS (translated to a correlated `CALL` that counts matches)
- ✅ **VALUES**: VALUES clause for inline data
- ✅ **Hash functions and `ENCODE_FOR_URI`**: `parser/src/sparql/text_calls.rs` replaces each call by a lookup and makes a query for its texts. The executor runs that first, and `mapper/src/query/lookup.rs` computes the values for query parameters
- ✅ **SERVICE**: for the endpoints in `RDF_SERVICE_ENDPOINTS` (none by default). `parser/src/sparql/service.rs` replaces each clause by the `VALUES` of its answer, and `module/src/commands/service.rs` asks the endpoints in a background thread. For `SERVICE ?variable`, a query first finds the values (`service_endpoints`)
- ✅ **Property Paths**: all forms, also in GRAPH, EXISTS and CONSTRUCT
- ✅ **Datasets**: GRAPH, FROM and FROM NAMED, on the named graphs of the queried key
- ✅ **Named graphs**: `GRAPH <iri>` and `GRAPH ?g` match `rdf:named` relationships by their `graph` property; other patterns match the default graph

### NOT Implemented (UNSUPPORTED)
- ❌ **SERVICE in updates**
- ❌ **Window functions** - Not implemented

### Translation Strategy
1. SELECT queries → Cypher MATCH/WHERE/RETURN
2. ASK queries → COUNT(*) > 0 with result boolean
3. UNION → Multiple Cypher queries combined with UNION/UNION ALL
4. OPTIONAL → Cypher OPTIONAL MATCH, or a `CALL` that evaluates the pattern on its own if it could see an unbound variable (`can_correlate`)
5. FILTER, BIND and sort keys → `expression.rs`, where every expression is `null` exactly when
   SPARQL has an error or an unbound value
6. Triple patterns → Cypher node/relationship patterns. Each known IRI is matched first, on its own
   and with its label (`place_constant`), and a known predicate gives the relationship type. FalkorDB
   needs both to not read the whole graph. Check with `GRAPH.EXPLAIN` when you change this
7. Property paths: `/`, `|`, `^` and `!` → the patterns above. `*`, `+` and `?` → a `PathClosure`:
   the executor reads the single steps, computes the reachable nodes in Rust and passes them to the
   main query as a parameter, because Cypher would list every route
7. Subqueries and other patterns that cannot see outer values → evaluated once at the
   start of the query (`evaluate_first`), then joined row by row
8. Every `CALL` starts with `WITH *`: FalkorDB 6.2.0 reads the wrong variables if a
   subquery imports only some of the outer ones

## Test Infrastructure

### 1. Unit Tests
- **Location**: in the file of the code they test
- **Run**: `cargo test --workspace`

### 2. E2E Tests (`tests-e2e/`)
- **Run**: `./scripts/run-e2e-tests.sh [case name filter]` (requires Docker). CI runs the same
  unfiltered suite on every PR, using an instrumented server on `main` and `develop` targets.
- **How it works**: the script builds the module, and the suite loads it with FalkorDB in a
  container of its own. It never uses a server that is already running, unless
  `TEST_REDIS_PORT` is set when running the test target directly.
- **Files** (`/tests-e2e/src/`):
  - `e2e.rs` - Entry point and cases for each command
  - `acl.rs` - Command key discovery and ACL behavior
  - `triple_terms.rs` - Triple terms of RDF 1.2 (RDF-star)
  - `n3.rs` - Notation3, and what it leaves out
  - `rdfa.rs` - RDFa in HTML, and the option `BASE`
  - `round_trip.rs` - Exact insert/query/delete round trips for the areas of past defects
  - `service.rs` - `SERVICE`: requests, failures, permissions and blocking
  - `parallel.rs` - Queries at the same time: blocking, half-finished changes, changes between steps, permissions, more queries than threads
  - `result_limit.rs` - Results that reach FalkorDB's setting `RESULTSET_SIZE`
  - `persistence.rs` - Changes after restarts (append-only file, snapshot) and on a replica, with servers of its own
  - `remote.rs` - `LOAD` and fetched JSON-LD contexts: formats, redirects, failures, permissions and blocking
  - `endpoints.rs` - The proxy that answers for the endpoints of `SERVICE`; no request leaves the machine
  - `expressions.rs` - Expressions and the clauses that evaluate them
  - `groups.rs` - Aggregates, GROUP BY, subqueries and nested UNION
  - `differential.rs` - Queries whose expected results come from Oxigraph
  - `w3c_expectations.rs` - W3C evaluation tests that fail, are unsupported or are skipped
  - `known_failures.rs` - Cases that give a wrong answer today, with the issue and reason
  - `suite.rs` - Case runner, known-failure rule and the helpers cases use
  - `results.rs` - The one comparison of SPARQL results; reuse it, never compare result text
  - `reference.rs` - Runs a query with Oxigraph's evaluator and compares the answers
  - `w3c.rs` - Reads the W3C evaluation tests as cases and checks `COMPLIANCE.md`
  - `server.rs` - The one way the suite gets a server
  - `upgrade.rs` - Opens the data of a released version with a new image; run by `scripts/run-upgrade-tests.sh`
    and the Docker workflow, not part of the gate
  - `benchmarks.rs` - Performance benchmarks (1M, 10M, 100M triples; not part of the gate)
- **Rules**:
  - Expected results state what RDF and SPARQL require, never the current wrong output
  - Remove the entry in `known_failures.rs` in the same change that fixes the case; a listed case
    that passes fails the run
  - After a change to the W3C results, refresh the generated `COMPLIANCE.md` with
    `UPDATE_COMPLIANCE=1 ./scripts/run-e2e-tests.sh w3c/`
  - Crashes, timeouts, connection errors and failed setup can never be known failures
  - See "Live behaviour gate" in `CONTRIBUTING.md` for how to add cases and entries

### 3. Compliance (`tests-compliance/`)
- **Run**: `cargo test -p falkorsemantic-compliance` for the syntax cases;
  `./scripts/run-e2e-tests.sh w3c/` for the W3C evaluation tests, which need a server
- **Files**:
  - `src/lib.rs` - Outcomes (passed, failed, unsupported, skipped) and suite results
  - `src/rdf.rs`, `src/sparql.rs` - The project's own syntax cases, not a W3C suite
  - `src/report.rs` - Generates `COMPLIANCE.md`; never edit that file by hand
  - `tests/rdf11.rs`, `tests/rdf12.rs`, `tests/jsonld11.rs` - Run the W3C tests of the RDF formats. A test that
    does not pass needs an entry with the reason, and an entry whose test passes fails the run
  - `tests/rdfa11.rs`, `tests/shacl.rs` - Run the official tests of RDFa in HTML and SHACL Core
  - `w3c/` - Unmodified W3C tests for SPARQL 1.0, 1.1 and 1.2, the RDF 1.1 and 1.2 formats, JSON-LD 1.1,
    RDFa 1.1 and SHACL Core; see its README

### Test Organization Summary
```text
tests-e2e/            → Live behaviour gate + benchmarks (requires Docker)
tests-compliance/     → Syntax cases, W3C test files and the compliance report
```

## CI/CD Workflow

**Workflow Files**: `.github/workflows/ci.yml`, `.github/workflows/live-rdf.yml`
**Trigger**: Commits to main/develop or PRs targeting either branch; the read-only live workflow runs on any PR.
**Concurrency**: Cancels in-progress runs on same branch/PR

### CI Jobs

1. **Test Job** (tests on stable/beta/nightly)
   - Runs on: ubuntu-latest
   - Matrix: Rust stable, beta, nightly
   - Steps: checkout → install rust → cache cargo → build → run tests

2. **Lint Job**
   - Runs on: ubuntu-latest
   - Tools: rustfmt, clippy
   - Steps: checkout → install rust (stable + tools) → fmt check → clippy

3. **Build Module Job**
   - Runs on: ubuntu-latest
   - Output: Release Redis module (.so)
   - Artifact upload: redis-module
   - Steps: checkout → install rust → build release module → `scripts/test-system-server.sh`, which
     imports data with the Valkey package of Ubuntu

4. **Live RDF Behaviour Job**
   - Runs on ubuntu-latest for every PR
   - On PRs targeting `main`/`develop` and pushes to those branches, `bash scripts/run-coverage.sh`
     runs the suite once against an instrumented module and combines its profile with workspace
     unit-test profiles. It uploads product-only `target/coverage/lcov.info` to Codecov.
   - On other PRs, `./scripts/run-e2e-tests.sh` runs the same suite with stable Rust and no coverage.
   - Fails on any wrong result that is not in `tests-e2e/src/known_failures.rs` or
     `tests-e2e/src/w3c_expectations.rs`, and if `COMPLIANCE.md` does not match the results
   - Rejects missing or waived required cases in `tests-e2e/src/required_cases.rs` and rejects
     transport failures on test connections, including during cleanup.

5. **Security Audit Job**
   - Runs on: ubuntu-latest
   - Tool: `cargo audit`, prebuilt through taiki-e/install-action
   - Permissions: read contents
   - Checks: Cargo.lock for security vulnerabilities

### Environment
- `CARGO_TERM_COLOR: always`

## Project Structure

```text
FalkorSemantic/
├── Cargo.toml                 # Workspace configuration
├── Makefile                   # Development targets
├── Dockerfile                # Production Docker image (multi-stage)
├── docker/
│   └── run-semantic.sh       # Container entrypoint (loads both modules)
├── LICENSE                   # AGPL v3
├── README.md                 # Project overview
├── CHANGELOG.md              # Version history
├── COMPLIANCE.md             # Generated compliance report
├── CONTRIBUTING.md           # Contribution guidelines
├── SECURITY.md              # Security policy
│
├── parser/                   # RDF/SPARQL parsing crate
│   ├── Cargo.toml
│   └── src/
│       ├── lib.rs
│       ├── formats/          # RDF format parsers
│       ├── rdf/              # RDF data types
│       ├── results/          # Query result formatters
│       └── sparql/           # SPARQL query types
│
├── mapper/                   # RDF→Graph mapping & SPARQL→Cypher crate
│   ├── Cargo.toml
│   └── src/
│       ├── lib.rs
│       ├── graph/            # FalkorDB graph mapping
│       └── query/
│           ├── early_exists.rs # `EXISTS` filters before statements that repeat their nodes
│           ├── equal_nodes.rs # Splits FILTER(?a = ?b) of unconnected statements
│           ├── executor.rs
│           ├── joins.rs     # Order of joins, groups joined by their keys
│           ├── optimizer.rs # Order of the statements in a graph pattern
│           ├── path.rs       # Reachability for `*`, `+` and `?` paths
│           ├── expression.rs # SPARQL expressions→Cypher
│           └── translator.rs # SPARQL→Cypher
│
├── storage/                  # IRI dictionary & namespace storage
│   ├── Cargo.toml
│   └── src/
│       ├── lib.rs
│       └── ...
│
├── module/                   # Redis module entry point
│   ├── Cargo.toml
│   └── src/
│       ├── lib.rs           # Module init + command registration
│       └── commands/
│           ├── mod.rs
│           ├── indexes.rs
│           ├── rdf_insert.rs
│           ├── rdf_bulk_insert.rs
│           ├── rdf_query.rs
│           ├── rdf_update.rs
│           ├── rdf_infer.rs
│           ├── rdf_validate.rs
│           ├── rdf_export.rs
│           ├── rdf_delete.rs
│           ├── rdf_namespaces.rs
│           ├── rdf_parse.rs
│           ├── rdf_graph.rs
│           ├── paths.rs
│           ├── scheduling.rs
│           ├── service.rs
│           └── utils.rs
│
├── tests-e2e/               # End-to-end tests
│   ├── Cargo.toml
│   └── src/
│       ├── lib.rs
│       ├── e2e.rs          # Live suite: entry point and command cases
│       ├── acl.rs          # Live suite: command metadata and ACLs
│       ├── n3.rs          # Live suite: Notation3
│       ├── rdfa.rs         # Live suite: RDFa and BASE
│       ├── round_trip.rs   # Live suite: insert/query/delete round trips
│       ├── service.rs      # Live suite: SERVICE
│       ├── parallel.rs     # Live suite: queries at the same time
│       ├── persistence.rs  # Live suite: restarts and replicas
│       ├── result_limit.rs # Live suite: more rows than FalkorDB returns
│       ├── remote.rs       # Live suite: LOAD and fetched contexts
│       ├── endpoints.rs    # Endpoints for SERVICE
│       ├── expressions.rs  # Live suite: filters, BIND, EXISTS, MINUS, VALUES
│       ├── groups.rs       # Live suite: aggregates, subqueries, nested UNION
│       ├── differential.rs # Live suite: comparison with Oxigraph
│       ├── reference.rs    # Expected results from Oxigraph
│       ├── w3c.rs          # W3C evaluation tests as live cases
│       ├── w3c_expectations.rs # W3C tests that do not pass today
│       ├── known_failures.rs # Cases that give a wrong answer today
│       ├── suite.rs        # Case runner and known-failure rule
│       ├── results.rs      # SPARQL result comparison
│       ├── server.rs       # Test server
│       ├── upgrade.rs      # Upgrade from a released version
│       └── benchmarks.rs   # Performance benchmarks
│
├── tests-compliance/        # Syntax cases and W3C test files
│   ├── Cargo.toml
│   ├── w3c/                 # Unmodified W3C evaluation tests
│   └── src/
│       ├── lib.rs          # Outcomes and suite results
│       ├── rdf.rs          # RDF 1.1 syntax cases
│       ├── sparql.rs       # SPARQL 1.1 syntax cases
│       └── report.rs       # Generates COMPLIANCE.md
│
├── .github/
│   └── workflows/
│       ├── ci.yml          # CI/CD pipeline
│       └── docker.yml      # Docker image build & publish
│
└── docs/                    # Documentation (generated)
```

## Security & Performance Notes

### Security
- **Path Traversal Protection** (rdf_bulk_insert): Canonicalization + ".." rejection
- **Allowed Directory Restriction**: Via `RDF_BULK_INSERT_ALLOWED_DIR` env var
- **Remote Documents**: `module/src/commands/remote.rs` only contacts the exact IRIs in `RDF_REMOTE_DOCUMENTS` (none by default), also after a redirect
- **Background commands**: `run_in_background` in `module/src/commands/scheduling.rs` downloads in a thread. Writes must then run in the main thread (`Task::writes`): in another thread, `GRAPH.QUERY` waits forever for the server's lock. Use `utils::client_user`, never `ctx.get_current_user()`, which is `default` there
- **Module Verification**: Checks for FalkorDB module on initialization

### Performance Optimizations
- Release profile: opt-level=3, LTO enabled, single codegen unit, stripped
- Bulk insert: Configurable batch processing (default 1000)
- Connection pooling: Async with tokio (full features)
- Module loading: Precompiled .so for runtime efficiency

## Key Implementation Details

### RDF Format Support
- **Turtle** (.ttl): oxttl parser; `rdf`, `rdfs`, `xsd` and `owl` need no declaration
- **N-Triples** (.nt): oxttl, line-based format
- **N-Quads** (.nq): Quad format with named graphs
- **TriG**: Turtle with graphs (W3C standard)
- **RDF/XML** (.rdf, .owl): oxrdfxml; `formats/xml_literal.rs` writes XML literals first, and `results/rdfxml.rs` writes CONSTRUCT results
- **JSON-LD** (.jsonld, .json): oxjsonld; `formats/jsonld.rs` checks sizes first, and `module/src/commands/jsonld_contexts.rs` finds contexts by IRI: copies in `RDF_JSONLD_CONTEXT_DIR`, or fetched if `RDF_REMOTE_DOCUMENTS` allows them
- **N3** (.n3): oxttl; `formats/n3.rs` leaves out what RDF cannot represent, with the whole formula or list around it, and the reply counts it. Never auto-detected
- **RDFa** (.html, .htm, .xhtml): html5ever reads the HTML into the tree of `formats/rdfa/tree.rs`, and `formats/rdfa/mod.rs` follows the steps of the specification

### Command Behavior
- `RDF.INSERT ... SKOLEMIZE <base>` names blank nodes by a hash of their statements (`parser/src/rdf/skolem.rs`). The names are stored in graphs, so the hash must not change
- A thread-safe context (`ThreadSafeContext::lock`) has the user `default` and database 0, not those of the client. Code that runs in the background must use `utils::call_as` with the user of the client
- Each generated statement is one FalkorDB transaction. `RDF.INSERT ... ATOMIC` runs all of its input as one, up to a size limit; other inserts and bulk batches can have several transactions, but `RDF.INSERT` never splits a subject
- `RDF.INSERT`, `RDF.BULK_INSERT`, `RDF.UPDATE` and `RDF.INFER` write with `grouped.rs`: steps with a list of rows each,
  joined to one query if there are at most 100 (all but `RDF.BULK_INSERT` use the statements if there are more). The statements of
  `cypher.rs` run instead if the graph has constraints or a grouped query fails, so both must leave the same graph
  (`grouped_writes_leave_the_same_graph`). Steps are only joined since FalkorDB 6.4.1: 6.2.0 loses nodes without an
  error if a query has `UNWIND … MERGE` for two labels
- `RDF.BULK_INSERT` runs in a thread (`scheduling::run_in_thread`), and each batch runs in the main thread with
  `MainThread::run`. In a transaction or script, or without a free `scheduling::Slot`, all of it runs in the main thread
  (`Server::Here`). Never call `GRAPH.QUERY` for a write from the thread itself: FalkorDB would wait forever
- `RDF.QUERY` runs a query with `scheduling::run_query` in a thread of FalkorDB. The main thread starts it and gets its
  result (`utils::start_call`); a pool of threads only formats results. Never let such a thread wait for the server's
  lock: under many writes, it gets the lock too late. A query can start between two changes of one command, so
  `call_replicated` counts these in `PARTIAL_CHANGES`, and the query runs again in the main thread if the count
  changed. A new command that writes must run in `utils::single_command`, as those in `commands/mod.rs` do
- A query with several steps (`DESCRIBE`, repeated paths, hashes) has a thread of its own (`scheduling::run_queries`).
  `GraphReader` starts each step in the main thread with `RedisModule_EventLoopAddOneShot`, which needs no lock. After
  each one, `changes::Watch` compares the server's number of changes, less those that `call_replicated` made for other
  graphs. If the graph can have changed, or if the query mostly waited for slow commands (`is_held_up`), it runs
  again in the main thread. All writes of a command must use
  `call_replicated`, or they count as changes of every graph
- FalkorDB 6.4 builds indexes only while no command has the main thread, so after creating them, let it go
  with `indexes::wait_for_indexes` before a large write
- Namespace prefixes scoped per graph-key in Redis
- RDF graphs tracked in Redis set: `rdf:graphs`
- Namespace mappings stored with prefix: `rdf:ns:`

### Error Handling
- thiserror-based error types with MapperError, QueryError, ParseError
- Proper Redis error propagation (WrongArity, type errors)
- Validation on input paths and SPARQL queries

---

*Last Updated: 2026-12-23*
*For detailed API documentation, see inline code comments or run `make docs`*
