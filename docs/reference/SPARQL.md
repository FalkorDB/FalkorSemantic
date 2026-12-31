# SPARQL Feature Support Matrix

FalkorSemantic implements a subset of SPARQL 1.1 Query Language. This document details the current feature support status. For measured results of the W3C evaluation tests, see [COMPLIANCE.md](../../COMPLIANCE.md).

## Query Forms

| Feature | Status | Notes |
|---------|--------|-------|
| SELECT | ✅ Full | Variable projection, DISTINCT, REDUCED |
| CONSTRUCT | ✅ | Without `GROUP BY` outside a subquery |
| ASK | ✅ Full | Boolean existence queries |
| DESCRIBE | ✅ | Statements of each resource and of the blank nodes they lead to, from the default graph |

## Graph Patterns

### Basic Patterns

| Feature | Status | Example |
|---------|--------|---------|
| Triple patterns | ✅ | `?s ?p ?o` |
| Basic Graph Pattern (BGP) | ✅ | Multiple triples in `{}` |
| Empty pattern | ✅ | `{}` |
| Filter placement | ✅ | FILTER within BGP |

### Optional & Union

| Feature | Status | Example |
|---------|--------|---------|
| OPTIONAL | ✅ | `OPTIONAL { ?s ?p ?o }` |
| Nested OPTIONAL | ✅ | Multiple levels |
| UNION | ✅ | `{ ... } UNION { ... }` |
| Multiple UNION | ✅ | Three or more alternatives |
| Nested UNION | ✅ | Inside a group, `OPTIONAL`, `MINUS`, `GRAPH` or `EXISTS` |

### Negation

| Feature | Status | Example |
|---------|--------|---------|
| MINUS | ✅ | `MINUS { ?s ?p ?o }` |
| NOT EXISTS | ✅ | `FILTER NOT EXISTS { ... }` |
| EXISTS | ✅ | `FILTER EXISTS { ... }` |

### Inline Data

| Feature | Status | Example |
|---------|--------|---------|
| VALUES (inline) | ✅ | `VALUES ?x { 1 2 3 }` |
| VALUES (multi-var) | ✅ | `VALUES (?x ?y) { (1 2) (3 4) }` |
| UNDEF in VALUES | ✅ | `VALUES (?x ?y) { (1 UNDEF) }` |

### Other Patterns

| Feature | Status | Example |
|---------|--------|---------|
| BIND | ✅ | `BIND (?a + ?b AS ?sum)` |
| SERVICE | ✅ | `SERVICE <http://example.org/sparql> { ?s ?p ?o }`, see "Federated Queries" |
| GRAPH (named) | ✅ | See "Named Graphs" |

## Property Paths

| Path Type | Syntax | Status | Matches |
|-----------|--------|--------|---------|
| Sequence | `a/b` | ✅ | One solution for each route |
| Alternative | `a\|b` | ✅ | One solution for each route |
| Inverse | `^a` | ✅ | One solution for each statement |
| Negated set | `!a`, `!(a\|^b)` | ✅ | One solution for each statement |
| Zero-or-one | `a?` | ✅ | Each pair of nodes once |
| Zero-or-more | `a*` | ✅ | Each pair of nodes once |
| One-or-more | `a+` | ✅ | Each pair of nodes once |

`a{n}`, `a{n,m}` and `a{n,}` are not part of SPARQL 1.1 and are a parse error.

`?`, `*` and `+` start at a constant or at the values that a variable has so far, and read only the
statements of the nodes they reach. Without either, or if the repeated part has a `?`, `*` or `+`
itself, they read all statements that match the path. So they do after a random value such as
`RAND()`, and after 1,000 steps in a row if the limit allows it. One path can read at most 1,000,000
statements, and all paths of a query can connect 1,000,000 pairs of nodes. More are an error, so
give one end of a path in a large graph.

## Solution Modifiers

| Feature | Status | Notes |
|---------|--------|-------|
| DISTINCT | ✅ | Remove duplicates |
| REDUCED | ✅ | Allow but don't require duplicates |
| ORDER BY | ✅ | ASC, DESC, multiple keys |
| LIMIT | ✅ | Limit result count |
| OFFSET | ✅ | Skip results |
| GROUP BY | ✅ | Variables and expressions |
| HAVING | ✅ | Conditions on groups |

### Examples

```sparql
# Pagination
SELECT ?s ?p ?o
WHERE { ?s ?p ?o }
ORDER BY ?s
LIMIT 100
OFFSET 200
```

## Aggregates

| Function | Status | Notes |
|----------|--------|-------|
| COUNT | ✅ | `COUNT(*)`, `COUNT(?x)` and `DISTINCT`; leaves out unbound values |
| SUM | ✅ | `xsd:integer`, `xsd:decimal`, `xsd:float` or `xsd:double`, as for `+`; an integer sum beyond 64 bits is an error |
| AVG | ✅ | At least `xsd:decimal`; 0 without a solution |
| MIN | ✅ | Compares as `ORDER BY` does |
| MAX | ✅ | Compares as `ORDER BY` does |
| GROUP_CONCAT | ✅ | With `SEPARATOR`; the order of the values is not specified |
| SAMPLE | ✅ | Any bound value of the group |

If a value in a group is unbound or an error, as in `SUM` over text, the aggregate is
unbound. `COUNT` and `SAMPLE` leave such a value out.

```sparql
SELECT ?class (COUNT(?s) AS ?count)
WHERE { ?s a ?class }
GROUP BY ?class
HAVING (COUNT(?s) > 10)
ORDER BY DESC(?count)
```

## Built-in Functions

A query that uses a function marked ❌ is an error. If an expression fails for one
solution, for example `?name + 1` where `?name` is not a number, only that
evaluation fails: `FILTER` removes the solution and `BIND` leaves its variable unbound.

### Term Functions

| Function | Status | Description |
|----------|--------|-------------|
| STR | ✅ | Lexical form of a literal, or the text of an IRI |
| LANG | ✅ | Get language tag, without the base direction |
| LANGDIR | ✅ | Get [base direction](RDF_MAPPING.md#base-direction): `ltr`, `rtl` or an empty text (SPARQL 1.2) |
| DATATYPE | ✅ | Get datatype IRI |
| IRI / URI | ✅ | From a string; relative text is resolved against `BASE` |
| BNODE | ✅ | New blank node; the same label gives the same node in the `BIND`, `FILTER` and `SELECT` expressions for one solution. A pattern between them makes new solutions. A query can have 64 calls with a label |
| STRDT | ✅ | Literal with a datatype |
| STRLANG | ✅ | Literal with a language tag |
| STRLANGDIR | ✅ | Literal with a language tag and a base direction (SPARQL 1.2) |
| TRIPLE | ✅ | [Triple term](#triple-terms) from its parts |
| SUBJECT / PREDICATE / OBJECT | ✅ | Part of a triple term |
| UUID | ✅ | New `urn:uuid:` IRI |
| STRUUID | ✅ | New UUID string |

### Term Tests

| Function | Status | Description |
|----------|--------|-------------|
| isIRI / isURI | ✅ | Test if IRI |
| isBLANK | ✅ | Test if blank node |
| isLITERAL | ✅ | Test if literal |
| isNUMERIC | ✅ | Test if numeric |
| isTRIPLE | ✅ | Test if triple term |
| hasLANG | ✅ | Test if the literal has a language tag |
| hasLANGDIR | ✅ | Test if the literal has a base direction (SPARQL 1.2) |
| BOUND | ✅ | Test if bound |
| sameTerm | ✅ | RDF term equality |

### String Functions

| Function | Status | Description |
|----------|--------|-------------|
| STRLEN | ✅ | String length |
| SUBSTR | ✅ | Substring |
| UCASE | ✅ | Uppercase |
| LCASE | ✅ | Lowercase |
| STRSTARTS | ✅ | String starts with |
| STRENDS | ✅ | String ends with |
| CONTAINS | ✅ | String contains |
| STRBEFORE | ✅ | Text before a match |
| STRAFTER | ✅ | Text after a match |
| ENCODE_FOR_URI | ✅ | Percent-encoded text, see [Hash functions](#hash-functions) for the limits |
| CONCAT | ✅ | String concatenation |
| REPLACE | ✅ | Regex replace, with the flags of `REGEX`; captured groups such as `$1` only in a constant. A pattern that matches the empty text is an error |
| REGEX | ✅ | Regex match with the constant flags `i`, `m`, `s`, `x` and `q` |
| langMatches | ✅ | Match a language range |

### Numeric Functions

| Function | Status | Description |
|----------|--------|-------------|
| ABS | ✅ | Absolute value |
| ROUND | ✅ | Round to nearest |
| CEIL | ✅ | Ceiling |
| FLOOR | ✅ | Floor |
| RAND | ✅ | Random number |

### Date/Time Functions

| Function | Status | Description |
|----------|--------|-------------|
| NOW | ✅ | Time of the query in UTC |
| YEAR | ✅ | Year of an `xsd:dateTime` |
| MONTH | ✅ | Month |
| DAY | ✅ | Day |
| HOURS | ✅ | Hours |
| MINUTES | ✅ | Minutes |
| SECONDS | ✅ | Seconds |
| TIMEZONE | ✅ | Time zone as `xsd:dayTimeDuration` |
| TZ | ✅ | Time zone as text |

### Hash Functions

| Function | Status | Description |
|----------|--------|-------------|
| MD5 | ✅ | MD5 hash of a text without a language, as hexadecimal digits |
| SHA1 | ✅ | SHA-1 hash |
| SHA256 | ✅ | SHA-256 hash |
| SHA384 | ✅ | SHA-384 hash |
| SHA512 | ✅ | SHA-512 hash |

FalkorDB cannot compute these functions and `ENCODE_FOR_URI`. So for each call, the module first reads
the different texts that it can get with a query of its own, and computes their values. This has limits:

- Each call evaluates its pattern once more. A query can have at most 16 calls, and the patterns of all
  calls together at most 16 MiB with full IRIs.
- A call can get at most 100,000 different texts, and the texts and values of a query can have at most
  64 MiB. To stay below, move the call after the patterns that restrict the solutions.
- They are not supported inside `EXISTS`, and not together with `RAND`, `UUID`, `STRUUID` or `BNODE` in
  the call or in the pattern before it.

### Conditional Functions

| Function | Status | Description |
|----------|--------|-------------|
| IF | ✅ | `IF(condition, then, else)` |
| COALESCE | ✅ | First non-error value |
| EXISTS | ✅ | Pattern existence |
| NOT EXISTS | ✅ | Pattern non-existence |
| IN | ✅ | `?x IN (1, 2, 3)` |
| NOT IN | ✅ | `NOT (?x IN (...))` |

## Operators

### Comparison Operators

| Operator | Status |
|----------|--------|
| `=` | ✅ |
| `!=` | ✅ |
| `<` | ✅ |
| `>` | ✅ |
| `<=` | ✅ |
| `>=` | ✅ |

### Logical Operators

| Operator | Status |
|----------|--------|
| `&&` (AND) | ✅ |
| `\|\|` (OR) | ✅ |
| `!` (NOT) | ✅ |

### Arithmetic Operators

| Operator | Status |
|----------|--------|
| `+` | ✅ |
| `-` | ✅ |
| `*` | ✅ |
| `/` | ✅ |

Operators work on the values of stored literals and follow the SPARQL type rules:

- The result has the wider type of the operands: `xsd:integer`, `xsd:decimal`,
  `xsd:float`, then `xsd:double`. Dividing two integers gives an `xsd:decimal`.
- Integers use 64 bits and other numbers use a double, so `xsd:decimal` results
  have 15 significant digits. An integer that does not fit in 64 bits is also used
  as a double, so `=`, `<` and the other operators can treat two such integers as
  equal. `ORDER BY` compares integers of any size exactly.
- `=` compares numbers, strings, booleans and `xsd:dateTime` by value, and IRIs and
  blank nodes as RDF terms. Two different literals are an error rather than unequal
  if the datatype of either is not one of these or its text is invalid, as in
  `"x"^^xsd:integer`. Text with a language tag is unequal to every other term.
- `xsd:string` gives the canonical form of a number or boolean, so `"1.50"^^xsd:decimal`
  becomes `"1.5"`, while `STR` gives the stored text. `xsd:integer` cuts off the fraction.
- `IRI` of text that is not an IRI, or of relative text without `BASE`, is an error.
- Comparing two dates or times, and functions such as `YEAR`, need years from 0000 to 9999.
  Other years are an error.

## Subqueries

A `SELECT` in a group is evaluated on its own, and its solutions join with the
rest of the group. Only the variables it selects are visible outside, and values from
outside are not visible inside.

```sparql
SELECT ?name ?friends WHERE {
  ?person <http://example.org/name> ?name .
  { SELECT ?person (COUNT(?friend) AS ?friends)
    WHERE { ?person <http://example.org/knows> ?friend }
    GROUP BY ?person }
}
```

| Feature | Status | Notes |
|---------|--------|-------|
| SELECT subqueries | ✅ | With `DISTINCT`, `GROUP BY`, `HAVING`, `ORDER BY`, `LIMIT` and `OFFSET` |
| Nested subqueries | ✅ | See "Query limits" for the depth |

The solutions of a subquery are held in memory while the query runs, also if the outer
query has a `LIMIT`. To bound the memory of each query, set FalkorDB's
[`QUERY_MEM_CAPACITY`](https://docs.falkordb.com/getting-started/configuration.html),
which is unlimited by default. A query that exceeds it is an error.

## Named Graphs

Patterns outside a `GRAPH` clause match the default graph. `GRAPH <iri>` matches
one named graph, and `GRAPH ?g` matches each named graph in turn and binds `?g`
to its name, which is a blank node if the graph was imported with one.

```sparql
SELECT ?g ?name WHERE {
  GRAPH ?g { ?person <http://example.org/name> ?name }
}
```

A named graph exists while it holds at least one statement, so `GRAPH ?g { }`
lists the graphs that are not empty.

`FROM` and `FROM NAMED` choose the graphs of a query among the named graphs of the
queried key. They never read another key or load a document. As in SPARQL, a query with
either clause does not see the default graph of the key:

- Patterns outside `GRAPH` match the merge of the `FROM` graphs, or nothing without
  `FROM`. A statement that is in several of them matches once.
- `GRAPH` matches only the `FROM NAMED` graphs.

If one import uses the same blank node label in several graphs, the merge keeps it as one
node, so a query can join over it. This is a deliberate difference from SPARQL 1.1, which requires
a separate node for each graph. Oxigraph does the same. Blank nodes of separate imports are always
different, except for [N-Triples](COMMANDS.md#blank-nodes-of-n-triples).

```sparql
SELECT ?name ?g
FROM <http://example.org/people>
FROM NAMED <http://example.org/2024>
FROM NAMED <http://example.org/2025>
WHERE {
  ?person <http://example.org/name> ?name .
  GRAPH ?g { ?person a <http://example.org/Member> }
}
```

| Feature | Status | Notes |
|---------|--------|-------|
| GRAPH clause | ✅ | Matches only the named graph |
| FROM | ✅ | Merge of named graphs |
| FROM NAMED | ✅ | Restricts `GRAPH` |
| Graph variable | ✅ | Binds the graph name |

## Triple Terms

Queries and updates can use the triple terms of
[SPARQL 1.2](https://www.w3.org/TR/sparql12-query/), known from RDF-star:

```sparql
SELECT ?person ?age ?source WHERE {
  ?person ex:age ?age {| ex:source ?source |} .
}
```

This is short for `?person ex:age ?age . ?r rdf:reifies <<( ?person ex:age ?age )>> ; ex:source ?source`.
A statement in a triple term is not a statement of the graph on its own.

- `=` compares the values in triple terms, so a term with `1` equals one with `1.0`. `sameTerm`, joins
  and `DISTINCT` compare the terms themselves.
- `ORDER BY` puts triple terms after all others and sorts them by subject, predicate and object, with
  objects in the same order as outside of triple terms.
- A pattern with a variable in a triple term reads all objects that the rest of the statement matches.
  Name its subject or predicate where possible.
- `!`, `&&` and `||` treat all terms as in SPARQL 1.1, not as in SPARQL 1.2.

## Federated Queries

`SERVICE` gets a part of the solutions from another SPARQL endpoint:

```sparql
PREFIX foaf: <http://xmlns.com/foaf/0.1/>
SELECT ?name ?label WHERE {
  ?person foaf:name ?name ; foaf:based_near ?place .
  SERVICE <http://example.org/sparql> {
    ?place <http://www.w3.org/2000/01/rdf-schema#label> ?label
  }
}
```

The endpoint can also be in a variable:

```sparql
SELECT ?project ?title WHERE {
  { ?project <http://rdfs.org/ns/void#sparqlEndpoint> ?endpoint FILTER(ISIRI(?endpoint)) }
  SERVICE ?endpoint { ?project <http://purl.org/dc/terms/title> ?title }
}
```

The server only asks endpoints that its operator allows. Set the environment variable
`RDF_SERVICE_ENDPOINTS` of the server to their exact IRIs, separated by spaces. By default no
endpoint is allowed. Every user who can run `RDF.QUERY` can then send any query to these endpoints.

- The endpoint gets the text between the braces, with the `PREFIX` and `BASE` lines, as a `SELECT *`
  query. It gets no values from the rest of the query, so make the pattern specific, for example
  with `VALUES` or `LIMIT` in a subquery.
- An endpoint can return at most 10,000 solutions. All answers for a query can have at most 16 MiB
  and 100,000 values, where a variable without a value counts too. A query can have at most 8
  `SERVICE` clauses, and ask at most 8 endpoints, where each value of a variable counts. A clause
  inside of another one does not count, because the outer endpoint handles it.
- Answers must be in the SPARQL JSON results format. Their blank nodes are different from those of the
  graph and of all other answers, also with the same label.
- In `EXISTS` too, a clause asks its endpoint once, and not for each solution of the query. Variables
  from around the `EXISTS` are joined with the answer. It is an error if the clause uses them in another
  way, such as in a `FILTER`, `OPTIONAL`, `MINUS` or a path like `<p>*`. Put such a `FILTER` after the
  clause.
- A variable for an endpoint needs a value from a pattern that is joined with the clause, or from an
  earlier `SERVICE` clause. The server first finds all values, and then asks each endpoint once. A
  `FILTER` only limits these values if it is in a group of its own with the pattern, as above. It is an
  error if a solution has no value for the variable, or if the pattern has a function with a random value,
  such as `UUID`. In an `EXISTS`, the pattern can only use values from around it in a join. A value that
  is no IRI is like an endpoint that is not allowed, but a triple term is always an error. The server
  looks for the values of a clause when it is about to ask its endpoints, so values that are added to the
  graph after that give no solutions.
- If an endpoint is not allowed, fails or breaks a limit, the query is an error. With
  `SERVICE SILENT`, the clause then has one solution without values, except the one of a
  variable for the endpoint. More than 8 endpoints are an error also with `SILENT`.
- The query timeout includes the time of the endpoints, which are asked one after the other. Other
  clients do not wait for the endpoints, but they wait while the server then runs the query, as for
  every `RDF.QUERY`. At most 16 commands that contact other
  servers run at the same time.
- `RDF.QUERY` with `SERVICE` is an error in transactions (`MULTI`) and scripts, and `RDF.UPDATE` does
  not support `SERVICE`.
- The server does not follow redirects. It checks HTTPS certificates against the root certificates of
  Mozilla that are part of the module. It uses the proxy in `ALL_PROXY`, `HTTPS_PROXY` or
  `HTTP_PROXY`.

## SPARQL 1.1 Update

`RDF.UPDATE` executes SPARQL Update requests. `RDF.QUERY` and the HTTP query endpoint only read. The
HTTP server can also replace, extend and delete whole graphs; see "Graphs" in the README.

| Operation | Status | Notes |
|-----------|--------|-------|
| INSERT DATA, DELETE DATA | ✅ | Default and named graphs |
| DELETE / INSERT ... WHERE, DELETE WHERE | ✅ | With `WITH`, `USING` and `USING NAMED` |
| CLEAR, DROP | ✅ | Both remove the statements. A named graph without statements does not exist, and clearing it is no error |
| CREATE | ✅ | An error if the graph has statements, except with `SILENT` |
| ADD, COPY, MOVE | ✅ | A source without statements counts as an empty graph, so `COPY` and `MOVE` from it empty the target |
| LOAD | ✅ | For documents that the server allows, see [Loading Documents](#loading-documents) |

```sparql
PREFIX ex: <http://example.org/>
DELETE { ?person ex:status "new" }
INSERT { ?person ex:status "active" }
WHERE  { ?person ex:status "new" ; ex:logins ?n . FILTER(?n > 0) }
```

- The operations of a request, separated by `;`, run in order, and each sees the changes of
  those before it. No other command runs in between.
- Errors in the request, such as invalid syntax or a feature that is not supported, are found
  before the first change. If an operation fails later, for example `CREATE` of a graph that has
  statements, the changes made until then stay, except with
  [`ATOMIC`](COMMANDS.md#atomic-update). The failed operation can have made some of its
  changes too: statements are written in batches, and a subject with more than 200 new statements
  is written in several.
- The templates of one operation can delete and insert at most 1,000,000 statements each, with
  256 MiB of text. All `INSERT DATA` and `DELETE DATA` operations of a request share these 256 MiB.
  The number of `WHERE` results multiplied by the number of statements in a
  template has the same limit of 1,000,000, also if some of them give no statement. For
  operations with a `WHERE` pattern this is checked when the operation runs, so without
  `ATOMIC` the changes of earlier operations stay. This includes `ADD`, `COPY` and `MOVE`.
  Removing whole graphs has no limit: `CLEAR`, `DROP`, and the target that `COPY` and `MOVE`
  empty.
- Except for `LOAD`, `SILENT` only means that it is no error if a graph exists. Errors of the
  server, such as a missing permission, are always reported.
- `COPY` and `MOVE` read the source and check the limits before they empty the target. Only a
  failure of FalkorDB while they write can leave the target incomplete, and not with `ATOMIC`.
- A change of a part of an RDF list removes the Cypher array property of that list, also if the
  list is complete afterwards. SPARQL reads the list as before. To get a new array, delete the
  whole list and insert it again with new blank nodes, for example as `( 1 2 3 )`.
- Relationships of other applications in the same graph stay, as long as they have no `predicate`
  property with a text.
- `WITH <g>` sets the default graph of the pattern, and all named graphs stay visible.
  `USING` and `USING NAMED` work like `FROM` and `FROM NAMED`.

### Loading Documents

```sparql
LOAD <https://example.org/people.ttl> INTO GRAPH <http://example.org/people>
```

The server only gets documents that its operator allows. Set the environment variable
`RDF_REMOTE_DOCUMENTS` of the server to their exact IRIs, separated by spaces. By default no document
is allowed. The same setting allows [JSON-LD contexts](COMMANDS.md#supported-formats). Every user who
can write to a graph can then load these documents and see what is in them.

- Only `http` and `https` IRIs are possible. For files on the server, use `RDF.BULK_INSERT`.
- A redirect is followed if its target is in `RDF_REMOTE_DOCUMENTS` too. HTTPS certificates and proxies
  work as for [`SERVICE`](#federated-queries).
- The `Content-Type` decides the format. If it is not one for RDF, such as `text/plain`, the extension in
  the IRI decides, as for `RDF.BULK_INSERT`. The text must be in UTF-8, and relative IRIs use the IRI
  of the document. Statements of Notation3 that RDF cannot represent are left out.
- Without `INTO GRAPH`, named graphs in the document keep their names. With it, a document that has
  named graphs is an error.
- All documents are loaded before the first operation of the request changes anything, so if one is
  not allowed, fails or breaks a limit, nothing is changed. With `LOAD SILENT`, only that operation
  does nothing, and the others still run. An error of the database while it stores the statements is
  always reported, because a part of the document can be stored. Like other operations that cannot
  insert, it needs an existing graph key.
- A request can download at most 64 MiB, with the JSON-LD contexts of its documents. All of its
  documents can have at most 1,000,000 statements, including those of Notation3 that are left out.
  With the data of `INSERT DATA` and `DELETE DATA`, they can have 256 MiB of text once prefixes are
  replaced, including the graph of each statement. `TIMEOUT` (default: 30 seconds) limits the time
  to get all of them.
- Other clients do not wait for the download, but they wait while the server stores the statements. If the
  client disconnects, the update still runs.
- `LOAD` is an error in transactions (`MULTI`) and scripts.

## Performance Considerations

### Well-Optimized Patterns

- Simple triple patterns with bound subjects
- Filters that reduce early
- Property paths that start or end at a constant or a bound variable
- Small result sets with aggregation

### Patterns to Avoid

- Cartesian products (unconnected patterns)
- `SELECT *` on large graphs
- `*` and `+` paths with nothing known about either end
- Complex regex on large datasets

### Query Hints

```sparql
# Use specific prefixes to help the optimizer
PREFIX foaf: <http://xmlns.com/foaf/0.1/>

# Bind constants early
SELECT ?name
WHERE {
  BIND(<http://example.org/alice> AS ?person)
  ?person foaf:name ?name .
}

# Use LIMIT with ORDER BY
SELECT ?s ?p ?o
WHERE { ?s ?p ?o }
ORDER BY ?s
LIMIT 1000
```

## See Also

- [Command Reference](COMMANDS.md) - RDF.QUERY command details
- [RDF Mapping](RDF_MAPPING.md) - How queries map to Cypher
- [Performance Guide](../guides/PERFORMANCE.md) - Query optimization

## Query limits

A query is an error if it exceeds one of these limits:

| Limit | Maximum |
|-------|---------|
| Nested brackets: `(`, `[` and `{` | 64 |
| Nested `!`, as in `!(!(...))` | 6 |
| Depth of the parsed query. A chain such as `1 + 1 + 1`, or repeated `OPTIONAL`, `FILTER` or `BIND` in one group, adds a level for each element | 256 |
| Triple patterns, not counting the `CONSTRUCT` template | 1,024 |
| Size of the graphs of `FROM`, `USING` or the protocol, once for each triple pattern, `GRAPH` clause and predicate of a property path of a query, or of all operations of an update. Each `*`, `+` or `?` of a property path and each call of a hash function or `ENCODE_FOR_URI` repeats all of these in its query. A graph counts as its IRI and 64 bytes | 64 MiB |
| Size of all names with their full IRIs, including the subject and graph of each statement. This is an estimate that is never too low, and usual names stay far below the limit | 256 MiB plus 200 times the size of the query |

To test a variable against many values, use `IN` or `VALUES`, which do not add levels.
