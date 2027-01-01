#!/bin/bash
# Import a file and a JSON-LD context with the Valkey package of Ubuntu.
#
# That server has the allocator of a shared library, unlike the one of the Docker image. Memory that
# libc allocates for the module then belongs to another allocator than the `free` of the module.
#
# Needs Docker and network access.
#
# Usage:
#   ./scripts/test-system-server.sh <libfalkorsemantic_module.so>

set -euo pipefail

if [[ $# -ne 1 || ! -f "$1" ]]; then
    echo "Usage: $0 <libfalkorsemantic_module.so>" >&2
    exit 2
fi

module=$(realpath "$1")
# The image that the live suite uses
image=$(sed -n 's/^const FALKORDB_IMAGE: &str = "\(.*\)";$/\1/p' \
    "$(dirname "${BASH_SOURCE[0]}")/../tests-e2e/src/server.rs")

# An argument, because programs in the container would read the rest of a script from stdin.
script=$(cat <<'CONTAINER'
set -euo pipefail
apt=(apt-get -o Acquire::Retries=3 -o APT::Sandbox::User=root -qq)
"${apt[@]}" update
"${apt[@]}" install -y --no-install-recommends libatomic1 libjemalloc2 libsystemd0 >/dev/null
# Only unpack the server, because the setup of its packages needs tools that the image does not have.
work=$(mktemp -d)
cd "$work"
"${apt[@]}" download valkey-server valkey-tools
for package in valkey-*.deb; do dpkg -x "$package" .; done

server=$work/usr/bin/valkey-server
"$server" --version
ldd "$server" | grep libjemalloc || { echo "FAIL: this server has no shared allocator"; exit 1; }

data=$(mktemp -d)
echo '<urn:a> <urn:p> <urn:b> .' > "$data/one.nt"
echo '{"http://example.org/context": "context.jsonld"}' > "$data/index.json"
echo '{"@context": {"name": "urn:name"}}' > "$data/context.jsonld"
export RDF_BULK_INSERT_ALLOWED_DIR=$data RDF_JSONLD_CONTEXT_DIR=$data
"$server" --save "" --loadmodule /var/lib/falkordb/bin/falkordb.so \
    --loadmodule /falkorsemantic.so > "$data/log" 2>&1 &
for _ in $(seq 100); do
    [[ $(redis-cli ping 2>/dev/null) == PONG ]] && break
    sleep 0.1
done

# Run a command and compare one line of the reply.
expect() {
    local line=$1 reply
    shift
    reply=$(timeout 30 redis-cli "$@" 2>&1) || true
    if ! tr -d '\r' <<< "$reply" | grep -qxF "$line"; then
        printf 'FAIL: %s\nexpected the line: %s\nreply: %s\n' "$*" "$line" "$reply"
        head -n 40 "$data/log"
        exit 1
    fi
}

ask() { expect true RDF.QUERY g "ASK { $1 }" FORMAT csv; }

expect 1 RDF.BULK_INSERT g "$data/one.nt"
ask '<urn:a> <urn:p> <urn:b>'
expect 1 RDF.INSERT g '{"@context": "http://example.org/context", "@id": "urn:c", "name": "x"}' FORMAT jsonld
ask '<urn:c> <urn:name> "x"'
# The directory still limits what can be read.
expect 'File unavailable in the configured import directory' RDF.BULK_INSERT g /etc/hostname
echo "The imports work with the Valkey package of Ubuntu"
CONTAINER
)
docker run --rm -v "$module:/falkorsemantic.so:ro" --entrypoint bash "${image:?}" -c "$script"
