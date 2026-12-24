#!/usr/bin/env bash
# Refuse lane scratch in the index. `.gitignore` ignores `/.lane/`, but ignore
# rules do not apply to paths that are already tracked or added with `git add -f`
# (THE-4278). Runs from the prek pre-commit/pre-merge-commit hook and from
# `just ratchets` (and so `just lint`), because the fold path runs no git hooks.
set -euo pipefail

# ':(top)' anchors the pathspec at the repo root whatever the cwd is.
tracked="$(git ls-files -- ':(top).lane')"
if [ -n "$tracked" ]; then
  echo "ERROR: lane scratch is tracked under .lane/ (it is local working state, never committed):" >&2
  printf '%s\n' "$tracked" | sed 's/^/  /' >&2
  echo "fix: git rm -r --cached .lane" >&2
  exit 1
fi
