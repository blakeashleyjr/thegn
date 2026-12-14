#!/usr/bin/env bash
set -euo pipefail

# Opt-in local smoke for the pinned CLI against a running thegn Moli CDP server.
# This test never downloads Chrome or starts a browser of its own.
AGENT_BROWSER_BIN="${AGENT_BROWSER_BIN:-${THEGN_DIR:-$HOME/.thegn}/tools/agent-browser/bin/agent-browser}"
if [[ -z "${THEGN_BROWSER_CDP:-}" ]]; then
  echo "Set THEGN_BROWSER_CDP to a running Moli CDP endpoint." >&2
  exit 2
fi
if [[ ! -x "$AGENT_BROWSER_BIN" ]]; then
  echo "Set AGENT_BROWSER_BIN to the pinned agent-browser v0.45.0 binary." >&2
  exit 2
fi
[[ "$("$AGENT_BROWSER_BIN" --version)" == "agent-browser 0.45.0" ]] || {
  echo "The smoke fixture requires agent-browser v0.45.0." >&2
  exit 2
}

tmp="$(mktemp -d)"
server_pid=""
run_id="$(basename "$tmp" | tr -cd '[:alnum:]')"
positive_session="thegn-pos-$run_id"
negative_session="thegn-neg-$run_id"
positive_started=0
negative_started=0
agent_browser() {
  local session="$1"
  shift
  local state_root="$tmp/$session"
  mkdir -p "$state_root"
  XDG_CONFIG_HOME="$state_root/config" \
    AGENT_BROWSER_SOCKET_DIR="$state_root/sockets" \
    AGENT_BROWSER_NO_VERSION_CHECK=1 \
    "$AGENT_BROWSER_BIN" --cdp "$THEGN_BROWSER_CDP" --session "$session" "$@"
}
cleanup() {
  if [[ "$negative_started" == 1 ]]; then
    agent_browser "$negative_session" close >/dev/null 2>&1 || true
  fi
  if [[ "$positive_started" == 1 ]]; then
    agent_browser "$positive_session" close >/dev/null 2>&1 || true
  fi
  if [[ -n "$server_pid" ]]; then
    kill "$server_pid" 2>/dev/null || true
    wait "$server_pid" 2>/dev/null || true
  fi
  rm -rf "$tmp"
}
trap cleanup EXIT

SERVER_PORT_FILE="$tmp/port" REQUEST_LOG="$tmp/requests" python3 -c '
from http.server import BaseHTTPRequestHandler, HTTPServer
import os

class Page(BaseHTTPRequestHandler):
    def do_GET(self):
        with open(os.environ["REQUEST_LOG"], "a", encoding="ascii") as request_log:
            request_log.write(self.path + "\n")
        marker = self.path.rsplit("/", 1)[-1]
        body = ("<!doctype html><title>thegn browser smoke</title><main>" + marker + "</main>").encode("ascii")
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
positive_marker="THEGN_AGENT_BROWSER_POSITIVE_$run_id"
negative_marker="THEGN_AGENT_BROWSER_NEGATIVE_$run_id"

positive_started=1
agent_browser "$positive_session" open "${url}${positive_marker}"
snapshot="$(agent_browser "$positive_session" snapshot)"
if [[ "$snapshot" != *"$positive_marker"* ]]; then
  echo "Attached browser snapshot did not include the loopback fixture marker." >&2
  exit 1
fi

negative_started=1
if agent_browser "$negative_session" --allowed-domains localhost \
  open "${url}${negative_marker}" >"$tmp/negative.out" 2>&1; then
  echo "The pinned CLI unexpectedly accepted --allowed-domains with --cdp." >&2
  exit 1
fi
if ! grep -F -- '--allowed-domains is not supported with --cdp' "$tmp/negative.out" >/dev/null; then
  echo "The negative check failed without the pinned CLI's specific --cdp refusal." >&2
  cat "$tmp/negative.out" >&2
  exit 1
fi
if grep -F "$negative_marker" "$tmp/requests" >/dev/null 2>&1; then
  echo "The denied loopback navigation reached the fixture server." >&2
  exit 1
fi
echo "agent-browser v0.45.0 CDP snapshot and loopback policy refusal passed"
