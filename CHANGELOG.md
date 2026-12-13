# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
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

### Deprecated
- N/A

### Removed
- N/A

### Fixed
- N/A

### Security
- Added security audit in CI pipeline
- Implemented SECURITY.md with vulnerability reporting process

## [0.1.0] - TBD

### Added
- Initial release
- Basic Redis module structure
- Semantic parsing foundation
- Graph mapping foundation

[Unreleased]: https://github.com/FalkorDB/FalkorSemantic/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/FalkorDB/FalkorSemantic/releases/tag/v0.1.0
