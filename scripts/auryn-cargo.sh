#!/usr/bin/env bash
set -euo pipefail

# The live test binary uses a custom harness.
if [[ ${1-} == test ]]; then
    shift
    set -- test --exclude falkorsemantic-e2e-tests "$@"
fi
exec cargo "$@"
