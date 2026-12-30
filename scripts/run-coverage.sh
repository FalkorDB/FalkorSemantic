#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
export CARGO_TARGET_DIR="$PWD/target/coverage"
mkdir -p "$PWD/target"
exec 9>"$PWD/target/.coverage.lock"
if ! flock -n 9; then
    echo '::error::Unable to acquire the workspace coverage lock.' >&2
    exit 1
fi

coverage_env=$(mktemp)
fixture_dir=''
container=''
cleanup() {
    local status=$1
    if [[ -n $container ]]; then
        if [[ $status != 0 ]] && ! docker logs "$container" >&2; then
            echo '::warning::Unable to read the coverage container logs.' >&2
        fi
        if ! docker rm --force --volumes "$container" >/dev/null; then
            echo '::error::Unable to remove the coverage container.' >&2
            status=1
        fi
    fi
    if [[ -n $fixture_dir ]]; then
        rm -rf -- "$fixture_dir" || status=1
    fi
    rm -f "$coverage_env" || status=1
    exit "$status"
}
trap 'cleanup "$?"' EXIT

cargo +nightly llvm-cov show-env --sh > "$coverage_env"
# shellcheck source=/dev/null
source "$coverage_env"
cargo +nightly llvm-cov clean --workspace

# CI runs the unit tests of the module elsewhere. Here, only the live suite may execute the command
# handlers, because the last check uses their lines to find out if its profile is in the report.
cargo +nightly test --locked --workspace \
    --exclude falkorsemantic-module --exclude falkorsemantic-e2e-tests
cargo +nightly build --locked -p falkorsemantic-module
module="$CARGO_TARGET_DIR/debug/libfalkorsemantic_module.so"
test -s "$module"

# Tests write RDF files and JSON-LD contexts here for the server to read.
fixture_dir=$(mktemp -d "$CARGO_TARGET_DIR/e2e-fixtures.XXXXXXXX")
fixture_dir=$(cd "$fixture_dir" && pwd -P)

# The suite answers here for the endpoints of `SERVICE`.
service_host=$(docker network inspect bridge --format '{{(index .IPAM.Config 0).Gateway}}')
service_port=$(python3 -c 'import socket, sys
with socket.create_server((sys.argv[1], 0)) as server: print(server.getsockname()[1])' "$service_host")
service_proxy="$service_host:$service_port"
iris_of() {
    sed -n "/^pub const $1/,/;\$/p" tests-e2e/src/endpoints.rs |
        grep -oE 'https?://[a-z0-9./]+' | tr '\n' ' '
}
service_endpoints=$(iris_of ALLOWED)
remote_documents=$(iris_of DOCUMENTS)

container=$(docker run --detach --publish 127.0.0.1::6379 \
    --label "com.falkordb.falkorsemantic.coverage-worktree=$PWD" \
    --mount "type=bind,src=$module,dst=/falkorsemantic.so,readonly" \
    --mount "type=bind,src=$fixture_dir,dst=$fixture_dir,readonly" \
    --env "RDF_BULK_INSERT_ALLOWED_DIR=$fixture_dir" \
    --env "RDF_JSONLD_CONTEXT_DIR=$fixture_dir" \
    --env "RDF_SERVICE_ENDPOINTS=$service_endpoints" \
    --env "RDF_REMOTE_DOCUMENTS=$remote_documents" \
    --env "HTTP_PROXY=http://$service_proxy" \
    --env "HTTPS_PROXY=http://$service_proxy" \
    --env LLVM_PROFILE_FILE=/tmp/falkorsemantic.profraw \
    --entrypoint redis-server falkordb/falkordb:6.4.1 \
    --protected-mode no --save '' --appendonly no \
    --loadmodule /var/lib/falkordb/bin/falkordb.so --loadmodule /falkorsemantic.so)

# Each probe is bounded so a server that accepts connections but never replies
# still reaches the retry limit and cleanup.
for _ in {1..30}; do
    if timeout 10 docker exec "$container" redis-cli PING | grep -qx PONG; then
        break
    fi
    if [[ "$(docker inspect --format '{{.State.Running}}' "$container")" != true ]]; then
        echo '::error::FalkorDB exited before becoming ready.' >&2
        exit 1
    fi
    sleep 1
done
if ! timeout 10 docker exec "$container" redis-cli PING | grep -qx PONG; then
    echo '::error::Timed out waiting for FalkorDB.' >&2
    exit 1
fi
if ! modules=$(timeout 10 docker exec "$container" redis-cli --raw MODULE LIST); then
    echo '::error::Unable to list FalkorDB modules within 10 seconds.' >&2
    exit 1
fi
if ! grep -qx graph <<< "$modules" || ! grep -qx falkorsemantic <<< "$modules"; then
    echo '::error::FalkorDB and FalkorSemantic must both be loaded for coverage.' >&2
    exit 1
fi

port=$(docker port "$container" 6379/tcp)
if [[ ! $port =~ ^127\.0\.0\.1:([0-9]+)$ ]]; then
    echo '::error::Expected a loopback port for the coverage container.' >&2
    exit 1
fi
TEST_REDIS_FIXTURES="$fixture_dir" TEST_REDIS_PORT="${BASH_REMATCH[1]}" TEST_REDIS_EXTERNAL_ONLY=1 \
    TEST_SERVICE_PROXY="$service_proxy" TEST_REDIS_MODULE="$module" \
    cargo +nightly test --locked -p falkorsemantic-e2e-tests --test e2e -- --ignored
if ! timeout 10 docker exec "$container" redis-cli PING | grep -qx PONG; then
    echo '::error::FalkorDB stopped responding during the end-to-end suite.' >&2
    exit 1
fi

# LLVM flushes the module's counters when Valkey exits cleanly.
docker stop --time 30 "$container" >/dev/null
test "$(docker inspect --format '{{.State.ExitCode}}' "$container")" = 0
docker cp "$container:/tmp/falkorsemantic.profraw" "$CARGO_TARGET_DIR/server.profraw"
test -s "$CARGO_TARGET_DIR/server.profraw"

report="$CARGO_TARGET_DIR/lcov.info"
cargo +nightly llvm-cov report --workspace --lcov --output-path "$report" \
    --ignore-filename-regex '(^|/)(tests-e2e|tests-compliance)/'
if ! awk -F, '
    /^SF:/ { command_source = $0 ~ /^SF:(.*\/)?module\/src\/commands\// }
    command_source && /^DA:/ && $2 > 0 { executed = 1 }
    END { exit !executed }
' "$report"; then
    echo '::error::Coverage report contains no executed Redis command handler lines.' >&2
    exit 1
fi
