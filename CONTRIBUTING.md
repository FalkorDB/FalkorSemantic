# Contributing to FalkorSemantic

Thank you for your interest in contributing to FalkorSemantic! This document provides guidelines and instructions for contributing to the project.

## Table of Contents

- [Code of Conduct](#code-of-conduct)
- [Getting Started](#getting-started)
- [Development Setup](#development-setup)
- [Coding Standards](#coding-standards)
- [Testing](#testing)
- [Pull Request Process](#pull-request-process)
- [Project Structure](#project-structure)

## Code of Conduct

This project adheres to a code of conduct. By participating, you are expected to uphold this code. Please be respectful and constructive in all interactions.

## Getting Started

1. Fork the repository
2. Clone your fork: `git clone https://github.com/YOUR_USERNAME/FalkorSemantic.git`
3. Add upstream remote: `git remote add upstream https://github.com/FalkorDB/FalkorSemantic.git`
4. Create a new branch: `git checkout -b feature/your-feature-name`

## Development Setup

### Prerequisites

- Rust 1.96 or later
- Docker
- Redis CLI tools (for testing)

### Quick Start

1. **Install Rust:**
   ```bash
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
   ```

2. **Clone the repository:**
   ```bash
   git clone https://github.com/FalkorDB/FalkorSemantic.git
   cd FalkorSemantic
   ```

3. **Build the project:**
   ```bash
   cargo build
   ```

4. **Run tests:**
   ```bash
   cargo test --workspace
   ```

5. **Run the live tests** (requires Docker; builds the module and starts a server of its own):
   ```bash
   make test-integration
   ```

## Coding Standards

### Rust Style Guide

This project follows the official Rust style guide with some project-specific conventions.

#### Code Formatting

- Use `rustfmt` to format your code before committing:
  ```bash
  cargo fmt --all
  ```

- Configuration is in `rustfmt.toml`:
  - Max line width: 100 characters
  - Use spaces, not tabs
  - Follow Rust 2021 edition conventions

#### Linting

- Run `clippy` to catch common mistakes:
  ```bash
  cargo clippy --workspace -- -D warnings
  ```

- Fix all clippy warnings before submitting a PR
- Configuration is in `clippy.toml`

#### Naming Conventions

- **Crates:** Use kebab-case (e.g., `falkorsemantic-parser`)
- **Modules:** Use snake_case (e.g., `semantic_parser`)
- **Types:** Use PascalCase (e.g., `Parser`, `MapperError`)
- **Functions/Variables:** Use snake_case (e.g., `parse_input`, `error_message`)
- **Constants:** Use SCREAMING_SNAKE_CASE (e.g., `MAX_BUFFER_SIZE`)

#### Documentation

- All public items must have documentation comments (`///`)
- Module-level documentation should explain the purpose and usage
- Include examples in documentation where helpful:
  ```rust
  /// Parse semantic data from a string.
  ///
  /// # Examples
  ///
  /// ```
  /// use falkorsemantic_parser::Parser;
  ///
  /// let parser = Parser::new();
  /// parser.parse("input data")?;
  /// ```
  pub fn parse(&self, input: &str) -> Result<()> {
      // implementation
  }
  ```

#### Error Handling

- Use `thiserror` for defining error types
- Use `Result<T>` type aliases for cleaner signatures
- Provide meaningful error messages
- Example:
  ```rust
  use thiserror::Error;

  #[derive(Debug, Error)]
  pub enum ParserError {
      #[error("Parse error: {0}")]
      ParseError(String),
      #[error("Invalid input: {0}")]
      InvalidInput(String),
  }

  pub type Result<T> = std::result::Result<T, ParserError>;
  ```

#### Logging

- Use the `log` crate for logging
- Log levels:
  - `error!`: Errors that prevent normal operation
  - `warn!`: Potential issues that don't prevent operation
  - `info!`: Important operational information
  - `debug!`: Detailed debugging information
  - `trace!`: Very detailed tracing information

### Project Structure

```
FalkorSemantic/
├── parser/              # Semantic data parsing
│   ├── src/
│   │   └── lib.rs
│   └── Cargo.toml
├── mapper/              # Data to graph structure mapping
│   ├── src/
│   │   └── lib.rs
│   └── Cargo.toml
├── module/              # Redis module integration
│   ├── src/
│   │   └── lib.rs
│   └── Cargo.toml
├── tests-e2e/           # Live behaviour gate and benchmarks
├── .github/
│   └── workflows/       # CI/CD pipelines
├── Cargo.toml          # Workspace configuration
└── README.md
```

#### Crate Responsibilities

- **parser**: Handles parsing of semantic data formats
- **mapper**: Transforms parsed data into graph structures
- **module**: Redis module implementation that integrates parser and mapper

## Testing

### Unit Tests

- Write unit tests in the same file as the code being tested
- Use the `#[cfg(test)]` module convention
- Test both success and failure cases
- Run with: `cargo test`

On pushes to the default branch, the stable CI job records per-test coverage with
[Auryn Test Impact](https://github.com/FalkorDB/auryn-test-impact). Once a coverage graph is
available, stable CI on pull requests to that branch runs the affected Cargo tests and all
doctests. The `falkorsemantic-e2e-tests` crate is not filtered because it contains a custom
test harness. Stable CI runs the full suite if Auryn cannot provide a usable selection.
Beta, nightly, and the Live RDF Behaviour and Codecov checks are unchanged.

### Live behaviour gate

The `Live RDF Behaviour` check runs on every PR. On Linux with Docker, run the suite with:

```bash
./scripts/run-e2e-tests.sh                 # All cases
./scripts/run-e2e-tests.sh delete          # Cases whose name contains "delete"
./scripts/run-e2e-tests.sh --exact <case>  # One case
```

The script builds the module, starts a FalkorDB container of its own with that module, and runs
the cases in `tests-e2e/src/`. It never uses a server that is already running. A mismatch prints
the expected and the actual result, and the last line counts what ran:

```text
Live behaviour: 119 ran, 103 passed, 16 known failures, 0 failed, 0 not run (smoke checks: 17)
```

When running the gate concurrently in one checkout, use a distinct `CARGO_TARGET_DIR` per run
so the module builds do not replace each other's test artifact.

The run fails if a case fails, if the server does not start with both modules, or if no
behavioural case ran.

CI runs this same suite once per PR. On `main` and `develop` targets it runs against an
instrumented module via `bash scripts/run-coverage.sh`, combining the server profile with
workspace unit-test coverage. The required cases in `tests-e2e/src/required_cases.rs` must
remain registered and cannot be waived. Every test connection is checked, including ACL
connections and teardown, so lost connections cannot be accepted as known failures.

**Add a case.** Write a function in `e2e.rs` or `round_trip.rs` and add its name to the list at
the top of that file. Command metadata and ACL cases are registered in `acl.rs`; the insert,
named-graph import and result decoding regressions are registered in `import_regressions.rs`. SPARQL
HTTP endpoint cases are registered in `http.rs`. If a command writes something new, add it to
`change_with_all_commands` in `persistence.rs`, which checks that it survives a restart and reaches
a replica.
Each RDF case has its own graph, so it cannot see another case's data. Prepare
data with `create` and `load`, then check one behaviour with `expect` (`expect_ordered` when the
query has an `ORDER BY`), `expect_statements` or `check_eq`. Write expected results from the RDF
and SPARQL specifications, not from what the module returns.

**Compare with Oxigraph.** The cases in `tests-e2e/src/differential.rs` have no expected result.
They load the same TriG data into FalkorSemantic and into the query evaluator of
[Oxigraph](https://github.com/oxigraph/oxigraph), an independent SPARQL engine, run the same
query text on both and compare. To add a query, add it to the list of the case for its area, or
write a new case that calls `compare` with its data and queries, and add its name to `CASES`.

- A failure prints the data, the query, Oxigraph's result as "expected" and FalkorSemantic's as
  "actual". First find out which one is right: Oxigraph is a reference, not the definition of
  correct.
- If FalkorSemantic is wrong, fix it, or move the query to a case of its own and list that as a
  known failure with the issue that owns it. A known failure excuses its whole case, so never add
  another query to one.
- If both are allowed, or Oxigraph is wrong, leave the query out and add the reason to the list
  at the top of the file.
- The order of rows counts only if the outermost query has an `ORDER BY`; one in a subquery does
  not count. An error from Oxigraph always fails the run.

**W3C evaluation tests.** The cases named `w3c/...` are official W3C tests, read from the unmodified
files in `tests-compliance/w3c`. Run them with `./scripts/run-e2e-tests.sh w3c/`.

- A test that does not pass is listed in `tests-e2e/src/w3c_expectations.rs`: under `failing` if it
  gives a wrong answer, and under `unsupported` only if the query is rejected because the
  documentation says that the feature is not implemented. An unsupported query that is answered
  fails the run.
- Remove the entry in the same change that makes the test pass.
- `COMPLIANCE.md` is generated from these results, and the run fails if it is out of date. Refresh it
  with `UPDATE_COMPLIANCE=1 ./scripts/run-e2e-tests.sh w3c/`. Do not edit it.

**Known failures.** A case that gives a wrong answer today is listed in
`tests-e2e/src/known_failures.rs` with the issues that own the defect and the reason. Leave
`issues` empty if there is no issue yet.

- To add one, write the case with the correct expected result and add an entry with its name.
- When a fix makes a listed case pass, the run fails until you remove the entry. Do that in the
  same PR as the fix.
- An entry only excuses a wrong answer. A crash, a timeout, a lost connection or a failed setup
  always fails the run, and a smoke check cannot be listed.

**Debug against your own server.** Set `TEST_REDIS_PORT` and run the suite without the script. It
then starts no server, except for the cases in `persistence.rs`, which need Docker and the path of the
module in `TEST_REDIS_MODULE`. It leaves its graphs behind for you to inspect. For the bulk insert cases,
and the JSON-LD case, set `TEST_REDIS_FIXTURES` to an absolute directory that the server can read
at the same path, and launch the server with `RDF_BULK_INSERT_ALLOWED_DIR` and
`RDF_JSONLD_CONTEXT_DIR` set to it. For the `SERVICE`, `LOAD` and JSON-LD context cases, set `TEST_SERVICE_PROXY` to a free
address and port of your machine that the server can reach, and launch the server with
`HTTP_PROXY` and `HTTPS_PROXY` set to `http://` and this address, and `RDF_SERVICE_ENDPOINTS` and
`RDF_REMOTE_DOCUMENTS` set to the values of `ALLOWED` and `DOCUMENTS` in `tests-e2e/src/endpoints.rs`:

```bash
TEST_REDIS_FIXTURES=/absolute/fixtures TEST_REDIS_PORT=6399 \
  cargo test -p falkorsemantic-e2e-tests --test e2e -- --ignored
```

If that server is in Docker, mount the directory read-only at that same path in the container
(`--mount type=bind,source=/absolute/fixtures,target=/absolute/fixtures,readonly`). To verify the mount and
import restriction before running the full suite, use:

```bash
TEST_REDIS_FIXTURES=/absolute/fixtures TEST_REDIS_PORT=6399 cargo test \
  -p falkorsemantic-e2e-tests --test e2e -- --ignored --exact bulk_ntriples_batch_1_keeps_subjects_apart
```

### Upgrade test

The Docker workflow opens the data of released versions with the new image before it publishes that
image. A failure stops the release. Run it with Docker for one released version and any new image:

```bash
docker build -t falkorsemantic:new .
./scripts/run-upgrade-tests.sh 0.2.1 falkorsemantic:new
```

The released version writes the graphs of `graphs()` in `tests-e2e/src/upgrade.rs`. The new image
starts once with only the RDB file and once with only the append-only file. The cases compare the
statements, the prefixes, the list of graphs and the use of indexes with what is correct, not with
the answers of the old version. They run after the upgrade (`Upgraded`), and again after a first
write to each graph and a restart (`Written`).

**Expected differences.** A difference that the upgrade notes describe has an entry in
`EXPECTED_DIFFERENCES` in `upgrade.rs`, with the released version, the files, the stages, the case, and
the reason with its place in the notes. As with known failures, an entry excuses only a wrong answer
of its whole case, and the run fails when the difference no longer occurs. Give a new difference a
graph of its own, so that the entry excuses nothing else, and check in the case `old_data` what this
graph must still have. Entries of a version that is not tested are ignored.

**After a release,** put its version in place of the previous one in `UPGRADE_FROM` in
`.github/workflows/docker.yml`. Keep `0.1.0` as long as upgrades from it are supported.

### Test Coverage

- Aim for high test coverage, especially for critical paths
- Use `cargo tarpaulin` for coverage reports (optional)

## Pull Request Process

1. **Update your fork:**
   ```bash
   git fetch upstream
   git rebase upstream/main
   ```

2. **Make your changes:**
   - Follow the coding standards
   - Add tests for new functionality
   - Update documentation as needed

3. **Verify your changes:**
   ```bash
   cargo fmt --all --check
   cargo clippy --workspace -- -D warnings
   cargo test --workspace
   ./scripts/run-e2e-tests.sh
   cargo build --release
   ```

4. **Commit your changes:**
   - Use clear, descriptive commit messages
   - Follow conventional commits format:
     - `feat:` New feature
     - `fix:` Bug fix
     - `docs:` Documentation changes
     - `test:` Test changes
     - `refactor:` Code refactoring
     - `chore:` Build/tooling changes

5. **Push and create a PR:**
   ```bash
   git push origin feature/your-feature-name
   ```
   - Open a pull request on GitHub
   - Fill out the PR template
   - Link any related issues

6. **Review process:**
   - Address review comments
   - Keep the PR up to date with main branch
   - CI must pass before merging

## Questions or Issues?

- Open an issue on GitHub for bugs or feature requests
- Start a discussion for questions or ideas
- Check existing issues before creating new ones

## License

By contributing to FalkorSemantic, you agree that your contributions will be licensed under the MIT License.
