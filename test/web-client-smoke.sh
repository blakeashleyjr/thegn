#!/usr/bin/env bash
# Browser acceptance for the packaged web client (THE-3984, tasks 7.1/7.3).
#
#   test/web-client-smoke.sh THEGN_BIN WEB_BUNDLE_DIR
#
# Starts a disposable `thegn serve` the way the server image does: the bundle
# arrives only through THEGN_SERVE_PACKAGED_BROWSER_BUNDLE_DIR, with no
# `serve.browser_bundle_dir` configured. One attachable session appends every
# line it reads to a file, a read+write pairing link is minted with
# `thegn pair new`, and gui/web/tests/serve-smoke.mjs drives that /pair link in
# Chromium: pair, authenticated session list, attach, typed input, a cut
# connection, reconnect. Needs node with `playwright` installed beside the
# script (npm install --prefix gui/web/tests --no-save playwright@1.54.2) and a
# Chromium that playwright can launch. Throwaway state; nothing real is touched.
set -euo pipefail

thegn="${1:?usage: web-client-smoke.sh THEGN_BIN WEB_BUNDLE_DIR}"
bundle="${2:?usage: web-client-smoke.sh THEGN_BIN WEB_BUNDLE_DIR}"
repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
api_port="${API_PORT:-5391}"
evidence="${EVIDENCE_DIR:-/tmp/the-3984}"

[ -x "$thegn" ] || {
  echo "web-client-smoke: no thegn binary at $thegn" >&2; exit 1
}
[ -f "$bundle/index.html" ] || {
  echo "web-client-smoke: $bundle has no index.html" >&2; exit 1
}

# shellcheck source=test/lib/env_scrub.sh disable=SC1091
. "$repo/test/lib/env_scrub.sh"
env_scrub_matching '^THEGN_' || exit 1
unset SSH_AUTH_SOCK GPG_AGENT_INFO

root="$(mktemp -d /tmp/thegn-websmoke.XXXXXX)"
export XDG_STATE_HOME="$root/state" XDG_RUNTIME_DIR="$root/run" XDG_CONFIG_HOME="$root/config"
export XDG_DATA_HOME="$root/data" XDG_CACHE_HOME="$root/cache" HOME="$root/home"
export THEGN_SANDBOX_BACKEND=none
mkdir -p "$XDG_STATE_HOME" "$XDG_CONFIG_HOME/thegn" "$XDG_RUNTIME_DIR" "$XDG_DATA_HOME" \
  "$XDG_CACHE_HOME" "$HOME" "$root/work"
chmod 700 "$XDG_RUNTIME_DIR"
cat >"$XDG_CONFIG_HOME/thegn/config.toml" <<EOF
[daemon]
enabled = true

[serve]
bind = "127.0.0.1:$api_port"
topology = "direct"
EOF

serve_pid=""
cleanup() {
  trap - EXIT INT TERM
  if [ -n "$serve_pid" ] && kill -0 "$serve_pid" 2>/dev/null; then
    "$thegn" daemon stop >/dev/null 2>&1 || true
    for _ in $(seq 1 50); do
      kill -0 "$serve_pid" 2>/dev/null || break
      sleep 0.1
    done
    kill "$serve_pid" 2>/dev/null || true
    wait "$serve_pid" 2>/dev/null || true
  fi
  rm -rf -- "$root"
}
trap cleanup EXIT INT TERM

# The image's default path: only the packaged-bundle fallback is set.
THEGN_SERVE_PACKAGED_BROWSER_BUNDLE_DIR="$bundle" \
  "$thegn" serve --bind "127.0.0.1:$api_port" --no-pair-url >"$root/serve.log" 2>&1 &
serve_pid=$!
ready=0
for _ in $(seq 1 100); do
  kill -0 "$serve_pid" 2>/dev/null || break
  if curl -fsS "http://127.0.0.1:$api_port/health" >/dev/null 2>&1; then
    ready=1
    break
  fi
  sleep 0.2
done
if [ "$ready" != 1 ]; then
  echo "web-client-smoke: thegn serve did not come up; its log:" >&2
  cat "$root/serve.log" >&2
  exit 1
fi

typed="$root/typed.txt"
params="$(python3 -c 'import json,sys
script = "while IFS= read -r l; do printf \"%s\\n\" \"$l\" >> " + sys.argv[2] + "; done"
print(json.dumps({"argv": ["/bin/sh", "-c", script], "cwd": sys.argv[1], "rows": 24, "cols": 80}))' \
  "$root/work" "$typed")"
"$thegn" api call sessions.open --params "$params" >/dev/null

pair_out="$("$thegn" pair new --scope read,write --label web-smoke --ttl-mins 10)"
pair_url="$(printf '%s\n' "$pair_out" | grep -Eo 'https?://[^ ]*/pair#t=tgp1_[0-9a-f_]+' | head -n 1)"
[ -n "$pair_url" ] || {
  echo "web-client-smoke: no /pair link in 'thegn pair new' output" >&2; exit 1
}

PAIR_URL="$pair_url" TYPED_FILE="$typed" node "$repo/gui/web/tests/serve-smoke.mjs" "$evidence"
