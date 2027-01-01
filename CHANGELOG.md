# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.3.0] - 2027-01-01

### Added
- The HTTP server can use HTTPS without a reverse proxy: set `tls` to the PEM files of a certificate and its key (#363).

### Changed
- `REGEX` with flags, and `REPLACE`, are more than ten times faster if the pattern is a constant. FalkorDB compiled the
  regular expression again for each row.
- `FILTER EXISTS`, `FILTER NOT EXISTS` and `MINUS` with a single statement of the default graph, such as
  `{ ?person :email ?any }`, are several times faster for queries with many solutions.
- `RDF.UPDATE` deletes statements faster, and `RDF.DELETE` updates the properties of nodes faster, as both only follow
  relationships of the types that they need.
- Errors have codes that clients can rely on (#362). All timeouts of `RDF.QUERY`, `RDF.VALIDATE` and of `RDF.UPDATE` with
  `ATOMIC` start with `TIMEOUT`, where most started with `Query error:` before. If changes before the failure stay,
  the error of `RDF.UPDATE` starts with `PARTIAL`. The HTTP server uses these codes, and still understands older versions
  of the module.

### Fixed
- Results with more than 10,000 rows are complete (#385). The Docker image had FalkorDB's limit `RESULTSET_SIZE 10000`. Queries
  and exports with `CONSTRUCT` were cut off without an error, and `RDF.UPDATE` changed only the statements of the first
  10,000 solutions. The image has no limit now. If you set one, commands that reach it fail before they change anything,
  or with `PARTIAL`. **If you set `FALKORDB_ARGS` yourself, remove `RESULTSET_SIZE` from it or set it to -1.** Repeat
  large exports that you made with an older image. Check the data before you repeat a large update, because its first
  10,000 solutions are already changed: an update that adds to a number would do so twice.
- The HTTP server answers with 504, not 502, if the time is over while the result of a `CONSTRUCT` or `DESCRIBE` is written.
- `RDF.BULK_INSERT` and JSON-LD contexts of `RDF_JSONLD_CONTEXT_DIR` no longer abort servers that take their memory
  allocator from a shared library, such as the Valkey packages of Ubuntu (#375). The Docker image was not affected.
- RDF/XML uploads over HTTP accept all labels of blank nodes, such as `b.` (#376). They failed with 502.

## [0.2.1] - 2026-12-31

### Fixed
- The HTTP server runs up to `max_concurrent_queries` queries at the same time (#359). Before, they shared one connection
  to Valkey, so each waited for the ones before it, and a slow query delayed all other HTTP clients.

### Changed
- `regex` is updated to 1.13.2 (#357).

## [0.2.0] - 2026-12-31

### Upgrading from 0.1.0
- Make a backup, then start the new version with the same data directory. It reads the RDB and AOF files of 0.1.0,
  and the first write that inserts statements into a graph adds the new keys and indexes. A deletion or a new prefix
  does not.
- SPARQL does not find simple RDF collections, such as `(1 2 3)`, that 0.1.0 imported, because it stored them only as
  arrays. To correct this, rebuild the graph from the source data as the
  [recovery instructions](README.md#rdfbulk_insert) describe, which also cover access and writes in the meantime. A
  second import into the same graph adds each blank node of the data again.
- 0.1.0 did not write changes of prefixes to the append-only file. If you use one, stop all clients that change
  prefixes and save the output of `RDF.NAMESPACES <graph> LIST` before you stop 0.1.0. After the upgrade, compare the
  prefixes with it: added ones can be missing, changed ones can have their old IRI, and removed ones can be back.
- Other corrections that need a new import are under "Fixed".

### Added
- `SERVICE ?variable` asks the endpoints that the variable has. All must be in `RDF_SERVICE_ENDPOINTS` (#330).
- `SERVICE` works in `EXISTS`, and answers of endpoints can have blank nodes (#330).
- `RDF.INFER` stores its results in a named graph with the option `INTO <iri>`, and each run replaces that graph (#327).
- `RDF.GRAPH_RO LIST` and `RDF.NAMESPACES_RO <graph> LIST` list the graphs and prefixes on read-only replicas, which
  reject `RDF.GRAPH` and `RDF.NAMESPACES` (#336).
- `RDF.VALIDATE` validates a named graph with the option `GRAPH <iri>` (#328).
- `RDF.EXPORT` returns a whole dataset with its named graphs as N-Quads, one page at a time (#324), and
  `scripts/export-dataset.sh` writes them to a file.
- Texts with a base direction of RDF 1.2, such as `"text"@ar--rtl` (#275): in all formats except JSON-LD, which
  drops the direction, in queries and results, and with `STRLANGDIR`, `LANGDIR` and `hasLANGDIR`.
- SPARQL Update over HTTP at `/datasets/<dataset>/update` (#323), for callers with the `read` and
  `write` grants if `allow_writes` is set. `RDF.UPDATE` has the options `USING` and `USING_NAMED` for the graphs that patterns match.
- The SPARQL endpoint accepts `FROM`, `FROM NAMED`, `default-graph-uri` and `named-graph-uri` (#322), for the
  named graphs of the dataset in the URL. `RDF.QUERY` has the options `FROM` and `FROM_NAMED`, which replace the
  clauses of the query.
- `MD5`, `SHA1`, `SHA256`, `SHA384`, `SHA512` and `ENCODE_FOR_URI` in queries and updates (#221). The module
  computes their values with an additional query for each call.
- `LOAD` in `RDF.UPDATE` (#238), and JSON-LD contexts from other servers (#51). The server only gets the
  documents in the new setting `RDF_REMOTE_DOCUMENTS`, which is empty by default. It keeps contexts for
  an hour, or the time in `RDF_JSONLD_CONTEXT_TTL`.
- `RDF.INSERT` and `RDF.BULK_INSERT` read Notation3 with `FORMAT n3` (#49), as far as RDF can represent
  it: formulas become named graphs, and rules become `log:implies` statements that are not executed.
  The reply has a fourth (sixth for bulk insert) number for the statements that are left out.
- Triple terms of RDF 1.2 and SPARQL 1.2, known from RDF-star (#48): in Turtle, TriG, N-Triples,
  N-Quads and RDF/XML, in queries, updates, and as the object of `RDF.DELETE`. Results have them in JSON,
  SPARQL Results XML, CSV, TSV, Turtle and the formats like it. Writing them in RDF/XML or RDF/JSON is
  an error. `=` and `ORDER BY` compare the values in them (#275).
- `RDF.INSERT` and `RDF.BULK_INSERT` read RDFa 1.1 in HTML with `FORMAT rdfa` (#50), and have the option
  `BASE <iri>` for relative IRIs in all formats. Data that starts with `<!DOCTYPE html` was read as
  RDF/XML before.
- `RDF.INFER` stores the statements that follow from RDFS and OWL statements: subclasses, subproperties,
  domains, ranges, `owl:sameAs`, and equivalent, inverse, symmetric and transitive terms (#60, #61).
- `RDF.INSERT` with `SKOLEMIZE <base>` stores blank nodes as IRIs that depend on their statements only,
  so importing the same data again adds nothing (#63). `RDF.QUERY` with `DESKOLEMIZE <base>` returns
  them as blank nodes.
- `RDF.VALIDATE` validates a graph with SHACL Core shapes and returns a validation report (#62).
- `SERVICE` in `RDF.QUERY` and the HTTP query endpoint (#58). The server only asks the endpoints in
  the new setting `RDF_SERVICE_ENDPOINTS`, which is empty by default.
- `RDF.INSERT` and `RDF.BULK_INSERT` read JSON-LD 1.1, also with named graphs (#51). `RDF_JSONLD_CONTEXT_DIR`
  names a directory with copies of contexts. The parser crate has
  `formats::parse_jsonld` in place of `JsonLdParser`, `ContextResolver` and `JsonLdToRdf`.
- `RDF.UPDATE` executes SPARQL 1.1 Update requests: `INSERT DATA`, `DELETE DATA`,
  `DELETE`/`INSERT ... WHERE`, `CLEAR`, `DROP`, `CREATE`, `ADD`, `COPY` and `MOVE` (#57). With
  `ATOMIC`, an update that fails changes nothing. With `CREATE`, the graph is created even if the
  update inserts nothing.
- The HTTP server supports the SPARQL 1.1 Graph Store HTTP Protocol for Turtle and N-Triples at
  `/datasets/<dataset>/data` (#169). Writes need the new setting `allow_writes` and a `write` grant.
- Property paths with their SPARQL meaning (#77): alternatives, negated sets, `?`, `*` and
  `+`, also in `CONSTRUCT` queries. They previously matched any path between two nodes.
- Aggregates with `GROUP BY` and `HAVING`: `COUNT`, `SUM`, `AVG`, `MIN`, `MAX`,
  `GROUP_CONCAT` and `SAMPLE`, also with `DISTINCT` (#71, #72). They were previously
  ignored.
- Subqueries with their own variables and modifiers (#78). They were previously merged
  into the outer query.
- `UNION` inside other patterns, and grouping and subqueries in `CONSTRUCT` queries.
- `GRAPH` clauses in `CONSTRUCT` queries (#122).
- `VALUES`, `EXISTS`, `NOT EXISTS` and all comparisons in `CONSTRUCT` queries.
- `IRI`, `BNODE`, `STRDT`, `STRLANG`, `STRBEFORE`, `STRAFTER`, `RAND`, `UUID`, `STRUUID`
  and the date and time functions.
- `DESCRIBE` queries, also over HTTP (#54). They return the statements of each resource and
  of the blank nodes these lead to.
- RDF/XML (#47): `RDF.INSERT` and `RDF.BULK_INSERT` read it, and `CONSTRUCT` and `DESCRIBE`
  return it with `FORMAT rdf+xml`, or over HTTP as `application/rdf+xml`.
- Captured groups in `REPLACE`, and the flag `q` of `REGEX` and `REPLACE` (#221).

### Changed
- `DESCRIBE`, property paths with `?`, `*` or `+`, hash functions and `ENCODE_FOR_URI` no longer block other clients,
  unless the graph changes meanwhile or slow commands keep the server busy (#326). Each step of such a query takes about 0.2 ms longer.
- Queries for a named graph, or with `FROM`, use an index on the graph with FalkorDB 6.4.1 or newer (#338), as do
  `DROP` and `CLEAR` of a named graph. Before, they read the statements of all named graphs if the pattern had no constant subject or
  object: with 800,000 of them, all statements of a small graph took 240 ms, and now 2 ms.
- `RDF.QUERY` runs queries at the same time in the threads of FalkorDB (#293). Before, a slow query blocked all
  other clients. Queries in transactions and scripts and on replicas still do.
- `RDF.UPDATE` and `RDF.INFER` insert all statements of an operation with one query, under the same conditions as
  `RDF.INSERT` (#293).
- `RDF.INSERT` writes all subjects with one query, if this needs at most 100 steps (usually two for each predicate
  with literals) and FalkorDB is at least 6.4.1. `RDF.BULK_INSERT` does so for each batch (#293). Before, inserts had
  a query for each subject, and batches had one for each kind.
- `FILTER(?x = "text")` compares the text before the whole term, which is faster (#293).
- `SUM` and `AVG` of values that cannot be integers, such as `xsd:float(?x)`, use one sum instead of the exact sums
  for integers (#293).
- `ASK` and `EXISTS` stop at the first solution. Before, they counted all of them (#293).
- Calculations and comparisons with numbers are faster: the datatype of a value is checked with one pattern, and
  strings are converted without checks for other types (#293).
- `FILTER EXISTS` and `NOT EXISTS` are evaluated before statements that only repeat their nodes, instead of once for
  each solution (#293).
- `FILTER(?a = ?b)` for nodes of otherwise unconnected statements finds equal IRIs and blank nodes by following their
  relationships (#293). Before, it compared all of them.
- A join of two nested queries with the same `GROUP BY` key evaluates the second one only for the keys of the first
  one, if it has no other node to start at (#293). Before, it compared all their solutions.
- `<`, `<=`, `>` and `>=` with a constant text, date or time only check for values of its type (#293).
- Joins with nested queries start at the nodes that these find, join parts with a common variable first and filter
  as early as possible (#293). Before, they kept the order of the query and compared all solutions.
- Patterns after a `GROUP BY`, also those in `EXISTS`, start at the nodes of its keys (#293). Before, they were
  matched in the whole graph for each group.
- Queries join patterns that share a variable first (#293). Before, a query with two or more known values that
  other patterns connect made all combinations first, and could reach the time limit.
- A query that is sent again no longer costs the time to plan it (#293) if it has `OPTIONAL`, an aggregate or
  `DESCRIBE <iri>`. Its Cypher was different each time, so FalkorDB could not use the plan that it keeps.
- `DESCRIBE ?x`, and paths such as `?x <p>* ?y` with a value of `?x` from the patterns before, no longer read
  all relationships to a resource to know that the graph has it (#293).
- `RDF.BULK_INSERT` lets other clients work between two batches (#293). Before, the server did nothing else
  until the import ended. Other clients can now see a part of an import. Transactions and scripts still
  run it as a whole.
- `RDF.BULK_INSERT` is about five times faster (#293), because it writes a batch with a few queries and not
  with one for each subject. Other clients can see a subject before all of its data is stored. Graphs with
  constraints still have one transaction for each subject.
- Queries and updates find the IRIs in a pattern with the index and use the types of relationships, so
  they no longer read the whole graph (#293). Relationships that you create with your own Cypher need the
  type that an import gives them, and nodes the label `Resource`.
- Imports create the indexes they need, so their time no longer grows with the size of the graph (#226).
  Literals have a new property `__FalkorSemanticKey` for this, and so do IRIs over 4,096 bytes. The first
  write that inserts statements into a graph of version 0.1.0 adds them, which takes about 10 seconds for a
  million nodes. Remove any index on `Literal.value`, because Cypher queries miss empty and long literals with it.
- The Docker image has FalkorDB 6.4.2 in place of 6.2.0, and the tests use it too. Bulk imports are about twice
  as fast with it. Do not use 6.4.1, which loses memory with each command that copies a graph, such as `RDF.INFER`.
  FalkorDB 6.4.2 reads data files of 6.2.0. In a small test, 6.2.0 also read a file of 6.4.1, but make a backup
  before the upgrade.

### Fixed
- Queries and updates with an IRI of more than about 2,000 letters outside of ASCII are no longer refused as too large.
- `DROP` and `CLEAR` of a named graph, and `PUT` and `DELETE` for one over HTTP, no longer read the default graph
  (#338). With a million statements there, dropping a graph that does not exist took 5.7 seconds, during which
  other clients waited. `CLEAR DEFAULT` now clears the same statements that queries find in the default graph.
- `RDF.NAMESPACES ADD` and `REMOVE` are in the append-only file and reach replicas (#314). Before, added prefixes
  were gone after a restart from that file, and removed ones came back.
- `RDF.BULK_INSERT` stores the values of a property in their order, also if they have different predicates, such as
  `dc:title` and `dcterms:title`. Before, deleting the value of the property could replace it by another one than the oldest value left.
- Comparisons with a negation have the right result. `(!?a) < ?b` was read as `!(?a < ?b)`, and a negation on the right
  side, as in `true = (!?a)`, was an error.
- Queries no longer treat numbers, dates and times with digits of other scripts, like `2007-10-1٠`, as valid.
- Large imports into a new graph were very slow with FalkorDB 6.4 (#293), which had no time to build the new
  indexes. `RDF.INSERT` and `RDF.BULK_INSERT` now wait for them, except in transactions and scripts.
- A statement with an IRI or blank node as its object that an insert has more than once is stored
  once. It was stored each time, so counts and results had too many rows. To correct a graph with
  such statements, import the data into a new graph. A statement without blank nodes can also be
  deleted and inserted once.
- Statements with a predicate or class whose local name is longer than 512 bytes can be stored (#317). Before,
  `RDF.INSERT` left out all statements of their subjects, and `RDF.UPDATE` was an error.
- Variables such as `?_x` keep their values in `BIND`, `OPTIONAL` and subqueries. Such queries failed
  or could have wrong results.
- RDF/XML with elements that are nested more than 1,024 levels deep is an error. The time to read it
  grew with the square of the depth, and 1.4 MB could block the server for 8 seconds or more.
- JSON-LD: a relative `@context` in a context that another one imports is found if the two are in
  different folders (#259).
- `CONSTRUCT` stops reading solutions as soon as its result is too large. It previously read all of
  them before the error.
- Large updates with hyphens in prefixed names are no longer refused as having too many operators.
- A small document or query that uses a very long prefix or base IRI many times is an error (#248).
  It could previously use gigabytes of memory in the server.
- `write_quad` and `write_quads` of `NQuadsWriter` in the parser crate write the name of the graph (#319). They replace
  `write_quad_direct` and `write_quads_direct`.
- Blank nodes of a Turtle document get labels that no other import has, also after a restart of the
  server (#245). Before, the labels started again from the same number, so a new document could add
  its statements to a blank node of an earlier one. To separate such nodes, load the documents into
  a new graph.
- `RDF.DELETE ... ORPHANS` takes time in proportion to the number of deleted statements. The time
  previously grew with its square.
- TriG, N-Triples and N-Quads are read by the same library as Turtle, `oxttl`. The time to read a
  TriG name with many dots no longer grows with the square of its length. Blank node labels with
  several dots in a row, such as `_:x..y`, are accepted. Some invalid input that was accepted is
  now an error, such as `@prefixex:` without a space.
- The parser crate no longer exports the functions, iterators and traits that read RDF from a
  reader. Read the input into a string and use `parse_all_str`. For the lines of a large N-Triples
  or N-Quads file, use one `NTriplesReader` or `NQuadsReader` with a blank node prefix for the
  whole file.
- Resources with a property named `value`, `language` or `datatype` are no longer treated as
  literals in filters and functions (#241). For example, `ISLITERAL` was true for them, and `STR`
  returned the property. Existing graphs need no new import.
- Turtle input is read by the `oxttl` library and passes all W3C Turtle tests. Before, the escapes
  `\uXXXX`, `\UXXXXXXXX`, `\b` and `\f` lost their backslash without an error, so `"\u00e9"` was
  stored as `u00e9`, and relative IRIs could resolve to a wrong IRI. Valid input such as
  `[ ex:p ex:o ] .` was rejected, and invalid escapes were accepted. To correct Turtle data that
  uses these escapes, load it into a fresh graph. A second import into the same graph adds the
  right terms and keeps the wrong ones. A number that ends a statement now needs a space before a
  name that starts with `e`: `1. e:s`, not `1.e:s`, which is an error.
- `RDF.PARSE` reads the data like `RDF.INSERT` and returns its errors, with the options `FORMAT` and `BASE` (#316). Before,
  it returned `OK` for any input. `Parser` in the parser crate, which did the same, is removed; use the parsers in `formats`.
- The Cypher property of a string that looks like a number or boolean, such as `"010"`, is a
  string. Only the datatype decides the type (#203). Import the data again to change existing
  properties.
- `RDF.DELETE ... ORPHANS` also removes a subject that had a literal or a type, when it has no
  statement, label or property left.
- Simple RDF collections in the default graph are stored as statements in addition to the
  array property, so SPARQL finds them (#215). Import them again into existing graphs.
- Patterns after a subquery at the start of a query look up its nodes by id. They previously
  compared each solution with all nodes.
- `FROM` and `FROM NAMED` choose the graphs of a query (#56). They were previously ignored
  in `SELECT` and `ASK`, and an error in `CONSTRUCT`.
- `GRAPH <iri>` and `GRAPH ?g` match named graphs and bind `?g`. They previously
  ignored the graph name and returned statements of the default graph (#122).
- `PUT` and `POST` of the Graph Store endpoint return 201 only for the request that created the graph, also with
  concurrent requests (#320). The Valkey account needs `+multi +exec +exists` for writes. Writes to the default graph no longer take
  seconds longer in large datasets.
- `FILTER`, `BIND`, `ORDER BY`, `EXISTS` and `MINUS` read the values of stored
  literals. Conditions such as `?age > 30` or `?name = "Alice"` previously
  returned wrong rows or an error.
- Arithmetic returns the SPARQL result type, including for stored literals, and
  `ORDER BY` sorts integers beyond 64 bits exactly (#205).
- Two statements of a query can match the same triple. Queries such as
  `?x :p 1 . ?x :p ?y` previously lost those rows.
- `OPTIONAL`, `MINUS`, `GRAPH ?g` and groups do not see values from outside, and
  variables that are unbound join with later patterns.
- Queries such as `OPTIONAL { ?w :p :a } MINUS { ?y :q ?z . ?w :p ?y }` no longer keep
  solutions that `MINUS` removes, or fail with `Variable ... not found`.
- `xsd:integer` cuts negative numbers towards zero, and `xsd:string` gives the canonical
  form of numbers and booleans (#217).
- `!=` is true between text with a language tag and any other literal, and an error for
  literals with invalid text (#218).
- `IRI` resolves relative text against `BASE`, and `COALESCE()` is an error for each
  solution instead of the whole query (#219).
- `TRUE` and `False` are read in any case (#220).
- Variables can have any name, such as `?null`, `?end`, `?1` or `?é` (#224).
- Two identical literals with an invalid number, such as `"x"^^xsd:integer`, are equal.
- A query that uses an unsupported function is an error. The filter was
  previously ignored in some cases.

### Security

- Deeply nested or very long SPARQL queries are errors. They previously overflowed the stack and
  ended the server process, or blocked it. See "Query limits" in `docs/reference/SPARQL.md`.

## [0.1.0] - 2026-12-26

### Added
- `falkorsemantic-http`, an opt-in read-only SPARQL 1.1 Protocol endpoint with
  deny-by-default per-dataset read and write grants for HTTP callers (#168).
- Initial release: Redis module with RDF parsing, graph mapping and SPARQL querying
- Initial project setup with Cargo workspace
- Parser crate for semantic data parsing
- Mapper crate for graph structure mapping
- Redis module crate for integration
- CI/CD pipeline with GitHub Actions
- Docker Compose development environment
- Integration test framework
- Comprehensive documentation (README, CONTRIBUTING, SECURITY)
- Development tools (Makefile, rustfmt, clippy configurations)
- Documentation templates for features and bug reports

### Changed
- Upgraded the Docker base image and e2e test harness to FalkorDB 6.2.0, which runs
  on Valkey 9.2 by default. The container entrypoint now delegates to the upstream
  FalkorDB `run.sh` (inheriting its non-root server, TLS and Valkey data preflight).
  Volumes written by Redis 7.4+ must be migrated; see the
  [FalkorDB Valkey migration guide](https://github.com/FalkorDB/FalkorDB/blob/main/docs/valkey-migration.md).
- `RDF.INSERT ... ATOMIC` refuses input too large for one transaction before writing anything. The
  limit is about 150 subjects with one edge each, or 300 edges on one subject.
- An `RDF.BULK_INSERT` batch is no longer one transaction: when a statement fails, the others in its
  batch are stored. `batches_processed` counts only batches without a failed statement.

### Fixed
- Turtle shorthand numbers keep their source spelling as the RDF lexical form
  (`01`, `+0.250`, `1.E+03`), so `01` and `"1"^^xsd:integer` remain distinct terms.
  INTEGER values are no longer limited to 64 bits, and `1.e:s` again lexes as `1`
  `.` `e:s`. Native Cypher properties and collection arrays are rendered from the
  parsed value, so `(010)` stores `[10]` rather than reaching Cypher as octal.
  Explicitly typed numeric and boolean literals project by their declared
  datatype (`"1"^^xsd:boolean` as `true`, `"5"^^xsd:double` as `5.0`).
  Triples statements now require their terminating `.`; a dot attached to a
  prefixed name or blank-node label (`ex:o.`) still terminates the statement, and
  escaped local names expand to the escaped character (`ex:a\/b` is `…a/b`).
  Graphs loaded by earlier versions store such numbers in normalized form
  (`01` as `1`), and resources named with escaped Turtle local names keep the
  backslash in their IRI (`ex:a\_b` as `…a\_b`). Replaying the source adds the
  corrected term or resource next to the old one instead of replacing it. To
  migrate, load the source into a fresh graph, verify it (including lookups by
  IRI), then switch to it.
- `RDF.INSERT ... ATOMIC` and `RDF.BULK_INSERT` lost or mixed up subjects when one query held several,
  and large batches could crash the server. Reload graphs that were loaded with either command from
  their source RDF into a fresh graph. Protect the replacement before loading it and follow the
  [bulk recovery instructions](README.md#rdfbulk_insert) to verify data, constraints and access.
- A subject is written in one statement, including its type labels, properties and collection
  arrays. Oversized subject queries are rejected before any writes in that batch.
- `STOPONERROR` and `MAXERRORS` now stop `RDF.BULK_INSERT`, for every supported format and also after
  a line that cannot be parsed, and the reply keeps the counts of what was stored.

### Security
- Added security audit in CI pipeline
- Implemented SECURITY.md with vulnerability reporting process

[Unreleased]: https://github.com/FalkorDB/FalkorSemantic/compare/v0.3.0...HEAD
[0.3.0]: https://github.com/FalkorDB/FalkorSemantic/compare/v0.2.1...v0.3.0
[0.2.1]: https://github.com/FalkorDB/FalkorSemantic/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/FalkorDB/FalkorSemantic/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/FalkorDB/FalkorSemantic/tree/v0.1.0
