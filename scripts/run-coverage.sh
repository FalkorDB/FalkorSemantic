#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
export CARGO_TARGET_DIR="$PWD/target/coverage"
coverage_env=$(mktemp)
container=''
cleanup() {
    rm -f "$coverage_env"
    if [[ -n $container ]]; then
        if [[ $1 != 0 ]]; then
            docker logs "$container" >&2
        fi
        docker rm --force --volumes "$container" >/dev/null
    fi
}
trap 'cleanup "$?"' EXIT

cargo +nightly llvm-cov show-env --sh > "$coverage_env"
# shellcheck source=/dev/null
source "$coverage_env"
cargo +nightly llvm-cov clean --workspace

cargo +nightly test --locked --workspace \
    --exclude falkorsemantic-module --exclude falkorsemantic-e2e-tests
cargo +nightly build --locked -p falkorsemantic-module
cargo +nightly test --locked -p falkorsemantic-e2e-tests --test e2e --no-run

container=$(docker run --detach --publish 127.0.0.1::6379 \
    --mount "type=bind,src=$CARGO_TARGET_DIR/debug/libfalkorsemantic_module.so,dst=/falkorsemantic.so,readonly" \
    --env LLVM_PROFILE_FILE=/tmp/falkorsemantic.profraw \
    --entrypoint redis-server falkordb/falkordb:6.2.0 \
    --save '' --appendonly no \
    --loadmodule /var/lib/falkordb/bin/falkordb.so --loadmodule /falkorsemantic.so)

for _ in {1..30}; do
    if docker exec "$container" redis-cli PING | grep -qx PONG; then
        break
    fi
    if [[ "$(docker inspect --format '{{.State.Running}}' "$container")" != true ]]; then
        echo '::error::FalkorDB exited before becoming ready.' >&2
        exit 1
    fi
    sleep 1
done
if ! docker exec "$container" redis-cli PING | grep -qx PONG; then
    echo '::error::Timed out waiting for FalkorDB.' >&2
    exit 1
fi
modules=$(docker exec "$container" redis-cli --raw MODULE LIST)
if ! grep -qx graph <<< "$modules" || ! grep -qx falkorsemantic <<< "$modules"; then
    echo '::error::FalkorDB and FalkorSemantic must both be loaded for coverage.' >&2
    exit 1
fi

port=$(docker port "$container" 6379/tcp)
if ! TEST_REDIS_PORT="${port##*:}" \
    cargo +nightly test --locked -p falkorsemantic-e2e-tests --test e2e -- --ignored --test-threads=1; then
    echo '::warning title=End-to-end test failures::See the failed tests above. E2E is advisory while known failures are being fixed.'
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
