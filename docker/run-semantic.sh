#!/bin/sh
# FalkorSemantic entrypoint for FalkorDB 6.x images.
#
# Delegates to the upstream FalkorDB run.sh so we inherit its server selection
# (Redis/Valkey), privilege drop, TLS and Valkey data preflight handling.
# run.sh appends FALKORDB_ARGS right after `--loadmodule falkordb.so`, so adding
# our --loadmodule there loads FalkorSemantic AFTER FalkorDB (load order
# matters: FalkorSemantic's init checks that FalkorDB is loaded via MODULE LIST).

SEMANTIC_MODULE="${FALKORDB_BIN_PATH}/falkorsemantic.so"

export FALKORDB_ARGS="${FALKORDB_ARGS} --loadmodule ${SEMANTIC_MODULE}"

exec "${FALKORDB_BIN_PATH}/run.sh" "$@"
