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
    rm -f "$coverage_env" || status=1
    exit "$status"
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

# Bulk-insert tests write RDF files here for the server to read.
fixture_dir="$CARGO_TARGET_DIR/e2e-fixtures"
rm -rf "$fixture_dir"
mkdir -p "$fixture_dir"
export TEST_REDIS_FIXTURE_DIR="$fixture_dir"

container=$(docker run --detach --publish 127.0.0.1::6379 \
    --label "com.falkordb.falkorsemantic.coverage-worktree=$PWD" \
    --mount "type=bind,src=$CARGO_TARGET_DIR/debug/libfalkorsemantic_module.so,dst=/falkorsemantic.so,readonly" \
    --mount "type=bind,src=$fixture_dir,dst=/rdf-fixtures,readonly" \
    --env RDF_BULK_INSERT_ALLOWED_DIR=/rdf-fixtures \
    --env LLVM_PROFILE_FILE=/tmp/falkorsemantic.profraw \
    --entrypoint redis-server falkordb/falkordb:6.2.0 \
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
export TEST_REDIS_PORT="${BASH_REMATCH[1]}"
export TEST_REDIS_EXTERNAL_ONLY=1
# Each test fixture records here when its own Redis connection stops answering.
export TEST_REDIS_TRANSPORT_FAILURE_LOG="$CARGO_TARGET_DIR/e2e-transport-failures.log"
rm -f "$TEST_REDIS_TRANSPORT_FAILURE_LOG"

# Keep every end-to-end filter that main's coverage job requires as a hard gate.
# Entries ending in :: or _ select every test with that module path or name
# prefix, matching cargo's substring filter.
required_tests=(
    test_module_binary_exists_for_coverage
    test_query_inserted_literals_and_variable_predicates
    test_query_result_decoding_preserves_rdf_types
    test_insert_preserves_rdf_literal_and_predicate_identity
    test_delete_orphans_only_removes_safe_affected_endpoints
    test_delete_updates_literal_properties_and_type_labels
    rdf_insert::test_insert_registers_graph_for_lifecycle_commands
    rdf_insert::test_insert_does_not_register_empty_or_failed_writes
    rdf_insert::test_insert_rejects_registry_conflicts_before_writing
    test_multi_subject_
    named_graph_import::
    rdf_command_metadata_and_acl::
)
e2e=(cargo +nightly test --locked -p falkorsemantic-e2e-tests --test e2e -- --ignored --test-threads=1)
for name in "${required_tests[@]}"; do
    if [[ $name == *:: || $name == *_ ]]; then
        pattern="(^|::)${name}[A-Za-z0-9_]+: test$"
    else
        pattern="(^|::)${name}: test$"
    fi
    listed_tests=$("${e2e[@]}" --list "$name")
    if ! grep -Eq "$pattern" <<< "$listed_tests"; then
        echo "::error::Missing required end-to-end test $name." >&2
        exit 1
    fi
done
"${e2e[@]}" "${required_tests[@]}"
skip_required=()
for name in "${required_tests[@]}"; do
    skip_required+=(--skip "$name")
done
advisory_log="$CARGO_TARGET_DIR/e2e-advisory.log"
if "${e2e[@]}" --color never "${skip_required[@]}" > "$advisory_log" 2>&1; then
    cat "$advisory_log"
else
    status=$?
    cat "$advisory_log"
    if grep -Fq 'External E2E fixture unavailable:' "$advisory_log"; then
        echo '::error::The advisory end-to-end suite lost its coverage server.' >&2
        exit "$status"
    fi
    # Losing the Redis connection mid-test would drop advisory command coverage.
    if grep -Eiq '(os error [0-9]+|broken pipe|connection (refused|reset|aborted|closed)|timed out|unexpected end of file| - Io\b)' "$advisory_log"; then
        echo '::error::The advisory end-to-end suite hit a Redis transport error.' >&2
        exit "$status"
    fi
    # Cargo can return 101 for both test failures and an aborted test process.
    if [[ $status != 101 ]] || ! grep -Eq '^test result: FAILED\. [0-9]+ passed; [1-9][0-9]* failed;' "$advisory_log"; then
        echo '::error::The advisory end-to-end suite did not complete.' >&2
        exit "$status"
    fi
    echo '::warning title=End-to-end test failures::See the failed tests above. E2E is advisory while known failures are being fixed.'
fi

if [[ -e $TEST_REDIS_TRANSPORT_FAILURE_LOG ]]; then
    cat "$TEST_REDIS_TRANSPORT_FAILURE_LOG" >&2
    echo '::error::End-to-end test fixtures lost their Redis connection.' >&2
    exit 1
fi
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
