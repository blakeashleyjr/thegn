#!/usr/bin/env bash
# Clean-room capture driver for the 15-20 s hero clip (THE-2635).
#
# Opens a public OSS repository in thegn inside a throwaway HOME, drives the
# core loop from hero-steps.tsv through a private muse session, and saves the
# asciinema cast that test/demo/hero.py turns into the captioned MP4/WebM/GIF.
# See test/demo/README.md ("Hero clip").
set -euo pipefail

SCRIPT_DIR="$(cd "${BASH_SOURCE[0]%/*}" && pwd)"
OUT="${TMPDIR:-/tmp}/thegn-hero-out"
BIN="${THEGN_BIN:-target/release/thegn}"
SIZE=132x36
STEPS="$SCRIPT_DIR/hero-steps.tsv"
# A popular, permissively licensed repository at a pinned tag, so every take
# shows the same tree. --repo accepts any git URL or local path.
REPO="https://github.com/BurntSushi/ripgrep.git"
REV="14.1.1"
SANDBOX_BACKEND=""
NO_PROMPT=0
DRY_RUN=0
SESSION=hero

fail() {
  printf 'hero: %s\n' "$*" >&2
  exit 2
}

while (($#)); do
  case "$1" in
  --out)
    (($# >= 2)) || fail "--out needs a directory"
    OUT=$2
    shift 2
    ;;
  --bin)
    (($# >= 2)) || fail "--bin needs a path"
    BIN=$2
    shift 2
    ;;
  --size)
    (($# >= 2)) || fail "--size needs WxH"
    SIZE=$2
    shift 2
    ;;
  --steps)
    (($# >= 2)) || fail "--steps needs a file"
    STEPS=$2
    shift 2
    ;;
  --repo)
    (($# >= 2)) || fail "--repo needs a git URL or path"
    REPO=$2
    shift 2
    ;;
  --rev)
    (($# >= 2)) || fail "--rev needs a tag or branch"
    REV=$2
    shift 2
    ;;
  --sandbox-backend)
    (($# >= 2)) || fail "--sandbox-backend needs a backend name"
    SANDBOX_BACKEND=$2
    shift 2
    ;;
  --no-prompt)
    NO_PROMPT=1
    shift
    ;;
  --dry-run)
    DRY_RUN=1
    shift
    ;;
  *)
    fail "unknown option: $1"
    ;;
  esac
done

[[ -r $STEPS ]] || fail "cannot read steps file: $STEPS"

validate_steps() {
  local kind arg note extra line=0 key_pattern
  key_pattern='^((ctrl|alt|shift|super)\+)*([a-z0-9]|[/.,;\[\]`-]|enter|escape|space|tab|up|down|left|right|f[0-9]{1,2})$'
  while IFS=$'\t' read -r kind arg note extra || [[ -n "${kind:-}${arg:-}${note:-}${extra:-}" ]]; do
    ((line += 1))
    [[ -z ${kind:-} || $kind == \#* ]] && continue
    [[ -z ${extra:-} ]] || fail "$STEPS:$line: expected at most three tab-separated fields"
    case "$kind" in
    wait)
      [[ ${#arg} -ge 4 ]] || fail "$STEPS:$line: wait text is too short"
      [[ -z ${note:-} || $note =~ ^[0-9]{1,6}$ ]] || fail "$STEPS:$line: invalid wait timeout"
      ;;
    key)
      [[ $arg =~ $key_pattern ]] || fail "$STEPS:$line: invalid key chord"
      ;;
    text) [[ -n $arg ]] || fail "$STEPS:$line: text is empty" ;;
    pause)
      if ! [[ $arg =~ ^[0-9]{1,5}$ ]] || ((10#$arg > 60000)); then
        fail "$STEPS:$line: pause must be 0-60000 milliseconds"
      fi
      ;;
    snap)
      [[ $arg =~ ^[A-Za-z0-9][A-Za-z0-9._-]{0,79}$ && $arg != . && $arg != .. ]] || fail "$STEPS:$line: snapshot name must be a safe basename"
      ;;
    manual) [[ -n $arg ]] || fail "$STEPS:$line: manual instruction is empty" ;;
    assert-agent | queue | assert-merge)
      [[ $arg == - ]] || fail "$STEPS:$line: $kind takes '-'"
      ;;
    cleanup) ;;
    *) fail "$STEPS:$line: unknown step kind: $kind" ;;
    esac
  done <"$STEPS"
}

validate_steps

count_steps() {
  local total=0 kind arg note
  while IFS=$'\t' read -r kind arg note || [[ -n "${kind:-}${arg:-}${note:-}" ]]; do
    [[ -z ${kind:-} || $kind == \#* ]] && continue
    ((total += 1))
  done <"$STEPS"
  printf '%d' "$total"
}

if ((DRY_RUN)); then
  total=$(count_steps)
  printf 'hero: clone %s at %s into a throwaway HOME\n' "$REPO" "${REV:-HEAD}"
  index=0
  while IFS=$'\t' read -r kind arg note || [[ -n "${kind:-}${arg:-}${note:-}" ]]; do
    [[ -z ${kind:-} || $kind == \#* ]] && continue
    ((index += 1))
    printf 'hero: step %d/%d %s %s\n' "$index" "$total" "$kind" "${arg:--}"
  done <"$STEPS"
  printf 'hero: trace %s/trace/output.cast\n' "$OUT"
  exit 0
fi

mkdir -p "$OUT" || fail "cannot create output directory: $OUT"
OUT="$(cd "$OUT" && pwd)"
MUSE_BIN="$(command -v muse)" || fail "muse is required on PATH"
GIT_BIN="$(command -v git)" || fail "git is required on PATH"
[[ -x $BIN ]] || fail "built binary is not executable: $BIN (build it first: just release)"
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"

T="$(mktemp -d)" || fail "could not create the clean room"
trap 'rm -rf "$T"' EXIT
mkdir -p "$T/home" "$T/cfg/thegn" "$T/state" "$T/run" "$T/bin" || fail "could not create clean-room directories"
chmod 700 "$T/run" || fail "could not protect the runtime directory"
printf '[user]\nname = demo\nemail = demo@example.invalid\n' >"$T/gitconfig" || fail "could not write private Git config"
PRIVATE_GIT_CONFIG="$T/gitconfig"

{
  if [[ -n $SANDBOX_BACKEND ]]; then
    printf '[sandbox]\nbackend = "%s"\n' "$SANDBOX_BACKEND"
  fi
  printf '[media]\nenabled = false\n'
  printf '[merge_queue]\ngate_command = "true"\ngate_sandbox = "off"\n'
  printf '[[agents]]\nname = "demo-agent"\ncommand = "./.hero-fixtures/demo-agent"\n'
} >"$T/cfg/thegn/config.toml" || fail "could not write clean-room config"

PRIVATE_PATH="$(dirname "$MUSE_BIN"):$(dirname "$GIT_BIN"):/usr/local/bin:/usr/bin:/bin"
private_run() {
  env -i \
    PATH="$PRIVATE_PATH" HOME="$T/home" XDG_CONFIG_HOME="$T/cfg" \
    XDG_STATE_HOME="$T/state" XDG_RUNTIME_DIR="$T/run" \
    GIT_CONFIG_GLOBAL="$PRIVATE_GIT_CONFIG" GIT_CONFIG_SYSTEM=/dev/null \
    DBUS_SESSION_BUS_ADDRESS=unix:path=/dev/null/e2e-no-dbus \
    THEGN_SKIP_ONBOARDING=1 MUSE_READY=1 TERM=xterm-256color \
    SHELL=./.hero-fixtures/herosh MUSE_SOCKET="$T/muse.sock" \
    "$@"
}

clone_args=(clone -q --depth 1)
[[ -n $REV ]] && clone_args+=(--branch "$REV")
private_run "$GIT_BIN" "${clone_args[@]}" "$REPO" "$T/repo" || fail "could not clone $REPO"
# A shallow tag clone is detached; give the session a stable main branch.
private_run "$GIT_BIN" -C "$T/repo" checkout -q -B main || fail "could not create main in the clone"

# Keep fixtures inside the cloned worktree: worktree-scoped bwrap mounts expose
# them, while sibling temp paths and /tmp are intentionally absent.
mkdir -p "$T/repo/.hero-fixtures" || fail "could not create worktree fixtures"
# Bash accepts the -c and -lc flags shellinv uses and keeps the neutral prompt.
cp "$SCRIPT_DIR/fixtures/herosh" "$T/repo/.hero-fixtures/herosh" || fail "could not install shell wrapper"
chmod +x "$T/repo/.hero-fixtures/herosh" || fail "could not make shell wrapper executable"

# A scripted stand-in agent: deterministic, offline, and free of account data.
# The tracked fixture follows the agent worktree's allowed file mount.
cp "$SCRIPT_DIR/fixtures/demo-agent" "$T/repo/.hero-fixtures/demo-agent" || fail "could not install demo agent"
chmod +x "$T/repo/.hero-fixtures/demo-agent" || fail "could not make demo agent executable"
printf '[user]\nname = demo\nemail = demo@example.invalid\n' >"$T/repo/.hero-fixtures/gitconfig" || fail "could not write clean-room git config"
PRIVATE_GIT_CONFIG="$T/repo/.hero-fixtures/gitconfig"
private_run "$GIT_BIN" -C "$T/repo" add .hero-fixtures || fail "could not stage clean-room fixtures"
private_run "$GIT_BIN" -C "$T/repo" -c commit.gpgsign=false commit -q -m "chore: seed hero capture fixtures" || fail "could not commit clean-room fixtures"
private_run "$GIT_BIN" -C "$T/repo" checkout -q -B main || fail "could not reset the clone to main"

SESSION_OPEN=0
MUSE_DAEMON=0
THEGN_DAEMON_CLEAN=0
stop_muse_daemon() {
  ((MUSE_DAEMON)) || return 0
  private_run "$MUSE_BIN" serve --stop || return 1
  MUSE_DAEMON=0
}
cleanup_daemon() {
  local attempt=0 sockets
  ((THEGN_DAEMON_CLEAN)) && return 0
  while ((attempt < 20)); do
    private_run "$BIN" daemon stop >/dev/null 2>&1 || return 1
    sockets=$(find "$T/run" -type s -print -quit 2>/dev/null) || return 1
    if [[ -z $sockets ]]; then
      THEGN_DAEMON_CLEAN=1
      return 0
    fi
    ((attempt += 1))
    sleep 0.5
  done
  return 1
}

on_exit() {
  local status=$?
  trap - EXIT HUP INT TERM
  if ((SESSION_OPEN)); then
    private_run "$MUSE_BIN" session trace "$SESSION" --out "$OUT/trace-partial" >/dev/null || true
    if ! private_run "$MUSE_BIN" session close "$SESSION" >/dev/null; then
      printf 'hero: could not close private muse session\n' >&2
      status=1
    fi
    SESSION_OPEN=0
  fi
  if ! stop_muse_daemon; then
    printf 'hero: could not stop private muse daemon\n' >&2
    status=1
  fi
  if ! cleanup_daemon; then
    printf 'hero: daemon cleanup did not confirm the endpoint was removed\n' >&2
    status=1
  fi
  rm -rf "$T" || status=1
  exit "$status"
}
trap on_exit EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

MUSE_DAEMON=1
private_run "$MUSE_BIN" session open --name "$SESSION" --size "$SIZE" --cwd "$T/repo" \
  --env "HOME=$T/home" \
  --env "XDG_CONFIG_HOME=$T/cfg" \
  --env "XDG_STATE_HOME=$T/state" \
  --env "XDG_RUNTIME_DIR=$T/run" \
  --env SHELL=./.hero-fixtures/herosh \
  --env GIT_CONFIG_GLOBAL=./.hero-fixtures/gitconfig \
  --env GIT_CONFIG_SYSTEM=/dev/null \
  --env DBUS_SESSION_BUS_ADDRESS=unix:path=/dev/null/e2e-no-dbus \
  --env THEGN_SKIP_ONBOARDING=1 \
  --env MUSE_READY=1 \
  --env TERM=xterm-256color \
  -- "$BIN" || fail "muse could not open the thegn session"
SESSION_OPEN=1

total=$(count_steps)
index=0
find_demo_agent_worktree() {
  local branch path current
  branch="$(private_run "$GIT_BIN" -C "$T/repo" for-each-ref --format='%(refname:short)' refs/heads | while IFS= read -r current; do
    [[ $current == main ]] && continue
    if ! private_run "$GIT_BIN" -C "$T/repo" diff --quiet main "$current" -- README.md; then
      printf '%s\n' "$current"
      break
    fi
  done)"
  [[ -n $branch ]] || fail "agent worktree has no README change to enqueue"
  path="$(private_run "$GIT_BIN" -C "$T/repo" worktree list --porcelain | awk -v wanted="refs/heads/$branch" '
    /^worktree / { path = substr($0, 10) }
    $0 == "branch " wanted { print path; exit }
  ')"
  [[ -n $path ]] || fail "could not locate the agent worktree"
  printf '%s\n' "$path"
}

assert_demo_agent_commit() {
  local path
  path="$(find_demo_agent_worktree)"
  private_run "$GIT_BIN" -C "$path" show HEAD:README.md |
    grep -Fq 'See CHANGELOG.md for release notes.' || fail "agent did not commit before review"
}

queue_demo_agent() {
  local path
  path="$(find_demo_agent_worktree)"
  private_run "$BIN" merge add "$path" || fail "could not enqueue the agent worktree"
}

assert_agent_merged() {
  private_run "$GIT_BIN" -C "$T/repo" show refs/heads/main:README.md |
    grep -Fq 'See CHANGELOG.md for release notes.' || fail "main does not contain the agent commit"
}

while IFS=$'\t' read -r kind arg note || [[ -n "${kind:-}${arg:-}${note:-}" ]]; do
  [[ -z ${kind:-} || $kind == \#* ]] && continue
  ((index += 1))
  printf 'hero: step %d/%d %s %s\n' "$index" "$total" "$kind" "${arg:--}"
  case "$kind" in
  wait)
    private_run "$MUSE_BIN" session wait "$SESSION" --visible "$arg" --timeout-ms "${note:-15000}" || fail "wait timed out on: $arg"
    ;;
  key)
    private_run "$MUSE_BIN" session send "$SESSION" --key "$arg" || fail "could not send key: $arg"
    ;;
  text)
    private_run "$MUSE_BIN" session send "$SESSION" --text "$arg" --key enter || fail "could not send text"
    ;;
  pause)
    sleep "$((10#$arg / 1000)).$(printf '%03d' "$((10#$arg % 1000))")" || fail "pause failed"
    ;;
  snap)
    private_run "$MUSE_BIN" session snap "$SESSION" >"$OUT/$arg.txt" || fail "could not save snapshot: $arg"
    ;;
  manual)
    if ((NO_PROMPT)); then
      printf 'hero: manual: %s\n' "$arg"
    else
      printf 'hero: manual: %s\nPress Enter when ready. ' "$arg"
      read -r </dev/tty
    fi
    ;;
  cleanup)
    # Save the cast while the session is still open, then close it, so the
    # trace always holds the whole take.
    private_run "$MUSE_BIN" session trace "$SESSION" --out "$OUT/trace" || fail "could not save the hero trace"
    private_run "$MUSE_BIN" session close "$SESSION" || fail "could not close the hero session"
    SESSION_OPEN=0
    stop_muse_daemon || fail "could not stop private muse daemon"
    cleanup_daemon || fail "daemon cleanup did not confirm the endpoint was removed"
    ;;
  queue)
    queue_demo_agent
    ;;
  assert-agent)
    assert_demo_agent_commit
    ;;
  assert-merge)
    assert_agent_merged
    ;;
  *)
    fail "unknown step kind: $kind"
    ;;
  esac
done <"$STEPS"

((SESSION_OPEN == 0)) || fail "steps file must end with cleanup"
printf 'hero: asciinema cast %s\n' "$OUT/trace/output.cast"
printf 'hero: next: just demo-hero-render --input %s --out-dir %s\n' "$OUT/trace/output.cast" "$OUT"
