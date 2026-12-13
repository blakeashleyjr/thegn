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
command -v muse >/dev/null 2>&1 || fail "muse is required on PATH"
command -v git >/dev/null 2>&1 || fail "git is required on PATH"
[[ -x $BIN ]] || fail "built binary is not executable: $BIN (build it first: just release)"
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"

T="$(mktemp -d)" || fail "could not create the clean room"
trap 'rm -rf "$T"' EXIT
mkdir -p "$T/home" "$T/cfg/thegn" "$T/state" "$T/run" "$T/bin" || fail "could not create clean-room directories"
chmod 700 "$T/run" || fail "could not protect the runtime directory"

# Neutral prompt: no user, host or path in the shell prompt.
printf '#!/bin/sh\nexport PS1="$ "\nexec /bin/sh --norc --noprofile -i\n' >"$T/bin/herosh" || fail "could not write shell wrapper"
chmod +x "$T/bin/herosh" || fail "could not make shell wrapper executable"

# A scripted stand-in agent: deterministic, offline, and free of account data.
# It makes one small documentation edit and commits it so the review and merge
# beats have a real diff.
cat >"$T/bin/demo-agent" <<'AGENT' || fail "could not write demo agent"
#!/bin/sh
set -e
say() { printf '%s\n' "$1"; sleep 0.4; }
say "demo-agent: reading README.md"
say "demo-agent: tightening the install section"
printf '\nSee CHANGELOG.md for release notes.\n' >>README.md
git add README.md
git -c commit.gpgsign=false commit -q -m "docs: point to the changelog"
say "demo-agent: committed 1 change, ready for review"
exec /bin/sh --norc --noprofile -i
AGENT
chmod +x "$T/bin/demo-agent" || fail "could not make demo agent executable"

{
  if [[ -n $SANDBOX_BACKEND ]]; then
    printf '[sandbox]\nbackend = "%s"\n' "$SANDBOX_BACKEND"
  fi
  printf '[media]\nenabled = false\n'
  printf '[merge_queue]\ngate_command = "true"\n'
  printf '[[agents]]\nname = "demo-agent"\ncommand = "%s"\n' "$T/bin/demo-agent"
} >"$T/cfg/thegn/config.toml" || fail "could not write clean-room config"
printf '[user]\nname = demo\nemail = demo@example.invalid\n' >"$T/gitconfig" || fail "could not write clean-room git config"

export HOME="$T/home"
export XDG_CONFIG_HOME="$T/cfg"
export XDG_STATE_HOME="$T/state"
export XDG_RUNTIME_DIR="$T/run"
export GIT_CONFIG_GLOBAL="$T/gitconfig"
export GIT_CONFIG_SYSTEM=/dev/null
export DBUS_SESSION_BUS_ADDRESS=unix:path=/dev/null/e2e-no-dbus
export THEGN_SKIP_ONBOARDING=1
export MUSE_READY=1
export TERM=xterm-256color
export SHELL="$T/bin/herosh"
export MUSE_SOCKET="$T/muse.sock"
unset THEGN_E2E THEGN_NO_DAEMON GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_COMMON_DIR
unset SSH_AUTH_SOCK GH_TOKEN GITHUB_TOKEN ANTHROPIC_API_KEY OPENAI_API_KEY

clone_args=(clone -q --depth 1)
[[ -n $REV ]] && clone_args+=(--branch "$REV")
git "${clone_args[@]}" "$REPO" "$T/repo" || fail "could not clone $REPO"
# A shallow tag clone is detached; give the session a stable main branch.
git -C "$T/repo" checkout -q -B main || fail "could not create main in the clone"

SESSION_OPEN=0
cleanup_daemon() {
  local attempt=0 output sockets
  while ((attempt < 20)); do
    output=$("$BIN" daemon stop 2>&1) || return 1
    sockets=$(find "$T/run" -type s -print -quit 2>/dev/null) || return 1
    [[ -z $sockets ]] && return 0
    [[ $output == *"no thegn pane daemon is running"* && -z $sockets ]] && return 0
    ((attempt += 1))
    sleep 0.5
  done
  return 1
}

on_exit() {
  local status=$?
  trap - EXIT HUP INT TERM
  if ((SESSION_OPEN)); then
    muse session trace "$SESSION" --out "$OUT/trace-partial" >/dev/null 2>&1 || true
  fi
  if ! muse session close --all >/dev/null 2>&1; then
    printf 'hero: could not close private muse sessions\n' >&2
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

muse session open --name "$SESSION" --size "$SIZE" --cwd "$T/repo" \
  --env "HOME=$T/home" \
  --env "XDG_CONFIG_HOME=$T/cfg" \
  --env "XDG_STATE_HOME=$T/state" \
  --env "XDG_RUNTIME_DIR=$T/run" \
  --env "SHELL=$T/bin/herosh" \
  --env "GIT_CONFIG_GLOBAL=$T/gitconfig" \
  --env GIT_CONFIG_SYSTEM=/dev/null \
  --env DBUS_SESSION_BUS_ADDRESS=unix:path=/dev/null/e2e-no-dbus \
  --env THEGN_SKIP_ONBOARDING=1 \
  --env MUSE_READY=1 \
  --env TERM=xterm-256color \
  -- "$BIN" || fail "muse could not open the thegn session"
SESSION_OPEN=1

total=$(count_steps)
index=0
while IFS=$'\t' read -r kind arg note || [[ -n "${kind:-}${arg:-}${note:-}" ]]; do
  [[ -z ${kind:-} || $kind == \#* ]] && continue
  ((index += 1))
  printf 'hero: step %d/%d %s %s\n' "$index" "$total" "$kind" "${arg:--}"
  case "$kind" in
  wait)
    muse session wait "$SESSION" --visible "$arg" --timeout-ms "${note:-15000}" || fail "wait timed out on: $arg"
    ;;
  key)
    muse session send "$SESSION" --key "$arg" || fail "could not send key: $arg"
    ;;
  text)
    muse session send "$SESSION" --text "$arg" --key enter || fail "could not send text"
    ;;
  pause)
    sleep "$(awk "BEGIN { printf \"%.3f\", $arg / 1000 }")" || fail "pause failed"
    ;;
  snap)
    muse session snap "$SESSION" >"$OUT/$arg.txt" || fail "could not save snapshot: $arg"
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
    muse session trace "$SESSION" --out "$OUT/trace" || fail "could not save the hero trace"
    muse session close --all || fail "could not close the hero session"
    SESSION_OPEN=0
    cleanup_daemon || fail "daemon cleanup did not confirm the endpoint was removed"
    ;;
  *)
    fail "unknown step kind: $kind"
    ;;
  esac
done <"$STEPS"

((SESSION_OPEN == 0)) || fail "steps file must end with cleanup"
printf 'hero: asciinema cast %s\n' "$OUT/trace/output.cast"
printf 'hero: next: just demo-hero-render --input %s --out-dir %s\n' "$OUT/trace/output.cast" "$OUT"
