#!/usr/bin/env bash
# Exercise grouped sidebar batch interaction and persistence in a real PTY.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=test/lib/pty.sh disable=SC1091
source "$HERE/lib/pty.sh"

# This fixture owns the complete XDG state and must not inherit another
# executable's THEGN_* policy or backend overlays.
for var in "${!THEGN_@}"; do
  unset "$var"
done
for var in "${!GIT_@}"; do
  unset "$var"
done

TG="${1:-$(cd "$HERE/.." && pwd)/target/debug/thegn}"
TG="$(cd "$(dirname "$TG")" && pwd)/$(basename "$TG")"
[[ -x $TG ]] || {
  echo "not executable: $TG" >&2; exit 1
}
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
ROOT="$TMP/repo"
export TG ROOT
export HOME="$TMP/home"
export XDG_CONFIG_HOME="$TMP/config"
export XDG_STATE_HOME="$TMP/state"
export XDG_RUNTIME_DIR="$TMP/run"
export THEGN_SANDBOX_BACKEND=none
export THEGN_SKIP_ONBOARDING=1
export THEGN_NO_DAEMON=1
export GIT_CONFIG_NOSYSTEM=1
export GIT_CONFIG_GLOBAL=/dev/null
mkdir -p "$ROOT" "$HOME" "$XDG_CONFIG_HOME/thegn" "$XDG_STATE_HOME" "$XDG_RUNTIME_DIR" "$TMP/worktrees"
chmod 700 "$XDG_RUNTIME_DIR"

cat >"$XDG_CONFIG_HOME/thegn/config.toml" <<'TOML'
[ui]
sidebar_batch_group_min = 2
sidebar_group_row_limit = 7
sidebar_external_worktrees = "show"
TOML

git -C "$ROOT" init -q -b main
git -C "$ROOT" config user.email e2e@example.invalid
git -C "$ROOT" config user.name e2e
printf 'fixture\n' >"$ROOT/README.md"
git -C "$ROOT" add README.md
git -C "$ROOT" commit -q -m fixture

add_worktree() {
  local branch="$1"
  git -C "$ROOT" worktree add -q -b "$branch" "$TMP/worktrees/${branch//\//_}" main
}
add_worktree tg/b158-alpha
add_worktree tg/b158-beta
add_worktree tg/b159-alpha
add_worktree tg/b159-beta
for n in {1..5}; do
  add_worktree "loose-$n"
done

echo "thegn sidebar batch PTY test"
python3 "$HERE/pty-sidebar-batches.py" "$TG" "$ROOT"
