#!/usr/bin/env bash
set -euo pipefail

# The module needs the Redis allocator; the live test binary uses a custom harness.
if [[ ${1-} == test ]]; then
    shift
    set -- test --exclude falkorsemantic-module --exclude falkorsemantic-e2e-tests "$@"
fi
exec cargo "$@"
