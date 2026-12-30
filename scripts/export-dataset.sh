#!/usr/bin/env bash
# Export a dataset (the default graph and all named graphs of a key) as N-Quads.
#
# Usage:
#   ./scripts/export-dataset.sh <graph key> <file> [redis-cli options, such as -h <host> -p <port>]
#
# <file> only exists after a complete export. Until then, the statements are in a directory
# next to it, <file>.part and random characters, which is removed if the export fails.
#
# To export the state of one moment while other clients write, copy the key first:
#   redis-cli GRAPH.COPY mykg mykg:export
#   ./scripts/export-dataset.sh mykg:export mykg.nq
#   redis-cli GRAPH.DELETE mykg:export

set -euo pipefail

if [ $# -lt 2 ]; then
    echo "Usage: $0 <graph key> <file> [redis-cli options]" >&2
    exit 2
fi
key=$1
file=$2
shift 2

if [ -e "$file" ]; then
    echo "$file exists already" >&2
    exit 1
fi

# Only this user can change what is in this directory, so nobody can put a link in place of the file.
dir=$(mktemp -d "$file.part.XXXXXX")
trap 'rm -rf -- "$dir"' EXIT
part=$dir/export.nq
exec 3>"$part"

cursor=0
while true; do
    # The first line is the cursor of the next page. -e makes an error reply a failure.
    page=$(redis-cli "$@" -e --raw RDF.EXPORT "$key" CURSOR "$cursor" COUNT "${COUNT:-1000}")
    cursor=${page%%$'\n'*}
    if ! [[ $cursor =~ ^[0-9]+(:-?[0-9]+)?$ ]]; then
        echo "Unexpected reply: ${page:0:200}" >&2
        exit 1
    fi
    if [[ $page == *$'\n'* ]]; then
        printf '%s\n' "${page#*$'\n'}" >&3
    fi
    if [ "$cursor" = 0 ]; then
        break
    fi
done
exec 3>&-
# This does not replace a file that another program has created meanwhile.
mv -n -- "$part" "$file"
# If the target has become a directory, the file is now in there.
if [ -e "$part" ] || [ ! -f "$file" ]; then
    echo "$file exists already" >&2
    exit 1
fi
echo "Exported $(wc -l <"$file") statements to $file"
