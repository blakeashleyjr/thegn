#!/usr/bin/env bash
# Regression check for `just check-android`: it skips loudly (exit 0, no cargo) without
# cargo/rustc or without the aarch64-linux-android rust-std, runs the exact three-package
# cargo check when both exist, and propagates a failed check.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
just_bin="$(command -v just)"
bash_bin="$(command -v bash)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

fail() {
  echo "check-android-test: $1" >&2
  exit 1
}

# A PATH holding only just and bash (no cargo, no rustc).
mkdir "$tmp/bare"
ln -s "$just_bin" "$tmp/bare/just"
ln -s "$bash_bin" "$tmp/bare/bash"

# A PATH with stub rustc and cargo. The sysroot is $tmp/sysroot; cargo logs its argv and
# exits with $tmp/cargo-exit (default 0).
mkdir "$tmp/stub" "$tmp/sysroot"
ln -s "$just_bin" "$tmp/stub/just"
ln -s "$bash_bin" "$tmp/stub/bash"
cat >"$tmp/stub/rustc" <<STUB
#!/usr/bin/env bash
[ "\$1 \$2" = "--print sysroot" ] && echo "$tmp/sysroot" && exit 0
exit 97
STUB
cat >"$tmp/stub/cargo" <<STUB
#!/usr/bin/env bash
echo "\$*" >>"$tmp/cargo-args"
code=0
[ -e "$tmp/cargo-exit" ] && code="\$(<"$tmp/cargo-exit")"
exit "\$code"
STUB
chmod +x "$tmp/stub/rustc" "$tmp/stub/cargo"

run() { # PATH-dir -> sets $output and $status
  set +e
  output="$(env -u IN_NIX_SHELL PATH="$1" "$just_bin" --justfile "$ROOT/justfile" check-android 2>&1)"
  status=$?
  set -e
}

# 1. No cargo/rustc on PATH: loud SKIP, exit 0.
run "$tmp/bare"
[[ $status -eq 0 ]] || fail "failed without cargo/rustc: $output"
[[ $output == *"check-android: SKIP"* ]] || fail "no SKIP without cargo/rustc: $output"

# 2. rustc present, target rust-std missing: loud SKIP, cargo never invoked.
run "$tmp/stub"
[[ $status -eq 0 ]] || fail "failed with the target missing: $output"
[[ $output == *"check-android: SKIP aarch64-linux-android"* ]] || fail "no SKIP: $output"
[[ ! -e "$tmp/cargo-args" ]] || fail "cargo ran with the target missing"

# 3. Target present: the exact three-package check runs.
mkdir -p "$tmp/sysroot/lib/rustlib/aarch64-linux-android"
run "$tmp/stub"
[[ $status -eq 0 ]] || fail "failed with the target present: $output"
want="check --target aarch64-linux-android -p thegn-proto -p thegn-term -p thegn-client"
got="$(<"$tmp/cargo-args")"
[[ $got == "$want" ]] || fail "unexpected cargo args: $got"

# 4. A failing cargo check fails the recipe.
echo 3 >"$tmp/cargo-exit"
run "$tmp/stub"
[[ $status -ne 0 ]] || fail "a failed cargo check did not fail the recipe"

echo "check-android-test: ok"
