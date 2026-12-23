#!/bin/bash
# Live behaviour gate: build the module and run every live case against it in
# its own FalkorDB container. CI runs exactly this. Requires Docker.
#
# Usage:
#   ./scripts/run-e2e-tests.sh                 # Run all cases
#   ./scripts/run-e2e-tests.sh <name>          # Run the cases whose name contains <name>
#   ./scripts/run-e2e-tests.sh --exact <name>  # Run one case

set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

# Cargo resolves a relative target directory against the current directory.
CARGO_TARGET_DIR="$(realpath -m "${CARGO_TARGET_DIR:-target}")"
export CARGO_TARGET_DIR
export TEST_REDIS_MODULE="$CARGO_TARGET_DIR/debug/libfalkorsemantic_module.so"

# Remove the old module first, so that a stale one can never be tested.
rm -f "$TEST_REDIS_MODULE"
cargo build --locked -p falkorsemantic-module

# The gate always starts its own server.
unset TEST_REDIS_PORT
exec cargo test --locked -p falkorsemantic-e2e-tests --test e2e -- --ignored "$@"
