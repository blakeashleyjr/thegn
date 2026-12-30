#!/usr/bin/env bash
# Interactive end-to-end test of the native GUI on a remote daemon: a "server"
# daemon with its own home and environment, a client with a local daemon of its
# own, and real key presses. Linux only (headless-native.sh's compositor).
# See REMOTE-VIEW-FIXTURE.md.
#
#   THEGN_BIN=target/debug/thegn THEGN_GUI_BIN=target/debug/thegn-gui \
#     bash test/gui/remote-interactive-fixture.sh [output-dir]
set -euo pipefail
umask 077

root="$(cd "$(dirname "$0")/../.." && pwd)"
thegn="$(realpath -m "${THEGN_BIN:-$root/target/debug/thegn}")"
gui="$(realpath -m "${THEGN_GUI_BIN:-$root/target/debug/thegn-gui}")"
out="$(realpath -m "${1:-$root/target/gui-shots/remote-interactive-fixture}")"
[ "$(uname -s)" = Linux ] || {
  echo 'the interactive fixture needs the Linux headless compositor' >&2
  exit 2
}
for binary in "$thegn" "$gui"; do
  [ -x "$binary" ] || {
    echo "missing binary: $binary" >&2
    exit 2
  }
done
mkdir -p "$out"

# Nothing of the caller's identity reaches either side.
# shellcheck source=test/lib/env_scrub.sh disable=SC1091
. "$root/test/lib/env_scrub.sh"
env_scrub_matching '^(THEGN_|GUI_FIXTURE_)' || exit 1
env_scrub_matching '^(GIT_|KUBECONFIG$|NETRC$|CURL_HOME$|AWS_|AZURE_|GOOGLE_|GCP_|GH_|GITHUB_|GITLAB_|GLAB_|BITBUCKET_|DOCKER_)' || exit 1
env_scrub_matching '_(TOKEN|SECRET|PASSWORD|PASS|CREDENTIAL|CREDENTIALS|API_KEY|ACCESS_KEY|PRIVATE_KEY|AUTH)$' || exit 1
unset SSH_AUTH_SOCK GPG_AGENT_INFO HTTP_PROXY HTTPS_PROXY ALL_PROXY http_proxy https_proxy all_proxy
unset ENV BASH_ENV EDITOR VISUAL
export GIT_CONFIG_NOSYSTEM=1
export GIT_CONFIG_GLOBAL=/dev/null

fixture="$(mktemp -d /tmp/thegn-remote-gui.XXXXXX)"
server="$fixture/server"
client="$fixture/client"
token_file="$client/token"
pids=()
cleanup() {
  if [ -s "$token_file" ]; then
    python3 - "$token_file" "$out" <<'PY' || true
import pathlib, sys
token = pathlib.Path(sys.argv[1]).read_bytes().strip()
for log in pathlib.Path(sys.argv[2]).rglob("*.log"):
    log.write_bytes(log.read_bytes().replace(token, b"[redacted fixture credential]"))
PY
  fi
  rm -f "$token_file"
  for pid in ${pids[@]+"${pids[@]}"}; do
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  done
  if [ "${KEEP_REMOTE_VIEW_FIXTURE:-0}" = 1 ]; then
    echo "fixture state kept at $fixture"
  else
    rm -rf "$fixture"
  fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# For the tools this script and headless-native.sh run (nix writes a cache). The
# daemons and the GUI each get their own directories below.
export HOME="$fixture/tools/home" XDG_CONFIG_HOME="$fixture/tools/config"
export XDG_STATE_HOME="$fixture/tools/state" XDG_DATA_HOME="$fixture/tools/data"
export XDG_CACHE_HOME="$fixture/tools/cache" XDG_RUNTIME_DIR="$fixture/tools/run"
mkdir -p "$HOME" "$XDG_CONFIG_HOME" "$XDG_STATE_HOME" "$XDG_DATA_HOME" "$XDG_CACHE_HOME" "$XDG_RUNTIME_DIR"

git_demo() {
  git -c user.name='GUI fixture' -c user.email='gui-fixture@example.invalid' \
    -c commit.gpgsign=false -c init.defaultBranch=main "$@"
}

# start_daemon NAME DIR HOME STATE SHELL: a daemon with one worktree, gui-NAME.
# Writes $fixture/NAME-thegn, the CLI as that daemon's owner runs it, and sets
# daemon_port.
start_daemon() {
  local name="$1" dir="$2" home="$3" state="$4" shell="$5"
  local sock="$dir/run/thegn/fixture/daemon.sock" cli="$fixture/$1-thegn" wt
  mkdir -p "$home" "$state" "$dir"/{config/thegn,data,cache,repo} "$(dirname "$sock")"
  printf '[daemon]\nsocket = "%s"\n' "$sock" >"$dir/config/thegn/config.toml"
  {
    printf '#!/usr/bin/env bash\nexec env'
    printf ' %q' "HOME=$home" "XDG_STATE_HOME=$state" "XDG_CONFIG_HOME=$dir/config" \
      "XDG_DATA_HOME=$dir/data" "XDG_CACHE_HOME=$dir/cache" "XDG_RUNTIME_DIR=$dir/run" \
      "SHELL=$shell" "THEGN_CONTROL_SOCKET=$sock" THEGN_SANDBOX_BACKEND=none "$thegn"
    # shellcheck disable=SC2016 # expanded by the generated script
    printf ' "$@"\n'
  } >"$cli"
  chmod 700 "$cli"
  # What the test types: leaves a mark in the home of the shell that ran it, and
  # a screen short enough for the receipt.
  cat >"$home/probe" <<'PROBE'
printf '\033[2J\033[Hprobe-%s\n' "$1"
printf '%s\n' "$1" >>"$HOME/probe.log"
PROBE

  git_demo -C "$dir/repo" init -q
  printf '# %s fixture\n' "$name" >"$dir/repo/README.md"
  git_demo -C "$dir/repo" add -A
  git_demo -C "$dir/repo" commit -q -m "create $name GUI fixture"

  (cd "$dir" && exec "$cli" serve --bind 127.0.0.1:0 --no-pair-url) >"$out/$name-daemon.log" 2>&1 &
  pids+=("$!")
  daemon_port=""
  for _ in $(seq 1 100); do
    daemon_port="$(sed -n 's/^thegn control backend listening on 127\.0\.0\.1:\([0-9][0-9]*\).*/\1/p' "$out/$name-daemon.log" | head -n 1)"
    [ -n "$daemon_port" ] && [ -S "$sock" ] && break
    sleep 0.1
  done
  [ -n "$daemon_port" ] && [ -S "$sock" ] || {
    cat "$out/$name-daemon.log" >&2
    echo "the $name daemon did not start" >&2
    exit 1
  }
  wt="$("$cli" wt new --repo "$dir/repo" "gui-$name" 2>"$out/$name-worktree.log" | tail -n 1)" || true
  [ -d "$wt" ] || {
    cat "$out/$name-worktree.log" >&2
    echo "the $name worktree was not created: $wt" >&2
    exit 1
  }
}

mkdir -p "$client"/{home,state,config,data,cache}
# The client's $SHELL. It works on the client and records every start, so the
# local run proves it is used and the remote runs that it is not. A process with
# the server's HOME cannot use it, as if the path existed only on the client.
cat >"$client/shell" <<EOF
#!/bin/sh
printf '%s\n' "\$HOME" >>'$client/shell-homes'
[ "\$HOME" != '$server/home' ] || exit 127
exec /bin/sh "\$@"
EOF
chmod 700 "$client/shell"

start_daemon remote "$server" "$server/home" "$server/state" /bin/sh
remote_port="$daemon_port"
# The client's own daemon shares the client's home and state directory (that is
# what makes it the profile's own), but none of its other directories.
start_daemon local "$fixture/client-daemon" "$client/home" "$client/state" "$client/shell"

python3 -B "$root/test/gui/recording_proxy.py" "$remote_port" \
  "$fixture/requests.log" "$fixture/proxy-port" 2>"$out/proxy.log" &
pids+=("$!")
for _ in $(seq 1 100); do
  [ -s "$fixture/proxy-port" ] && break
  sleep 0.1
done
[ -s "$fixture/proxy-port" ] || {
  cat "$out/proxy.log" >&2
  echo 'the recording proxy did not start' >&2
  exit 1
}
# One origin for every remote run: the saved layout is keyed by it.
origin="http://127.0.0.1:$(cat "$fixture/proxy-port")"

pair_output="$("$fixture/remote-thegn" pair new --scope read,write,exec --ttl-mins 2 --label native-remote-interactive --host 127.0.0.1 --port "$remote_port" 2>"$out/pair.log")" || {
  cat "$out/pair.log" >&2
  echo 'could not mint the fixture pairing' >&2
  exit 1
}
pair_code="$(printf '%s\n' "$pair_output" | sed -n 's/.*&t=\(tgp1_[A-Za-z0-9_-]*\).*/\1/p' | head -n 1)"
pair_id="$(printf '%s\n' "$pair_output" | sed -n 's/^pairing id *: *//p' | head -n 1)"
unset pair_output
[ -n "$pair_code" ] && [ -n "$pair_id" ] || {
  echo 'pair command did not return a pairing code and id' >&2
  exit 1
}
printf '%s' "$pair_code" |
  python3 -B "$root/test/gui/remote_interactive.py" redeem "http://127.0.0.1:$remote_port" "$token_file"
unset pair_code

# The client profile, shared by all four runs.
printf 'setup_complete = true\n' >"$client/config/gui.toml"
export SHELL="$client/shell"
export THEGN_CLIENT_PROFILE_ROOT="$client"
export THEGN_CLIENT_HOME="$client/home"
export THEGN_CLIENT_CONFIG_HOME="$client/config"
export THEGN_CLIENT_STATE_HOME="$client/state"
export THEGN_CLIENT_DATA_HOME="$client/data"
export THEGN_CLIENT_CACHE_HOME="$client/cache"
export THEGN_GUI_DRIVE="$fixture/drive"
printf '#!/usr/bin/env bash\nexec python3 -B %q "$@"\n' "$root/test/gui/remote_interactive.py" >"$THEGN_GUI_DRIVE"
chmod 700 "$THEGN_GUI_DRIVE"
export GUI_FIXTURE_ROOT="$fixture"
export GUI_FIXTURE_PAIRING="$pair_id"

# run_gui STEP [GUI ARGS...]: one GUI from launch to a normal close.
run_gui() {
  local step="$1"
  shift
  echo "== step $step"
  mkdir -p "$out/$step"
  : >"$out/$step/render-receipt.txt"
  GUI_FIXTURE_STEP="$step" THEGN_GUI_RENDER_RECEIPT="$out/$step/render-receipt.txt" \
    "$root/test/gui/headless-native.sh" "$gui" "$out/$step" -- "$@" --config "$client/config/gui.toml"
}
remote=(--connect "$origin" --token-file "$token_file")

# The client's own daemon, as a shell on that machine would name it. Remote runs
# do not inherit it.
export THEGN_CONTROL_SOCKET="$fixture/client-daemon/run/thegn/fixture/daemon.sock"
run_gui local-open
unset THEGN_CONTROL_SOCKET
run_gui remote-open "${remote[@]}"
export THEGN_CONTROL_SOCKET="$fixture/client-daemon/run/thegn/fixture/daemon.sock"
run_gui local-return
unset THEGN_CONTROL_SOCKET
GUI_FIXTURE_STEP=remote-ghost "$THEGN_GUI_DRIVE" ghost
run_gui remote-revoke "${remote[@]}"

cp "$fixture/requests.log" "$out/requests.log"
echo '== ok: remote shell, typing, separate layouts, restore and revocation'
