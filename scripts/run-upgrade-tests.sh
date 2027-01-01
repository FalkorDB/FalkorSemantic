#!/bin/bash
# Upgrade test: write data with a released version, and open it with a new image.
# Needs Docker. It downloads the released image from Docker Hub.
#
# Usage:
#   ./scripts/run-upgrade-tests.sh <released version> <new image> [<name>]
#   docker pull falkordb/falkorsemantic:edge  # The test does not update an image that is there
#   ./scripts/run-upgrade-tests.sh 0.2.1 falkordb/falkorsemantic:edge
#   ./scripts/run-upgrade-tests.sh 0.2.1 my-image prefixes  # Only cases with this in the name

set -euo pipefail

if [[ $# -lt 2 ]]; then
    echo "Usage: $0 <released version> <new image> [<name>]" >&2
    exit 2
fi

cd "$(dirname "${BASH_SOURCE[0]}")/.."

export TEST_UPGRADE_FROM="$1" TEST_UPGRADE_TO="$2"
shift 2
exec cargo test --locked -p falkorsemantic-e2e-tests --test upgrade -- --ignored "$@"
