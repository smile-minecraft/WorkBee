#!/bin/sh
# Thin wrapper: forward all arguments to the Python implementation.
set -eu
SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
exec python3 "$SCRIPT_DIR/sync_acp_registry.py" "$@"
