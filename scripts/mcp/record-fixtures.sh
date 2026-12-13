#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

if [[ ! -d "$SCRIPT_DIR/node_modules/@modelcontextprotocol/server" ]]; then
  npm ci --prefix "$SCRIPT_DIR"
fi

exec node "$SCRIPT_DIR/record.mjs"
