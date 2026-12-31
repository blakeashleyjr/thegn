#!/usr/bin/env bash
# test/justfile-bin-test.sh — the justfile's `bin` follows CARGO_TARGET_DIR,
# and its smoke recipe runs the selected binary (THE-3101). Builds nothing.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

fail() {
  echo "justfile-bin-test: FAIL: $*" >&2
  exit 1
}

# Fixture Git commands must never inherit the caller's repository/index
# selectors or config/hooks. The production probe is exercised with those
# selectors deliberately set later.
git_fixture() {
  local name
  local -a config_env=()
  for name in "${!GIT_CONFIG_@}"; do
    config_env+=(-u "$name")
  done
  env -u GIT_DIR -u GIT_WORK_TREE -u GIT_INDEX_FILE -u GIT_COMMON_DIR \
    -u GIT_NAMESPACE -u GIT_OBJECT_DIRECTORY -u GIT_ALTERNATE_OBJECT_DIRECTORIES \
    -u GIT_CONFIG_PARAMETERS "${config_env[@]}" \
    GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null \
    GIT_TEMPLATE_DIR=/dev/null git -c core.hooksPath=/dev/null "$@"
}

caller_head_before="$(git_fixture -C "$ROOT" rev-parse HEAD)"
caller_index="$(git_fixture -C "$ROOT" rev-parse --git-path index)"
if [[ $caller_index != /* ]]; then
  caller_index="$ROOT/$caller_index"
fi
caller_index_before="$(sha256sum "$caller_index" | cut -d ' ' -f 1)"

evaluate_bin() {
  (cd "$ROOT" && just --evaluate bin)
}

# `..` after a symlink is significant to Cargo's filesystem resolution. The
# just expression must retain it rather than lexically normalizing the path.
expected_root="$(cd -P "$ROOT" && pwd -P)"
got="$(env -u CARGO_TARGET_DIR bash -c "cd '$ROOT' && just --evaluate bin")"
[[ $got == "$expected_root/target/debug/thegn" ]] || fail "unset CARGO_TARGET_DIR: bin=$got"
got="$(CARGO_TARGET_DIR='' evaluate_bin)"
[[ $got == "$expected_root/target/debug/thegn" ]] || fail "empty CARGO_TARGET_DIR: bin=$got"
got="$(CARGO_TARGET_DIR="$TMP/ctd" evaluate_bin)"
[[ $got == "$TMP/ctd/debug/thegn" ]] || fail "absolute CARGO_TARGET_DIR: bin=$got"
got="$(cd "$ROOT/test" && CARGO_TARGET_DIR=rel-target just --evaluate bin)"
[[ $got == "$expected_root/rel-target/debug/thegn" ]] || fail "relative CARGO_TARGET_DIR: bin=$got"
got="$(CARGO_TARGET_DIR='cache-link/../out' evaluate_bin)"
[[ $got == "$expected_root/cache-link/../out/debug/thegn" ]] || fail "parent path was normalized: bin=$got"

# Run the actual smoke recipe in a disposable checkout. The cargo stub puts a
# marked executable under a target path with spaces; stale default-target and
# recipe-entrypoint stubs make selecting either wrong path observable.
fixture="$TMP/recipe fixture"
mkdir -p "$fixture/test" "$fixture/bin" "$fixture/target/debug"
cp "$ROOT/justfile" "$fixture/justfile"
git_fixture -C "$fixture" init -q -b main
git_fixture -C "$fixture" -c user.name=fixture -c user.email=fixture@example.invalid \
  commit -q --allow-empty -m fixture
fixture_sha="$(git_fixture -C "$fixture" rev-parse --short=12 HEAD)"
cat >"$fixture/bin/cargo" <<'CARGO_STUB'
#!/usr/bin/env bash
set -euo pipefail
if [[ $1 == build ]]; then
  mkdir -p "$CARGO_TARGET_DIR/debug"
  cat >"$CARGO_TARGET_DIR/debug/thegn" <<'THEGN_STUB'
#!/usr/bin/env bash
printf '%s\n' "$0" >>"$THEGN_TRACE"
if [[ $1 == api && $2 == coverage ]]; then
  printf 'revision: %s (build recipe-fixture)\nschema_version: 1\n' "$THEGN_REVISION"
fi
THEGN_STUB
  chmod +x "$CARGO_TARGET_DIR/debug/thegn"
fi
CARGO_STUB
chmod +x "$fixture/bin/cargo"
cat >"$fixture/target/debug/thegn" <<'STALE_STUB'
#!/usr/bin/env bash
printf 'stale\n' >>"$THEGN_TRACE"
STALE_STUB
chmod +x "$fixture/target/debug/thegn"
for script in install-plan.sh check-glibc-floor-test.sh make-app.sh dev-tui-plan.sh instance-lifecycle.sh; do
  printf '#!/usr/bin/env bash\nexit 0\n' >"$fixture/test/$script"
done
for script in smoke.sh pty-smoke.sh; do
  cat >"$fixture/test/$script" <<'ENTRYPOINT_STUB'
#!/usr/bin/env bash
set -euo pipefail
"$1" api coverage >/dev/null
ENTRYPOINT_STUB
done
chmod +x "$fixture/test/"*.sh
trace="$TMP/recipe-trace"
(cd "$fixture" && env CARGO_TARGET_DIR="$fixture/selected target's build" \
  THEGN_TRACE="$trace" THEGN_REVISION="$fixture_sha" \
  PATH="$fixture/bin:$PATH" just smoke) || fail "smoke recipe failed in fixture"
[[ $(wc -l <"$trace") -eq 2 ]] || fail "both smoke entry points did not invoke one selected binary: $(cat "$trace")"
while IFS= read -r invoked; do
  [[ $invoked == "$fixture/selected target's build/debug/thegn" ]] || fail "smoke invoked unexpected binary: $invoked"
done <"$trace"
if grep -q '^stale$' "$trace"; then
  fail "smoke recipe invoked the stale default-target binary"
fi

# Freshness verdicts use only the fixture checkout's own Git metadata.
# shellcheck source=test/lib/binary_freshness.sh disable=SC1091
source "$ROOT/test/lib/binary_freshness.sh"
repo="$TMP/revision repo"
mkdir -p "$repo"
git_fixture -C "$repo" init -q -b main
git_fixture -C "$repo" -c user.name=fixture -c user.email=fixture@example.invalid \
  commit -q --allow-empty -m old
old_sha="$(git_fixture -C "$repo" rev-parse --short HEAD)"
git_fixture -C "$repo" -c user.name=fixture -c user.email=fixture@example.invalid \
  commit -q --allow-empty -m new
head_sha="$(git_fixture -C "$repo" rev-parse --short=12 HEAD)"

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

rc=0
thegn_binary_freshness "$(stub nosha "unavailable (build 1)")" "$repo" 2>"$TMP/nosha.err" || rc=$?
[[ $rc -eq 2 ]] || fail "recognized SHA-less binary: rc=$rc"

old_format="$TMP/old-format"
# shellcheck disable=SC2016 # $1/$2 belong to the stub, not this shell.
printf '#!/bin/sh\n[ "$1 $2" = "api coverage" ] && printf "schema_version: 1\\n"\n' >"$old_format"
chmod +x "$old_format"
rc=0
thegn_binary_freshness "$old_format" "$repo" 2>"$TMP/old-format.err" || rc=$?
[[ $rc -eq 3 ]] || fail "old-format binary was not refused: rc=$rc"
grep -q 'could not read a recognized revision' "$TMP/old-format.err" || fail "old-format diagnostic missing"

default_target="$TMP/direct smoke target"
mkdir -p "$default_target/debug"
cp "$old_format" "$default_target/debug/thegn"
rc=0
CARGO_TARGET_DIR="$default_target" "$ROOT/test/smoke.sh" >"$TMP/direct-smoke.out" 2>&1 || rc=$?
[[ $rc -eq 1 ]] || fail "direct smoke did not probe CARGO_TARGET_DIR: rc=$rc"
grep -Fq "$default_target/debug/thegn" "$TMP/direct-smoke.out" || fail "direct smoke ignored CARGO_TARGET_DIR: $(cat "$TMP/direct-smoke.out")"

relative_target_fixture="$TMP/relative target"
mkdir -p "$relative_target_fixture/real-parent/deep" "$relative_target_fixture/real-parent/out/debug"
ln -s "$relative_target_fixture/real-parent/deep" "$relative_target_fixture/cache-link"
cp "$old_format" "$relative_target_fixture/real-parent/out/debug/thegn"
rc=0
(cd "$relative_target_fixture" && CARGO_TARGET_DIR='cache-link/../out' \
  "$ROOT/test/smoke.sh") >"$TMP/relative-smoke.out" 2>&1 || rc=$?
[[ $rc -eq 1 ]] || fail "direct smoke did not preserve physical .. resolution: rc=$rc"
grep -Fq "$relative_target_fixture/real-parent/out/debug/thegn" "$TMP/relative-smoke.out" ||
  fail "direct smoke resolved symlink/.. lexically: $(cat "$TMP/relative-smoke.out")"

failed_probe="$TMP/failed-probe"
printf '#!/bin/sh\nexit 70\n' >"$failed_probe"
chmod +x "$failed_probe"
rc=0
thegn_binary_freshness "$failed_probe" "$repo" 2>"$TMP/failed-probe.err" || rc=$?
[[ $rc -eq 3 ]] || fail "failed metadata command was not refused: rc=$rc"

# Inherited hook selectors must not redirect either production Git probe. Keep
# snapshots of the caller and hook fixture to verify neither index nor refs move.
hook_repo="$TMP/hook-repo"
mkdir -p "$hook_repo"
git_fixture -C "$hook_repo" init -q -b hook
git_fixture -C "$hook_repo" -c user.name=fixture -c user.email=fixture@example.invalid \
  commit -q --allow-empty -m hook
repo_head_before="$(git_fixture -C "$repo" rev-parse HEAD)"
hook_head_before="$(git_fixture -C "$hook_repo" rev-parse HEAD)"
repo_index_before="$(sha256sum "$repo/.git/index" | cut -d ' ' -f 1)"
hook_index_before="$(sha256sum "$hook_repo/.git/index" | cut -d ' ' -f 1)"
rc=0
# A subshell, not env(1): env cannot run a shell function.
(
  export GIT_DIR="$hook_repo/.git" GIT_WORK_TREE="$hook_repo" \
    GIT_INDEX_FILE="$hook_repo/.git/index" GIT_COMMON_DIR="$hook_repo/.git" \
    GIT_NAMESPACE=hook GIT_OBJECT_DIRECTORY="$hook_repo/.git/objects" \
    GIT_ALTERNATE_OBJECT_DIRECTORIES="$repo/.git/objects"
  thegn_binary_freshness "$fresh_repo_bin" "$repo"
) 2>"$TMP/hook-env.err" || rc=$?
[[ $rc -eq 0 ]] || fail "hook Git environment made fresh binary stale: rc=$rc $(cat "$TMP/hook-env.err")"
[[ $(git_fixture -C "$ROOT" rev-parse HEAD) == "$caller_head_before" ]] || fail "probe changed caller HEAD"
[[ $(sha256sum "$caller_index" | cut -d ' ' -f 1) == "$caller_index_before" ]] || fail "probe changed caller index"
[[ $(git_fixture -C "$repo" rev-parse HEAD) == "$repo_head_before" ]] || fail "probe changed fixture HEAD"
[[ $(git_fixture -C "$hook_repo" rev-parse HEAD) == "$hook_head_before" ]] || fail "probe changed hook HEAD"
[[ $(sha256sum "$repo/.git/index" | cut -d ' ' -f 1) == "$repo_index_before" ]] || fail "probe changed fixture index"
[[ $(sha256sum "$hook_repo/.git/index" | cut -d ' ' -f 1) == "$hook_index_before" ]] || fail "probe changed hook index"

# smoke.sh refuses stale binaries before entering its long CLI suite.
stale_repo_bin="$(stub smoke-stale "0000000 (build 1)")"
rc=0
"$ROOT/test/smoke.sh" "$stale_repo_bin" >"$TMP/smoke.out" 2>&1 || rc=$?
[[ $rc -eq 1 ]] || fail "smoke accepted a stale binary: rc=$rc $(cat "$TMP/smoke.out")"
grep -Fq "smoke: refusing a stale binary" "$TMP/smoke.out" || fail "smoke message: $(cat "$TMP/smoke.out")"
for probe in "$old_format" "$failed_probe"; do
  rc=0
  "$ROOT/test/smoke.sh" "$probe" >"$TMP/smoke-probe.out" 2>&1 || rc=$?
  [[ $rc -eq 1 ]] || fail "smoke accepted an unreadable revision probe: $probe (rc=$rc)"
  grep -Fq "could not read a recognized revision" "$TMP/smoke-probe.out" ||
    fail "smoke omitted unreadable revision diagnostic: $(cat "$TMP/smoke-probe.out")"
done

# THE-4309: gate recipes reuse the workspace test build (no `-p` feature
# re-resolve), and every nextest filter is guarded against matching nothing.
for recipe in ratchets-all contract-ratchets sandbox-e2e-db; do
  body="$(cd "$ROOT" && just --show "$recipe")"
  runs=0
  while IFS= read -r line; do
    [[ $line == *"cargo nextest"* || $line == *"cargo test"* ]] || continue
    runs=$((runs + 1))
    [[ $line == *" -p "* ]] && fail "$recipe uses -p: $line"
    [[ $line == *"--workspace"* ]] || fail "$recipe nextest line lacks --workspace: $line"
    [[ $line == *"--no-tests=fail"* ]] || fail "$recipe nextest line lacks --no-tests=fail: $line"
  done <<<"$body"
  [[ $runs -gt 0 ]] || fail "$recipe runs no tests"
done
# The surface-gap ratchet lives in thegn-proto; any other package selects nothing.
(cd "$ROOT" && just --show contract-ratchets) |
  grep -Fq 'package(thegn-proto) & test(ratchet_pins_surface_gaps)' ||
  fail "contract-ratchets must select ratchet_pins_surface_gaps from thegn-proto"
n="$(cd "$ROOT" && just --show ratchets-all | grep -c 'cargo nextest run' || true)"
[[ $n -eq 1 ]] || fail "ratchets-all must run exactly one nextest invocation (got $n)"
ci_header="$(cd "$ROOT" && just --show ci | grep -m1 '^ci:')"
[[ $ci_header == *sandbox-e2e-db* ]] && fail "ci still depends on sandbox-e2e-db"

# THE-5463: Iroh ships, but the default-feature `just test` never runs its tests.
# Both gates must call the one recipe that does, as an unconditional step.
for recipe in release-gate check-features; do
  body="$(cd "$ROOT" && just --show "$recipe")"
  grep -Eq '^    just test-iroh$' <<<"$body" ||
    fail "$recipe no longer calls test-iroh; the Iroh process and control tests would not run"
done
iroh_body="$(cd "$ROOT" && just --show test-iroh)"
for selected in 'test(control::iroh::tests::)' 'control::tests::' \
  '--test serve_iroh_relay_process' '--test pair_direct_qr_process' '--test remote_tui_outage_process'; do
  grep -Fq -- "$selected" <<<"$iroh_body" || fail "test-iroh no longer selects $selected"
done

echo "justfile-bin-test: PASS"
