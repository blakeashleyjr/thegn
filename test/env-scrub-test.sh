#!/usr/bin/env bash
# Regression coverage for the harness env scrub (THE-3774): the child a harness
# starts must not see the caller's THEGN_*, git or credential variables, also
# under a bash that has no `compgen` builtin, and a scrub that cannot enumerate
# the environment must stop the harness instead of running unscrubbed.
#
# Drives the real test/gui/remote-view-fixture.sh and
# test/native-client-demo/serve-demo.sh with stub binaries: the stub `thegn`
# records its environment on `serve` and exits, so each harness fails right
# after the scrub and nothing real is started.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TMP="$(mktemp -d /tmp/tg-env-scrub-test-XXXXXX)"
cleanup() { rm -rf "$TMP" 2>/dev/null || true; }
trap cleanup EXIT

fail() {
  echo "env-scrub-test: $*" >&2
  exit 1
}

mkdir -p "$TMP/bin" "$TMP/run"
cat >"$TMP/bin/thegn" <<'STUB'
#!/usr/bin/env bash
if [ "${1:-}" = serve ]; then env >"$SCRUBTEST_DUMP"; fi
exit 1
STUB
printf '#!/usr/bin/env bash\nexit 1\n' >"$TMP/bin/thegn-gui"
# The demo's readiness loop probes loopback. A stub curl that always fails keeps
# the test from contacting a real listener on the default port before the stub
# daemon has exited.
printf '#!/usr/bin/env bash\nexit 1\n' >"$TMP/bin/curl"
chmod +x "$TMP/bin/thegn" "$TMP/bin/thegn-gui" "$TMP/bin/curl"
# The nix dev shell's bash is built without programmable completion. BASH_ENV
# is read by every non-interactive bash, so this removes the builtin from the
# harness under test the same way.
printf 'enable -n compgen\n' >"$TMP/no-compgen.sh"
BASH_ENV="$TMP/no-compgen.sh" bash -c 'compgen -e' >/dev/null 2>&1 &&
  fail "could not disable compgen for the reproduction"

# The harnesses call tools from the caller's PATH (the nix dev shell supplies
# git, python3 and awk), so pass it explicitly instead of inheriting it with
# the rest of the environment.
base_path="${PATH:-/usr/bin:/bin}"

# run_harness <name> <extra env assignment>... -- <script> [args]: run a
# harness under env -i with only the sentinels and PATH explicitly supplied, so
# caller knobs (THEGN_GUI_PACKAGE_ROOT, KEEP_*, credentials) cannot change its
# behavior or leave state behind; leaves its output in $TMP/<name>.out, the
# child's environment in $TMP/<name>.env and its exit status in
# $TMP/<name>.status. The harness itself is expected to fail on a successful
# scrub (its stub daemon never comes up).
run_harness() {
  local name="$1"
  shift
  local extra=()
  while [ "$1" != -- ]; do
    extra+=("$1")
    shift
  done
  shift
  rm -f "$TMP/$name.env" "$TMP/$name.status"
  local status=0
  env -i \
    PATH="$TMP/bin:$base_path" \
    SCRUBTEST_DUMP="$TMP/$name.env" \
    SCRUBTEST_CONTROL=kept \
    SCRUBTEST_MULTILINE=$'first\nTHEGN_NOT_A_NAME=x' \
    XDG_RUNTIME_DIR="$TMP/run" \
    THEGN_SCRUB_SENTINEL=leak \
    THEGN_SESSION=leak \
    GIT_DIR=/nonexistent/leak \
    GIT_CONFIG_COUNT=0 \
    "${extra[@]}" \
    bash "$@" >"$TMP/$name.out" 2>&1 || status=$?
  printf '%s\n' "$status" >"$TMP/$name.status"
}

expect_child_env() {
  local name="$1"
  [ -s "$TMP/$name.env" ] || {
    cat "$TMP/$name.out" >&2
    fail "$name: the harness never started its child"
  }
  grep -q '^SCRUBTEST_CONTROL=kept$' "$TMP/$name.env" ||
    fail "$name: the control variable did not reach the child"
  grep -q '^THEGN_NOT_A_NAME=x$' "$TMP/$name.env" ||
    fail "$name: a multi-line value was damaged by the scrub"
}

expect_absent() {
  local name="$1" var
  shift
  for var in "$@"; do
    if grep -q "^$var=" "$TMP/$name.env"; then
      cat "$TMP/$name.out" >&2
      fail "$name: $var leaked into the harness child"
    fi
  done
}

fixture_env=(
  THEGN_BIN="$TMP/bin/thegn" THEGN_GUI_BIN="$TMP/bin/thegn-gui"
  AWS_SCRUB_SENTINEL=leak GITHUB_SCRUB_SENTINEL=leak KUBECONFIG=/nonexistent/leak
  SCRUBTEST_API_KEY=leak SCRUBTEST_TOKEN=leak SCRUBTEST_PASSWORD=leak
)
fixture_gone=(
  THEGN_SCRUB_SENTINEL THEGN_SESSION THEGN_BIN THEGN_GUI_BIN GIT_DIR GIT_CONFIG_COUNT
  AWS_SCRUB_SENTINEL GITHUB_SCRUB_SENTINEL KUBECONFIG
  SCRUBTEST_API_KEY SCRUBTEST_TOKEN SCRUBTEST_PASSWORD
)
demo_env=(DEMO_THEGN_BIN="$TMP/bin/thegn")
demo_gone=(THEGN_SCRUB_SENTINEL THEGN_SESSION GIT_DIR GIT_CONFIG_COUNT)

for shell in with-compgen no-compgen; do
  bash_env=()
  [ "$shell" = no-compgen ] && bash_env=(BASH_ENV="$TMP/no-compgen.sh")

  run_harness "fixture-$shell" "${fixture_env[@]}" ${bash_env[@]+"${bash_env[@]}"} -- \
    "$HERE/test/gui/remote-view-fixture.sh" "$TMP/out-$shell"
  expect_child_env "fixture-$shell"
  expect_absent "fixture-$shell" "${fixture_gone[@]}"

  run_harness "demo-$shell" "${demo_env[@]}" ${bash_env[@]+"${bash_env[@]}"} -- \
    "$HERE/test/native-client-demo/serve-demo.sh" "$TMP"
  expect_child_env "demo-$shell"
  expect_absent "demo-$shell" "${demo_gone[@]}"
  # The demo deliberately keeps git variables outside its listed set.
  grep -q '^GIT_CONFIG_NOSYSTEM=1$' "$TMP/demo-$shell.env" ||
    fail "demo-$shell: GIT_CONFIG_NOSYSTEM was not set for the child"
done

# Enumeration failure is fatal: with an awk that fails, neither harness may
# reach its child.
mkdir -p "$TMP/broken"
printf '#!/bin/sh\nexit 1\n' >"$TMP/broken/awk"
chmod +x "$TMP/broken/awk"
run_harness fixture-broken "${fixture_env[@]}" PATH="$TMP/broken:$TMP/bin:$base_path" -- \
  "$HERE/test/gui/remote-view-fixture.sh" "$TMP/out-broken"
run_harness demo-broken "${demo_env[@]}" PATH="$TMP/broken:$TMP/bin:$base_path" -- \
  "$HERE/test/native-client-demo/serve-demo.sh" "$TMP"
for name in fixture-broken demo-broken; do
  status="$(cat "$TMP/$name.status")"
  if [ "$status" = 0 ]; then
    cat "$TMP/$name.out" >&2
    fail "$name: a failed scrub exited 0"
  fi
  [ ! -e "$TMP/$name.env" ] || fail "$name: the harness ran on after a failed scrub"
  # The fixture tees its output through a process substitution that can
  # outlive the script by a moment; give the message time to land.
  reported=0
  for _ in $(seq 1 50); do
    if grep -q 'env-scrub: cannot enumerate the environment' "$TMP/$name.out"; then
      reported=1
      break
    fi
    sleep 0.1
  done
  [ "$reported" = 1 ] || {
    cat "$TMP/$name.out" >&2
    fail "$name: a failed scrub was not reported"
  }
done

# No harness goes back to the builtin that is missing in the dev shell.
if grep -n 'compgen' "$HERE/test/gui/"*.sh "$HERE/test/native-client-demo/"*.sh "$HERE/test/lib/env_scrub.sh" | grep -v '^[^:]*:[0-9]*:[[:space:]]*#'; then
  fail "harness scripts must enumerate through test/lib/env_scrub.sh, not compgen"
fi

echo "env-scrub-test: ok"
