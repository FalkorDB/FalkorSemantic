# W3C tests

The directories `sparql10`, `sparql11` and `sparql12` are unmodified copies from
<https://github.com/w3c/rdf-tests>, directory `sparql`, at commit
`d50a26826f57e04c356d5c30f47fc03125d2a370`. Do not edit them. `sparql12` has the areas with evaluation
tests only.

The directories in `rdf11` have the test files of the directories in `rdf/rdf11` at the same commit,
with a `LICENSE` where W3C has one. `tests-compliance/tests/rdf11.rs` runs them. The same is true of
`rdf12`, from `rdf/rdf12`, without the canonicalization tests and the copies of the RDF 1.1 tests, and
`tests-compliance/tests/rdf12.rs`.

The directory `json-ld11` has the unmodified files that the `toRdf` tests of
<https://github.com/w3c/json-ld-api>, directory `tests`, use, at commit
`fd4f7eb41f679fb73a54923143c473c3a1d06093`. `tests-compliance/tests/jsonld11.rs` runs them. They are
under the licence in `json-ld11/LICENSE.md`.

The directory `shacl/core` is an unmodified copy of `data-shapes-test-suite/tests/core` from
<https://github.com/w3c/data-shapes>, at commit `1dcbcbdf7bb5c8c887cca63bded4ef6666f8e439`.
`tests-compliance/tests/shacl.rs` runs it. It is under the licence in `shacl/LICENSE.md`.

The directory `rdfa11` has the unmodified files of `test-suite/test-cases/rdfa1.1/html5` from
<https://github.com/rdfa/rdfa.github.io>, at commit `b388107da8900b6f2a0c42d95ab468e6cf554a4a`.
`tests-compliance/tests/rdfa11.rs` runs them. They are under the licence in `rdfa11/LICENSE.md`.

The other files are copyright W3C and are not covered by this project's licence. `LICENSE.md` and
`LICENSE-sparql10` are W3C's own notices: the files are available under the
[W3C licences for test suites](https://www.w3.org/Consortium/Legal/2008/04-testsuite-copyright.html).

`COMPLIANCE.md` says which areas are included and why, and how to run the tests. To check the
copy, or to update it to another commit:

```bash
git clone https://github.com/w3c/rdf-tests && git -C rdf-tests checkout <commit>
for area in tests-compliance/w3c/sparql1[012]/*/; do
  diff -r "$area" "rdf-tests/sparql/${area#tests-compliance/w3c/}"
done
```

After an update, change the commit here and in `W3C_REVISION` in
`tests-compliance/src/report.rs`, then refresh the report.
