#!/usr/bin/env bash
# Self-test for scripts/check-no-lane-scratch.sh (THE-4278).
set -euo pipefail
# Hooks export GIT_DIR/GIT_INDEX_FILE/...; never let them aim the fixture at the real repo.
unset GIT_DIR GIT_INDEX_FILE GIT_WORK_TREE GIT_COMMON_DIR GIT_NAMESPACE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
check="$ROOT/scripts/check-no-lane-scratch.sh"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
git init -q "$tmp/repo"
cd "$tmp/repo"
printf '/.lane/\n' >.gitignore
mkdir .lane sub
echo scratch >.lane/x
bash "$check" >/dev/null # clean index (only untracked, ignored scratch) -> 0
git add .gitignore
bash "$check" >/dev/null # tracked non-lane file -> still 0
git add -f .lane/x
if (cd sub && bash "$check") 2>"$tmp/err"; then # from a subdir: ':(top)' must still see it
  echo "expected a force-added .lane/x to fail" >&2
  exit 1
fi
grep -q '\.lane/x' "$tmp/err" || {
  echo "failure message must name .lane/x" >&2
  exit 1
}
git rm -q --cached .lane/x
bash "$check" >/dev/null # back to clean -> 0
echo "check-no-lane-scratch-test: ok"
