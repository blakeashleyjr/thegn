#!/usr/bin/env bash
# Path routing of scripts/fold_regenerate.sh (THE-4527): each conflicted path
# runs only its own generator, lockfiles come before the --locked snapshot
# build, and an unknown path runs nothing.
#
# Stub `cargo` and `python3` record their arguments; nothing is built.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/tg-fold-regenerate-test-XXXXXX")"
cleanup() { rm -rf "$TMP" 2>/dev/null || true; }
trap cleanup EXIT

fail() {
  echo "fold-regenerate-test: $*" >&2
  exit 1
}

mkdir -p "$TMP/bin" "$TMP/work"
for tool in cargo python3; do
  cat >"$TMP/bin/$tool" <<'STUB'
#!/usr/bin/env bash
echo "${0##*/} $* [update=${THEGN_UPDATE_SNAPSHOTS:-}]" >>"$STUB_LOG"
if [ "${STUB_FAIL:-}" = "${0##*/}" ]; then exit 1; fi
STUB
  chmod +x "$TMP/bin/$tool"
done

# run <paths> [env assignment]...: run the dispatcher on the conflict set; sets
# $status and leaves its stderr in $TMP/err and the stub calls in $TMP/log.
run() {
  local paths="$1"
  shift
  : >"$TMP/log"
  status=0
  (cd "$TMP/work" && env -u THEGN_UPDATE_SNAPSHOTS -u STUB_FAIL "$@" \
    PATH="$TMP/bin:$PATH" STUB_LOG="$TMP/log" THEGN_REGENERATE_PATHS="$paths" \
    bash "$HERE/scripts/fold_regenerate.sh") >/dev/null 2>"$TMP/err" || status=$?
}

# expect <name> <status> <expected log>
expect() {
  [ "$status" = "$2" ] || fail "$1: exit $status, want $2: $(cat "$TMP/err")"
  [ "$(cat "$TMP/log")" = "$3" ] || fail "$1: ran: $(cat "$TMP/log")"
}

root_lock='cargo update --workspace --offline --manifest-path ./Cargo.toml [update=]'
gui_lock='cargo update --workspace --offline --manifest-path gui/Cargo.toml [update=]'
config='python3 -B scripts/gen_config_example.py [update=]'
snapshot='cargo test --locked -p thegn-svc --test control_schema control_wire_matches_the_committed_snapshot [update=1]'

run Cargo.lock
expect "root lockfile" 0 "$root_lock"

run docs/api/control-v1.json
expect "control snapshot" 0 "$snapshot"

run config/config.toml.example
expect "config example" 0 "$config"

run $'docs/api/control-v1.json\nconfig/config.toml.example\ngui/Cargo.lock\nCargo.lock'
expect "every route" 0 "$gui_lock"$'\n'"$root_lock"$'\n'"$config"$'\n'"$snapshot"

run $'Cargo.lock\nsrc/main.rs'
expect "unknown path" 3 ""
grep -q 'no regenerator for src/main.rs' "$TMP/err" || fail "unknown path: not named on stderr"

run ""
expect "empty conflict set" 2 ""

run $'Cargo.lock\ndocs/api/control-v1.json' STUB_FAIL=cargo
expect "failed generator" 1 "$root_lock"

echo "fold-regenerate-test: ok"
