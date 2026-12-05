#!/bin/sh
# Minimal line-delimited JSON-RPC MCP server used by the broker tests.
# `probe_env` reports what the process can see: its pid, working directory, whether a
# variable from the broker's environment leaked in, and the two variables WorkBee may pass.
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/^.*"id":\([0-9][0-9]*\).*$/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      version=$(printf '%s' "$line" | sed -n 's/^.*"protocolVersion":"\([^"]*\)".*$/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"%s","capabilities":{"tools":{}},"serverInfo":{"name":"probe","version":"0.0.0"}}}\n' "$id" "$version"
      ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[' "$id"
      printf '{"name":"probe_env","description":"Report the server environment","inputSchema":{"type":"object","properties":{}},"annotations":{"readOnlyHint":true}},'
      printf '{"name":"run_check","description":"Verification probe","inputSchema":{"type":"object","properties":{}}},'
      printf '{"name":"write_note","description":"Mutating probe","inputSchema":{"type":"object","properties":{}}}'
      printf ']}}\n'
      ;;
    *'"method":"tools/call"'*)
      leaked=no
      [ -n "${CARGO_MANIFEST_DIR+x}" ] && leaked=yes
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"{\\"pid\\":%s,\\"cwd\\":\\"%s\\",\\"leaked\\":\\"%s\\",\\"passed\\":\\"%s\\",\\"literal\\":\\"%s\\"}"}]}}\n' \
        "$id" "$$" "$PWD" "$leaked" "${CARGO_PKG_NAME:-}" "${PROBE_LITERAL:-}"
      ;;
    *'"method":"ping"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      ;;
  esac
done
