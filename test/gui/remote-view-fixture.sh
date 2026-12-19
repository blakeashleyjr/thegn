#!/usr/bin/env bash
# Reproducible native-client view fixture: an isolated daemon owns a throwaway
# repository/worktree; a clean GUI profile connects over scoped loopback TCP.
# No credentials or caller checkout/database are used.
#
# Build the binaries on the Mac build host, then run from the repo root:
#   THEGN_BIN=target/debug/thegn THEGN_GUI_BIN=target/debug/thegn-gui \
#     test/gui/remote-view-fixture.sh [output-dir]
set -euo pipefail
umask 077

root="$(cd "$(dirname "$0")/../.." && pwd)"
thegn="${THEGN_BIN:-$root/target/debug/thegn}"
gui="${THEGN_GUI_BIN:-$root/target/debug/thegn-gui}"
out="${1:-$root/target/gui-shots/remote-view-fixture}"
package_root="${THEGN_GUI_PACKAGE_ROOT:-}"
[ -x "$thegn" ] || {
  echo "missing thegn binary: $thegn" >&2
  exit 2
}
[ -x "$gui" ] || {
  echo "missing thegn-gui binary: $gui" >&2
  exit 2
}
if [ -z "$package_root" ]; then
  resolved_gui="$(readlink -f "$gui")"
  case "$resolved_gui" in
  */bin/thegn-gui)
    candidate="${resolved_gui%/bin/thegn-gui}"
    if [ -s "$candidate/share/applications/thegn-gui.desktop" ] && [ -s "$candidate/share/icons/hicolor/scalable/apps/thegn-gui.svg" ]; then
      package_root="$candidate"
    fi
    ;;
  esac
fi
if [ -n "$package_root" ]; then
  package_root="$(readlink -f "$package_root")"
  [ "$(readlink -f "$gui")" = "$package_root/bin/thegn-gui" ] || {
    echo "THEGN_GUI_BIN must be the packaged entry point at $package_root/bin/thegn-gui" >&2
    exit 2
  }
  export THEGN_GUI_PACKAGE_ROOT="$package_root"
  export PATH="$package_root/bin:$PATH"
  echo "package output: $package_root"
  echo "reviewed revision: $(git -C "$root" rev-parse HEAD)"
  echo "guest/platform: $(uname -srm)"
  echo "installed desktop entry: $package_root/share/applications/thegn-gui.desktop"
  echo "installed icon: $package_root/share/icons/hicolor/scalable/apps/thegn-gui.svg"
fi
mkdir -p "$out"
exec > >(tee "$out/acceptance.log") 2>&1

# The fixture runs from a disposable HOME and XDG profile. In particular, the
# client gets a separate, empty state directory from the daemon.
while IFS= read -r var; do unset "$var"; done < <(compgen -e | grep '^THEGN_' || true)
while IFS= read -r var; do unset "$var"; done < <(compgen -e | grep -E '^(GIT_|KUBECONFIG$|NETRC$|CURL_HOME$|AWS_|AZURE_|GOOGLE_|GCP_|GH_|GITHUB_|GITLAB_|GLAB_|BITBUCKET_|DOCKER_)' || true)
while IFS= read -r var; do
  case "$var" in
  *_TOKEN | *_SECRET | *_PASSWORD | *_PASS | *_CREDENTIAL | *_CREDENTIALS | *_API_KEY | *_ACCESS_KEY | *_PRIVATE_KEY | *_AUTH)
    unset "$var"
    ;;
  esac
done < <(compgen -e)
unset SSH_AUTH_SOCK GPG_AGENT_INFO HTTP_PROXY HTTPS_PROXY ALL_PROXY http_proxy https_proxy all_proxy
export GIT_CONFIG_NOSYSTEM=1
export GIT_CONFIG_GLOBAL=/dev/null
export THEGN_SANDBOX_BACKEND=none

fixture="$(mktemp -d /tmp/thegn-remote-view.XXXXXX)"
daemon_pid=""
pair_id=""
cleanup() {
  if [ -s "$fixture/client/read-token" ] && [ -f "$out/run.log" ]; then
    python3 - "$fixture/client/read-token" "$out/run.log" <<'PY'
import pathlib, sys
token = pathlib.Path(sys.argv[1]).read_bytes().strip()
log = pathlib.Path(sys.argv[2])
log.write_bytes(log.read_bytes().replace(token, b"[redacted fixture credential]"))
PY
  fi
  if [ -n "$pair_id" ] && [ -x "$thegn" ]; then
    HOME="$fixture/home" XDG_STATE_HOME="$fixture/daemon-state" XDG_CONFIG_HOME="$fixture/daemon-config" XDG_DATA_HOME="$fixture/daemon-data" XDG_CACHE_HOME="$fixture/daemon-cache" XDG_RUNTIME_DIR="$fixture/daemon-run" THEGN_CONTROL_SOCKET="$sock" \
      "$thegn" pair revoke "$pair_id" >"$fixture/revoke.log" 2>&1 || true
  fi
  rm -f "$fixture/client/read-token"
  if [ -n "$daemon_pid" ] && kill -0 "$daemon_pid" 2>/dev/null; then
    kill "$daemon_pid" 2>/dev/null || true
    wait "$daemon_pid" 2>/dev/null || true
  fi
  if [ "${KEEP_REMOTE_VIEW_FIXTURE:-0}" = 1 ]; then
    echo "fixture state kept at $fixture"
  else
    rm -rf "$fixture"
  fi
}
trap cleanup EXIT INT TERM

export HOME="$fixture/home"
export XDG_STATE_HOME="$fixture/daemon-state"
export XDG_CONFIG_HOME="$fixture/daemon-config"
export XDG_DATA_HOME="$fixture/daemon-data"
export XDG_CACHE_HOME="$fixture/daemon-cache"
export XDG_RUNTIME_DIR="$fixture/daemon-run"
mkdir -p "$HOME" "$XDG_STATE_HOME" "$XDG_CONFIG_HOME/thegn" "$XDG_DATA_HOME" "$XDG_CACHE_HOME" "$XDG_RUNTIME_DIR" "$fixture/repo"
chmod 700 "$XDG_RUNTIME_DIR"
sock="$XDG_RUNTIME_DIR/thegn/fixture/daemon.sock"
mkdir -p "$(dirname "$sock")"
cat >"$XDG_CONFIG_HOME/thegn/config.toml" <<EOF
[daemon]
socket = "$sock"
EOF

git_demo() {
  git -c user.name='GUI fixture' -c user.email='gui-fixture@example.invalid' \
    -c commit.gpgsign=false -c init.defaultBranch=main "$@"
}
git_demo -C "$fixture/repo" init -q
mkdir -p "$fixture/repo/src"
printf '# Remote GUI fixture\n' >"$fixture/repo/README.md"
cat >"$fixture/repo/src/lib.rs" <<'EOF'
pub fn fixture() -> &'static str { "daemon-side worktree" }
EOF
git_demo -C "$fixture/repo" add -A
git_demo -C "$fixture/repo" commit -q -m 'create remote GUI fixture'

"$thegn" serve --bind 127.0.0.1:0 --no-pair-url >"$fixture/daemon.log" 2>&1 &
daemon_pid=$!
for _ in $(seq 1 100); do
  grep -q 'control backend listening on 127.0.0.1:' "$fixture/daemon.log" && break
  kill -0 "$daemon_pid" 2>/dev/null || break
  sleep 0.1
done
[ -S "$sock" ] || {
  cat "$fixture/daemon.log" >&2
  echo 'daemon control socket did not appear' >&2
  exit 1
}
origin="http://$(sed -n 's/^thegn control backend listening on \(127\.0\.0\.1:[0-9][0-9]*\).*/\1/p' "$fixture/daemon.log" | head -n 1)"
[ "$origin" != http:// ] || {
  cat "$fixture/daemon.log" >&2
  echo 'loopback TCP listener did not appear' >&2
  exit 1
}

# Register a daemon-side worktree and make its git panel visibly non-empty.
wt="$(HOME="$fixture/home" XDG_STATE_HOME="$fixture/daemon-state" XDG_CONFIG_HOME="$fixture/daemon-config" XDG_DATA_HOME="$fixture/daemon-data" XDG_CACHE_HOME="$fixture/daemon-cache" XDG_RUNTIME_DIR="$fixture/daemon-run" THEGN_CONTROL_SOCKET="$sock" "$thegn" wt new --repo "$fixture/repo" gui-remote 2>>"$fixture/worktree.log" | tail -n 1)"
[ -d "$wt" ] || {
  cat "$fixture/worktree.log" >&2
  echo "worktree was not created: $wt" >&2
  exit 1
}
printf '\n// changed on daemon side\n' >>"$wt/src/lib.rs"
printf 'daemon-only note\n' >"$wt/REMOTE-NOTE.md"

# The clean client profile starts with no state. It has no worktree, database,
# token, or inherited daemon identity; the explicit socket is its only route.
client="$fixture/client"
mkdir -p "$client/home" "$client/state" "$client/config" "$client/data" "$client/cache" "$client/run"
chmod 700 "$client/run"
printf 'setup_complete = true\n' >"$client/config/gui.toml"
if find "$client/state" -mindepth 1 -print -quit | grep -q .; then
  echo 'client state must be empty before launch' >&2
  exit 1
fi
export HOME="$client/home" XDG_STATE_HOME="$client/state" XDG_CONFIG_HOME="$client/config"
export XDG_DATA_HOME="$client/data" XDG_CACHE_HOME="$client/cache" XDG_RUNTIME_DIR="$client/run"
unset THEGN_CONTROL_SOCKET
mkdir -p "$out"
echo 'daemon/client profiles: isolated; client state before launch: empty'
echo 'client route: native thegn-gui --connect <private loopback origin> --token-file <private read token>'

# Mint and redeem an ephemeral read-only capability. Keep both the one-time
# code and redeemed token out of logs and command output.
pair_output="$(HOME="$fixture/home" XDG_STATE_HOME="$fixture/daemon-state" XDG_CONFIG_HOME="$fixture/daemon-config" XDG_DATA_HOME="$fixture/daemon-data" XDG_CACHE_HOME="$fixture/daemon-cache" XDG_RUNTIME_DIR="$fixture/daemon-run" THEGN_CONTROL_SOCKET="$sock" "$thegn" pair new --scope read --ttl-mins 2 --label native-remote-view --host 127.0.0.1 --port "${origin##*:}" 2>"$fixture/pair.log")" || {
  cat "$fixture/pair.log" >&2
  echo 'could not mint fixture read capability' >&2
  exit 1
}
pair_code="$(printf '%s\n' "$pair_output" | sed -n 's/.*&t=\(tgp1_[A-Za-z0-9_-]*\).*/\1/p' | head -n 1)"
pair_id="$(printf '%s\n' "$pair_output" | sed -n 's/^pairing id *: *//p' | head -n 1)"
unset pair_output
[ -n "$pair_code" ] && [ -n "$pair_id" ] || {
  echo 'pair command did not return a pairing code and id' >&2
  exit 1
}
token_file="$fixture/client/read-token"
printf '%s' "$pair_code" | python3 -c 'import json,sys,urllib.request
origin, token_file = sys.argv[1:]
code = sys.stdin.read()
try:
    req = urllib.request.Request(origin + "/v1/pair", data=json.dumps({"code": code, "label": "native-remote-view"}).encode(), headers={"Content-Type": "application/json"}, method="POST")
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with opener.open(req, timeout=5) as r:
        body = json.load(r)
    if not isinstance(body, dict) or not isinstance(body.get("token"), str) or not body["token"] or body["token"].strip() != body["token"] or body.get("scopes") != "read":
        raise ValueError("unexpected capability response")
    import os
    fd = os.open(token_file, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "w") as f: f.write(body["token"] + "\n")
except Exception as e:
    status = getattr(e, "code", "request failed")
    print("pair redemption failed:", status, file=sys.stderr)
    sys.exit(1)
' "$origin" "$token_file"
unset pair_code
echo 'client capability: read-only; pairing credential withheld'

export THEGN_GUI_RENDER_RECEIPT="$out/render-receipt.txt"
if [ -n "$package_root" ]; then
  export THEGN_GUI_PACKAGE_ROOT="$package_root"
  export PATH="$package_root/bin:$PATH"
fi
receipt="$THEGN_GUI_RENDER_RECEIPT"
export THEGN_CLIENT_PROFILE_ROOT="$client"
export THEGN_CLIENT_HOME="$client/home"
export THEGN_CLIENT_CONFIG_HOME="$client/config"
export THEGN_CLIENT_STATE_HOME="$client/state"
export THEGN_CLIENT_DATA_HOME="$client/data"
export THEGN_CLIENT_CACHE_HOME="$client/cache"
mkdir -p "$out"
: >"$receipt"
rm -f "$out/native-demo.png"
if [ "$(uname -s)" = Darwin ]; then
  (cd "$client/run" && "$gui" --connect "$origin" --token-file "$token_file" --config "$client/config/gui.toml") >"$out/run.log" 2>&1 &
  gui_pid=$!
  cleanup_gui() {
    kill "$gui_pid" 2>/dev/null || true
    wait "$gui_pid" 2>/dev/null || true
    gui_pid=""
  }
  trap 'cleanup_gui; cleanup' EXIT INT TERM
  if ! python3 "$root/test/gui/remote_view_receipt.py" wait "$receipt" 30; then
    echo 'native renderer receipt never contained all remote view evidence within 30 seconds' >&2
    exit 1
  fi
  if window_id="$(/usr/bin/swift "$root/test/gui/capture-pid-window.swift" "$gui_pid" 2>"$fixture/window-query.log")" && [[ $window_id =~ ^[0-9]+$ ]] && /usr/sbin/screencapture -x -l "$window_id" "$out/native-demo.png" 2>"$fixture/screencapture.log"; then
    echo "fixture-window screenshot: $out/native-demo.png (PID $gui_pid, window $window_id)"
  else
    rm -f "$out/native-demo.png"
    echo 'screenshot unavailable: could not verify and capture one unambiguous onscreen window owned by the fixture PID; renderer receipt retained'
  fi
  cleanup_gui
else
  echo "private daemon route: $origin"
  echo "client inherited XDG profile: HOME=$HOME CONFIG=$XDG_CONFIG_HOME STATE=$XDG_STATE_HOME DATA=$XDG_DATA_HOME CACHE=$XDG_CACHE_HOME RUNTIME=$XDG_RUNTIME_DIR"
  "$root/test/gui/headless-native.sh" "$gui" "$out" -- --connect "$origin" --token-file "$token_file"
fi
[ -s "$receipt" ] || {
  echo 'native renderer receipt missing or empty after GUI launch' >&2
  exit 1
}
python3 - "$receipt" <<'PY'
import sys
lines = open(sys.argv[1], encoding="utf-8").read().splitlines()
row = next((line for line in lines if '"Worktree gui-remote,' in line), None)
if row is None or "selected" not in row:
    raise SystemExit("renderer receipt does not show gui-remote selected in the sidebar")
if not any("Git and review badges: not available on this daemon" in line for line in lines):
    raise SystemExit("renderer receipt omits the explicit unavailable Git/review field")
start = next((i for i, line in enumerate(lines) if 'group "Details panel"' in line), None)
if start is None:
    raise SystemExit("renderer receipt has no Details panel group")
indent = len(lines[start]) - len(lines[start].lstrip())
panel = []
for line in lines[start + 1:]:
    if line.strip() and len(line) - len(line.lstrip()) <= indent:
        break
    panel.append(line)
if not any("REMOTE-NOTE.md" in line for line in panel):
    raise SystemExit("Details panel receipt omits daemon-owned REMOTE-NOTE.md")
PY
echo 'rendered receipt: daemon sidebar selection, selected-worktree panel data, unavailable Git/review field observed'
if find "$client/state" -mindepth 1 -print -quit | grep -q .; then
  echo 'client created unexpected state/database files:' >&2
  find "$client/state" -mindepth 1 -maxdepth 3 -print >&2
  exit 1
fi
if find "$client" -type f \( -name '*.db' -o -name '*.sqlite' -o -name '*.sqlite3' \) -print -quit | grep -q .; then
  echo 'client profile contains an unexpected database:' >&2
  find "$client" -type f \( -name '*.db' -o -name '*.sqlite' -o -name '*.sqlite3' \) -print >&2
  exit 1
fi
for profile_dir in "$client/config" "$client/data" "$client/cache" "$client/run"; do
  # The fixture seeds gui.toml (setup_complete) itself; anything else is unexpected.
  if find "$profile_dir" -type f ! -path "$client/config/gui.toml" -print -quit | grep -q .; then
    echo "client wrote unexpected data outside its state profile: $profile_dir" >&2
    find "$profile_dir" -maxdepth 3 -type f ! -path "$client/config/gui.toml" -print >&2
    exit 1
  fi
done
echo 'client state after launch: empty'
echo 'client config/data/cache/runtime after launch: empty; daemon databases remain daemon-owned'
python3 "$root/test/gui/remote_view_receipt.py" complete "$receipt"
python3 "$root/test/gui/remote_view_receipt.py" clean-profile "$client"
echo 'rendered receipt: selected daemon worktree, daemon-owned panel file, CI not-configured state'
echo 'client profile after launch: no worktrees or databases'
