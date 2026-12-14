#!/usr/bin/env bash
set -euo pipefail

# Opt-in local smoke for the pinned CLI against a running thegn Moli CDP server.
# This test never downloads Chrome or starts a browser of its own.
AGENT_BROWSER_BIN="${AGENT_BROWSER_BIN:-$HOME/.thegn/tools/agent-browser/bin/agent-browser}"
if [[ -z "${THEGN_BROWSER_CDP:-}" ]]; then
  echo "Set THEGN_BROWSER_CDP to a running Moli CDP endpoint." >&2
  exit 2
fi
if [[ ! -x "$AGENT_BROWSER_BIN" ]]; then
  echo "Set AGENT_BROWSER_BIN to the pinned agent-browser v0.45.0 binary." >&2
  exit 2
fi
"$AGENT_BROWSER_BIN" --version | grep -F '0.45.0' >/dev/null || {
  echo "The smoke fixture requires agent-browser v0.45.0." >&2
  exit 2
}

tmp="$(mktemp -d)"
server_pid=""
cleanup() {
  if [[ -n "$server_pid" ]]; then
    kill "$server_pid" 2>/dev/null || true
    wait "$server_pid" 2>/dev/null || true
  fi
  rm -rf "$tmp"
}
trap cleanup EXIT

SERVER_PORT_FILE="$tmp/port" python3 -c '
from http.server import BaseHTTPRequestHandler, HTTPServer
import os

class Page(BaseHTTPRequestHandler):
    def do_GET(self):
        body = b"<!doctype html><title>thegn browser smoke</title><main>THEGN_AGENT_BROWSER_SMOKE</main>"
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, _format, *_args):
        pass

server = HTTPServer(("127.0.0.1", 0), Page)
with open(os.environ["SERVER_PORT_FILE"], "w", encoding="ascii") as port_file:
    port_file.write(str(server.server_address[1]))
server.serve_forever()
' >"$tmp/server.log" 2>&1 &
server_pid=$!
for _ in {1..50}; do
  [[ -s "$tmp/port" ]] && break
  sleep 0.1
done
if [[ ! -s "$tmp/port" ]]; then
  echo "Loopback fixture server did not start." >&2
  exit 1
fi
url="http://127.0.0.1:$(<"$tmp/port")/"

"$AGENT_BROWSER_BIN" --cdp "$THEGN_BROWSER_CDP" --session thegn-smoke-positive \
  --allowed-domains 127.0.0.1 open "$url"
snapshot="$("$AGENT_BROWSER_BIN" --cdp "$THEGN_BROWSER_CDP" --session thegn-smoke-positive snapshot)"
if [[ "$snapshot" != *THEGN_AGENT_BROWSER_SMOKE* ]]; then
  echo "Attached browser snapshot did not include the loopback fixture marker." >&2
  exit 1
fi

if "$AGENT_BROWSER_BIN" --cdp "$THEGN_BROWSER_CDP" --session thegn-smoke-negative \
  --allowed-domains localhost open "$url" >"$tmp/negative.out" 2>&1; then
  echo "The CDP domain policy unexpectedly allowed 127.0.0.1 when only localhost was allowed." >&2
  exit 1
fi
echo "agent-browser v0.45.0 CDP snapshot and loopback domain-policy checks passed"
