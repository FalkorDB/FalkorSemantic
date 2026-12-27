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
them does not mean that a query can be executed.

| Cases | Passed | Failed | Unsupported | Skipped | Passed % |
|---|---|---|---|---|---|
| RDF 1.1 Turtle | 28 | 0 | 0 | 0 | 100.0% |
| RDF 1.1 N-Triples | 18 | 0 | 0 | 0 | 100.0% |
| RDF 1.1 N-Quads | 4 | 0 | 0 | 0 | 100.0% |
| SPARQL 1.1 Query Syntax | 72 | 0 | 0 | 0 | 100.0% |
| SPARQL 1.1 Update Syntax | 12 | 0 | 0 | 0 | 100.0% |

### RDF 1.1 Turtle: known gaps

- Unicode escape sequences (\uXXXX, \UXXXXXXXX), low severity: Partial support - basic escapes work, full Unicode escapes need enhancement (Turtle 1.1 Section 6.1)
- Long literals with embedded quotes, low severity: Edge cases with triple-quoted strings containing quotes may not parse correctly (Turtle 1.1 Section 2.5.2)

## SPARQL query execution

These are official W3C SPARQL 1.0 and 1.1 query and update evaluation tests, unmodified, from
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
| sparql11/service | 0 | 0 | 7 | 0 | – |
| sparql11/subquery | 16 | 0 | 0 | 0 | 100.0% |
| sparql11/update-silent | 13 | 0 | 0 | 0 | 100.0% |
| **All** | 612 | 0 | 20 | 18 | 96.8% |

The subset is every area of the W3C query and update evaluation tests except:

- `entailment`, which needs inference rules that the project does not have.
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
| `SERVICE` | Accepted | Always an error |
| `GRAPH` | Accepted | Executed on the stored named graphs |
| `FROM`, `FROM NAMED` | Accepted | Executed on the stored named graphs of the queried key |
| Property paths | Accepted | Executed. The `*`, `+` and `?` paths of a query can connect at most 1,000,000 pairs of nodes |
| SPARQL Update | Accepted | Executed by `RDF.UPDATE`. `LOAD` is always an error, unless it is `SILENT` |

### SPARQL query execution: unsupported

- `CONSTRUCT` with `GROUP BY` (#220) (1): `sparql11/bindings/values-construct-group-by`
- `ENCODE_FOR_URI` (#221) (2): `sparql11/functions/encode01`, `sparql11/functions/encode01-non-bmp`
- `MD5` and the `SHA` functions (#221) (10): `sparql11/functions/md5-01`, `sparql11/functions/md5-02`, `sparql11/functions/sha1-01`, `sparql11/functions/sha1-02`, `sparql11/functions/sha256-01`, `sparql11/functions/sha256-02`, `sparql11/functions/sha384-01`, `sparql11/functions/sha384-02`, `sparql11/functions/sha512-01`, `sparql11/functions/sha512-02`
- `SERVICE` (#58) (7): `sparql11/service/service1`, `sparql11/service/service2`, `sparql11/service/service3`, `sparql11/service/service4a`, `sparql11/service/service5`, `sparql11/service/service6`, `sparql11/service/service7`

### SPARQL query execution: skipped

- Tests syntax only (17): `sparql11/aggregates/agg08`, `sparql11/aggregates/agg09`, `sparql11/aggregates/agg10`, `sparql11/aggregates/agg11`, `sparql11/aggregates/agg12`, `sparql11/construct/constructwhere05`, `sparql11/construct/constructwhere06`, `sparql11/delete-insert/dawg-delete-insert-03`, `sparql11/delete-insert/dawg-delete-insert-03b`, `sparql11/delete-insert/dawg-delete-insert-05`, `sparql11/delete-insert/dawg-delete-insert-06`, `sparql11/delete-insert/dawg-delete-insert-07`, `sparql11/delete-insert/dawg-delete-insert-07b`, `sparql11/delete-insert/dawg-delete-insert-08`, `sparql11/delete-insert/dawg-delete-insert-09`, `sparql11/grouping/group06`, `sparql11/grouping/group07`
- The expected file writes stored numbers differently than the data: `0.0` for `0E1` (1): `sparql11/cast/cast-decimal`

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
