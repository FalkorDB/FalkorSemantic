# W3C tests

The directories `sparql10` and `sparql11` are unmodified copies from
<https://github.com/w3c/rdf-tests>, directory `sparql`, at commit
`d50a26826f57e04c356d5c30f47fc03125d2a370`. Do not edit them.

The directories in `rdf11` have the test files of the directories in `rdf/rdf11` at the same commit,
with a `LICENSE` where W3C has one. `tests-compliance/tests/rdf11.rs` runs them.

The directory `json-ld11` has the unmodified files that the `toRdf` tests of
<https://github.com/w3c/json-ld-api>, directory `tests`, use, at commit
`fd4f7eb41f679fb73a54923143c473c3a1d06093`. `tests-compliance/tests/jsonld11.rs` runs them. They are
under the licence in `json-ld11/LICENSE.md`.

The other files are copyright W3C and are not covered by this project's licence. `LICENSE.md` and
`LICENSE-sparql10` are W3C's own notices: the files are available under the
[W3C licences for test suites](https://www.w3.org/Consortium/Legal/2008/04-testsuite-copyright.html).

`COMPLIANCE.md` says which areas are included and why, and how to run the tests. To check the
copy, or to update it to another commit:

```bash
git clone https://github.com/w3c/rdf-tests && git -C rdf-tests checkout <commit>
for area in tests-compliance/w3c/sparql1[01]/*/; do
  diff -r "$area" "rdf-tests/sparql/${area#tests-compliance/w3c/}"
done
```

After an update, change the commit here and in `W3C_REVISION` in
`tests-compliance/src/report.rs`, then refresh the report.
