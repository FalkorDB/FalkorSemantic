# Compliance Report

<!-- Generated. To refresh it, see "Refreshing this report" below. -->

A SPARQL query can be accepted by the parser and still fail or give a wrong answer, so
syntax and execution are reported separately.

- **Passed**: ran and gave the right answer.
- **Failed**: ran and gave a wrong answer, or an error on a feature the project claims.
- **Unsupported**: needs a feature that the project documents as not implemented.
- **Skipped**: not run.
- **Passed %**: passed tests as a percentage of passed, failed and unsupported ones
  together. A dash means that nothing was executed.

## Syntax

These are the project's own short parser cases. They are not a W3C test suite, and passing
them does not mean that a query can be executed. All 993 W3C tests
for Turtle, TriG, N-Triples, N-Quads and RDF/XML run as unit tests and pass. Of the 468 W3C tests
that convert JSON-LD 1.1 to RDF, 440 pass. `tests-compliance/tests/jsonld11.rs` lists the others with
the reasons. Of the 269 W3C tests that RDF 1.2 adds to the formats, 256 pass; the others are in
`tests-compliance/tests/rdf12.rs`. All 170 tests of RDFa 1.1 in HTML5 and all 98 W3C tests of SHACL
Core pass, too.

| Cases | Passed | Failed | Unsupported | Skipped | Passed % |
|---|---|---|---|---|---|
| RDF 1.1 Turtle | 28 | 0 | 0 | 0 | 100.0% |
| RDF 1.1 N-Triples | 18 | 0 | 0 | 0 | 100.0% |
| RDF 1.1 N-Quads | 4 | 0 | 0 | 0 | 100.0% |
| SPARQL 1.1 Query Syntax | 72 | 0 | 0 | 0 | 100.0% |
| SPARQL 1.1 Update Syntax | 12 | 0 | 0 | 0 | 100.0% |

## SPARQL query execution

These are official W3C SPARQL 1.0, 1.1 and 1.2 query and update evaluation tests, unmodified, from
[w3c/rdf-tests](https://github.com/w3c/rdf-tests/tree/d50a26826f57e04c356d5c30f47fc03125d2a370/sparql)
at revision `d50a26826f57e04c356d5c30f47fc03125d2a370`.
They run against the module loaded in FalkorDB.

| Area | Passed | Failed | Unsupported | Skipped | Passed % |
|---|---|---|---|---|---|
| sparql10/algebra | 14 | 0 | 0 | 0 | 100.0% |
| sparql10/ask | 4 | 0 | 0 | 0 | 100.0% |
| sparql10/basic | 28 | 0 | 0 | 0 | 100.0% |
| sparql10/bnode-coreference | 1 | 0 | 0 | 0 | 100.0% |
| sparql10/boolean-effective-value | 7 | 0 | 0 | 0 | 100.0% |
| sparql10/bound | 1 | 0 | 0 | 0 | 100.0% |
| sparql10/cast | 7 | 0 | 0 | 0 | 100.0% |
| sparql10/construct | 5 | 0 | 0 | 0 | 100.0% |
| sparql10/dataset | 12 | 0 | 0 | 0 | 100.0% |
| sparql10/distinct | 11 | 0 | 0 | 0 | 100.0% |
| sparql10/expr-builtin | 25 | 0 | 0 | 0 | 100.0% |
| sparql10/expr-equals | 15 | 0 | 0 | 0 | 100.0% |
| sparql10/expr-ops | 18 | 0 | 0 | 0 | 100.0% |
| sparql10/graph | 21 | 0 | 0 | 0 | 100.0% |
| sparql10/i18n | 5 | 0 | 0 | 0 | 100.0% |
| sparql10/open-world | 15 | 0 | 0 | 0 | 100.0% |
| sparql10/optional | 7 | 0 | 0 | 0 | 100.0% |
| sparql10/optional-filter | 5 | 0 | 0 | 0 | 100.0% |
| sparql10/reduced | 2 | 0 | 0 | 0 | 100.0% |
| sparql10/regex | 21 | 0 | 0 | 0 | 100.0% |
| sparql10/solution-seq | 13 | 0 | 0 | 0 | 100.0% |
| sparql10/sort | 14 | 0 | 0 | 0 | 100.0% |
| sparql10/triple-match | 4 | 0 | 0 | 0 | 100.0% |
| sparql10/type-promotion | 30 | 0 | 0 | 0 | 100.0% |
| sparql11/add | 8 | 0 | 0 | 0 | 100.0% |
| sparql11/aggregates | 42 | 0 | 0 | 5 | 100.0% |
| sparql11/basic-update | 13 | 0 | 0 | 0 | 100.0% |
| sparql11/bind | 10 | 0 | 0 | 0 | 100.0% |
| sparql11/bindings | 29 | 0 | 1 | 0 | 96.6% |
| sparql11/cast | 5 | 0 | 0 | 1 | 100.0% |
| sparql11/clear | 4 | 0 | 0 | 0 | 100.0% |
| sparql11/construct | 5 | 0 | 0 | 2 | 100.0% |
| sparql11/copy | 6 | 0 | 0 | 0 | 100.0% |
| sparql11/delete | 19 | 0 | 0 | 0 | 100.0% |
| sparql11/delete-data | 6 | 0 | 0 | 0 | 100.0% |
| sparql11/delete-insert | 9 | 0 | 0 | 8 | 100.0% |
| sparql11/delete-where | 6 | 0 | 0 | 0 | 100.0% |
| sparql11/drop | 4 | 0 | 0 | 0 | 100.0% |
| sparql11/exists | 6 | 0 | 0 | 0 | 100.0% |
| sparql11/functions | 64 | 0 | 12 | 0 | 84.2% |
| sparql11/grouping | 4 | 0 | 0 | 2 | 100.0% |
| sparql11/move | 6 | 0 | 0 | 0 | 100.0% |
| sparql11/negation | 12 | 0 | 0 | 0 | 100.0% |
| sparql11/project-expression | 7 | 0 | 0 | 0 | 100.0% |
| sparql11/property-path | 33 | 0 | 0 | 0 | 100.0% |
| sparql11/service | 6 | 0 | 1 | 0 | 85.7% |
| sparql11/subquery | 16 | 0 | 0 | 0 | 100.0% |
| sparql11/update-silent | 13 | 0 | 0 | 0 | 100.0% |
| sparql12/codepoint-escapes | 5 | 0 | 0 | 9 | 100.0% |
| sparql12/eval-triple-terms | 39 | 2 | 0 | 0 | 95.1% |
| sparql12/expression | 3 | 1 | 1 | 0 | 60.0% |
| sparql12/grouping | 1 | 0 | 1 | 0 | 50.0% |
| sparql12/lang-basedir | 3 | 0 | 5 | 5 | 37.5% |
| sparql12/rdf11 | 3 | 0 | 0 | 0 | 100.0% |
| **All** | 672 | 3 | 21 | 32 | 96.5% |

The subset is every area of the W3C query and update evaluation tests except:

- `entailment`, which needs queries that infer. `RDF.INFER` stores the results of some rules instead.
- `csv-tsv-res` and `json-res`, which test result formats and not evaluation.

No test was left out because it fails. Computed numbers are compared by value, because SPARQL
does not say how to write them and the W3C files use several forms. All other terms must
match exactly.

### Accepted by the parser is not the same as executed

| Feature | Parser | Execution |
|---------|--------|-----------|
| `SELECT`, `ASK` | Accepted | Executed |
| `CONSTRUCT` | Accepted without `GROUP BY` | Executed |
| `DESCRIBE` | Accepted | Executed. The W3C evaluation tests do not cover it |
| `SERVICE` | Accepted | Executed for the endpoints that the server allows. An error with a variable or in `EXISTS` |
| `GRAPH` | Accepted | Executed on the stored named graphs |
| `FROM`, `FROM NAMED` | Accepted | Executed on the stored named graphs of the queried key |
| Property paths | Accepted | Executed. The `*`, `+` and `?` paths of a query can connect at most 1,000,000 pairs of nodes |
| SPARQL Update | Accepted | Executed by `RDF.UPDATE`. `LOAD` gets the documents that the server allows |

### SPARQL query execution: failed

- values in triple terms are compared by their text (#275) (2): `sparql12/eval-triple-terms/op-2`, `sparql12/eval-triple-terms/order-2`
- the truth of texts with a language and of invalid booleans follows SPARQL 1.1 (#275) (1): `sparql12/expression/not-not`

### SPARQL query execution: unsupported

- `CONSTRUCT` with `GROUP BY` (#220) (1): `sparql11/bindings/values-construct-group-by`
- `ENCODE_FOR_URI` (#221) (2): `sparql11/functions/encode01`, `sparql11/functions/encode01-non-bmp`
- `MD5` and the `SHA` functions (#221) (10): `sparql11/functions/md5-01`, `sparql11/functions/md5-02`, `sparql11/functions/sha1-01`, `sparql11/functions/sha1-02`, `sparql11/functions/sha256-01`, `sparql11/functions/sha256-02`, `sparql11/functions/sha384-01`, `sparql11/functions/sha384-02`, `sparql11/functions/sha512-01`, `sparql11/functions/sha512-02`
- `SERVICE` with a variable (#58) (1): `sparql11/service/service5`
- The base direction of texts (#275) (5): `sparql12/expression/triple-on-str-literals`, `sparql12/lang-basedir/langdir-literal`, `sparql12/lang-basedir/datatype`, `sparql12/lang-basedir/concat`, `sparql12/lang-basedir/contains`
- The alias of an aggregate in a later expression of `SELECT` (#276) (1): `sparql12/grouping/select-variable-reuse`
- `STRLANGDIR` (#275) (1): `sparql12/lang-basedir/strlangdir`

### SPARQL query execution: skipped

- Tests syntax only (27): `sparql11/aggregates/agg08`, `sparql11/aggregates/agg09`, `sparql11/aggregates/agg10`, `sparql11/aggregates/agg11`, `sparql11/aggregates/agg12`, `sparql11/construct/constructwhere05`, `sparql11/construct/constructwhere06`, `sparql11/delete-insert/dawg-delete-insert-03`, `sparql11/delete-insert/dawg-delete-insert-03b`, `sparql11/delete-insert/dawg-delete-insert-05`, `sparql11/delete-insert/dawg-delete-insert-06`, `sparql11/delete-insert/dawg-delete-insert-07`, `sparql11/delete-insert/dawg-delete-insert-07b`, `sparql11/delete-insert/dawg-delete-insert-08`, `sparql11/delete-insert/dawg-delete-insert-09`, `sparql11/grouping/group06`, `sparql11/grouping/group07`, `sparql12/codepoint-escapes/codepoint-esc-01-bad`, `sparql12/codepoint-escapes/codepoint-esc-02-bad`, `sparql12/codepoint-escapes/codepoint-esc-03-bad`, `sparql12/codepoint-escapes/codepoint-esc-04-bad`, `sparql12/codepoint-escapes/surrogate-esc-01-bad`, `sparql12/codepoint-escapes/surrogate-esc-02-bad`, `sparql12/codepoint-escapes/surrogate-esc-03-bad`, `sparql12/codepoint-escapes/surrogate-esc-04-bad`, `sparql12/codepoint-escapes/surrogate-esc-05-bad`, `sparql12/lang-basedir/langdir-literal-invalid`
- The expected file writes stored numbers differently than the data: `0.0` for `0E1` (1): `sparql11/cast/cast-decimal`
- The data has texts with a base direction, which is not supported (#275) (4): `sparql12/lang-basedir/haslang`, `sparql12/lang-basedir/haslangdir`, `sparql12/lang-basedir/lang`, `sparql12/lang-basedir/langdir`

## Refreshing this report

```bash
# Run the W3C evaluation tests, or one of them (requires Docker)
./scripts/run-e2e-tests.sh w3c/
./scripts/run-e2e-tests.sh w3c/sparql11/bind/bind01

# Run them all and write this file
UPDATE_COMPLIANCE=1 ./scripts/run-e2e-tests.sh w3c/
```

Every pull request runs the evaluation tests against its own build. The run fails if a case
that passed before now fails, if a case listed as failing or unsupported now passes, or if
this file does not match the results. The expected failures are in
`tests-e2e/src/w3c_expectations.rs`.
