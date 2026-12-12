#!/usr/bin/env bash
# test/justfile-bin-test.sh — the justfile's `bin` follows CARGO_TARGET_DIR the
# way `cargo build` does, and smoke refuses a binary from another commit
# (THE-3101). Needs `just` and git; builds nothing.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

fail() {
  echo "justfile-bin-test: FAIL: $*" >&2
  exit 1
}

evaluate_bin() {
  (cd "$ROOT" && just --evaluate bin)
}

# 1. `bin` resolves where cargo puts the binary.
got="$(env -u CARGO_TARGET_DIR bash -c "cd '$ROOT' && just --evaluate bin")"
[[ $got == "$ROOT/target/debug/thegn" ]] || fail "unset CARGO_TARGET_DIR: bin=$got"
got="$(CARGO_TARGET_DIR='' evaluate_bin)"
[[ $got == "$ROOT/target/debug/thegn" ]] || fail "empty CARGO_TARGET_DIR: bin=$got"
got="$(CARGO_TARGET_DIR="$TMP/ctd" evaluate_bin)"
[[ $got == "$TMP/ctd/debug/thegn" ]] || fail "absolute CARGO_TARGET_DIR: bin=$got"
# Relative, as cargo reads it: against the justfile directory recipes run in,
# even when just is invoked from a subdirectory.
got="$(cd "$ROOT/test" && CARGO_TARGET_DIR=rel-target just --evaluate bin)"
[[ $got == "$ROOT/rel-target/debug/thegn" ]] || fail "relative CARGO_TARGET_DIR: bin=$got"

# 2. The recipes that build and then run the binary run the one they built.
plan="$(cd "$ROOT" && CARGO_TARGET_DIR="$TMP/ctd" just --dry-run smoke 2>&1)"
grep -Fq "cargo build --workspace" <<<"$plan" || fail "smoke no longer builds first: $plan"
grep -Fq "./test/smoke.sh \"$TMP/ctd/debug/thegn\"" <<<"$plan" || fail "smoke runs another binary: $plan"
grep -Fq "./test/pty-smoke.sh \"$TMP/ctd/debug/thegn\"" <<<"$plan" || fail "pty-smoke runs another binary: $plan"
if grep -Eq '(^|[ "])(\./)?target/debug/thegn' <<<"$plan"; then
  fail "smoke still names ./target/debug/thegn: $plan"
fi
plan="$(cd "$ROOT" && CARGO_TARGET_DIR="$TMP/ctd" just --dry-run test-remote-parity-selftest 2>&1)"
grep -Fq "cargo build --workspace" <<<"$plan" || fail "remote-parity self-test does not build first: $plan"
grep -Fq "THEGN_BIN=\"$TMP/ctd/debug/thegn\" test/remote-parity.sh --self-test" <<<"$plan" ||
  fail "remote-parity self-test does not name the built binary: $plan"

# 3. The freshness probe smoke runs before any check: a binary built from
# another commit is refused, the HEAD build passes, a sha-less build is let
# through with a note.
# shellcheck source=test/lib/binary_freshness.sh disable=SC1091
source "$ROOT/test/lib/binary_freshness.sh"
repo="$TMP/repo"
git init -q -b main "$repo"
gitc() { git -C "$repo" -c user.name=t -c user.email=t@t -c commit.gpgsign=false "$@"; }
gitc commit -q --allow-empty -m old
old_sha="$(git -C "$repo" rev-parse --short HEAD)"
gitc commit -q --allow-empty -m new
head_sha="$(git -C "$repo" rev-parse --short=12 HEAD)"

stub() {
  local path="$TMP/$1" revision="$2"
  # shellcheck disable=SC2016 # $1/$2 belong to the stub, not this shell.
  printf '#!/bin/sh\n[ "$1 $2" = "api coverage" ] || exit 64\nprintf "revision: %%s\\nschema_version: 1\\n" "%s"\n' \
    "$revision" >"$path"
  chmod +x "$path"
  printf '%s\n' "$path"
}

rc=0
thegn_binary_freshness "$(stub stale "$old_sha (build 1)")" "$repo" 2>"$TMP/stale.err" || rc=$?
[[ $rc -eq 1 ]] || fail "stale binary: rc=$rc"
grep -Fq "was built from $old_sha" "$TMP/stale.err" || fail "stale binary message: $(cat "$TMP/stale.err")"

rc=0
fresh_repo_bin="$(stub fresh "$head_sha (build 1)")"
thegn_binary_freshness "$fresh_repo_bin" "$repo" 2>"$TMP/fresh.err" || rc=$?
[[ $rc -eq 0 ]] || fail "HEAD binary refused: rc=$rc $(cat "$TMP/fresh.err")"

# Git hooks export these variables for their own checkout. They must not make
# the probe inspect the hook's repository instead of the requested repo.
hook_repo="$TMP/hook-repo"
git init -q -b hook "$hook_repo"
git -C "$hook_repo" -c user.name=t -c user.email=t@t -c commit.gpgsign=false \
  commit -q --allow-empty -m hook
rc=0
GIT_DIR="$hook_repo/.git" GIT_WORK_TREE="$hook_repo" \
  GIT_INDEX_FILE="$hook_repo/.git/index" \
  thegn_binary_freshness "$fresh_repo_bin" "$repo" 2>"$TMP/hook-env.err" || rc=$?
[[ $rc -eq 0 ]] || fail "hook Git environment made fresh binary stale: rc=$rc $(cat "$TMP/hook-env.err")"

rc=0
thegn_binary_freshness "$(stub nosha "build 1")" "$repo" 2>"$TMP/nosha.err" || rc=$?
[[ $rc -eq 2 ]] || fail "sha-less binary: rc=$rc"

# smoke.sh itself refuses the stale binary before running any check.
stale_repo_bin="$(stub smoke-stale "0000000 (build 1)")"
rc=0
"$ROOT/test/smoke.sh" "$stale_repo_bin" >"$TMP/smoke.out" 2>&1 || rc=$?
[[ $rc -eq 1 ]] || fail "smoke accepted a stale binary: rc=$rc $(cat "$TMP/smoke.out")"
grep -Fq "smoke: refusing a stale binary" "$TMP/smoke.out" || fail "smoke message: $(cat "$TMP/smoke.out")"

echo "justfile-bin-test: PASS"
