# thegn — dev & build tasks. Run `just` to list, `just <recipe>` to run.
# Recipes assume the dev shell (`nix develop`) or the deps on PATH.

# The native compositor host (crate `thegn-host`); the shipped `thegn`.
# Follows CARGO_TARGET_DIR the way `cargo build` does (THE-3101): a hardcoded
# `target/debug/thegn` let `just smoke` build into one place and test a stale
# binary left in the other. Joining to the justfile directory preserves `..`
# and symlink traversal the same way Cargo resolves a relative target dir.
target_dir := env("CARGO_TARGET_DIR", "")
bin := join(justfile_directory(), if target_dir == "" { "target" } else { target_dir }, "debug", "thegn")

# THE-4212: opt-in gate cost measurement. THEGN_GATE_TIMINGS=1 makes `lint`
# pass cargo's timings flag to clippy and makes `test` run nextest under the
# `gate` profile (JUnit at <target>/nextest/gate/junit.xml) with cargo timings
# (<target>/cargo-timings/cargo-timing.html, plus a timestamped copy per run).
# Unset or any other value: the gate is exactly what it was before.
gate_timings := env("THEGN_GATE_TIMINGS", "")
_gate_cargo_timings := if gate_timings == "1" { "--timings" } else { "" }
_gate_nextest_args := if gate_timings == "1" { "--profile gate --timings" } else { "" }
_gate_target := if target_dir == "" { "target" } else { target_dir }

# Detach a long-running GUI process from this shell, portably. `setsid` is
# util-linux and absent on macOS; `nohup … &` is the POSIX equivalent that
# survives the shell exiting. Kept to ONE line: recipes splice it into a
# backslash-continued command list, where a multi-line function body would break
# the continuation. POSIX `sh` only (just's default shell) — no `disown`, which
# is a bash/zsh builtin and unnecessary in a non-interactive shell anyway.
_detach := '_detach() { if command -v setsid >/dev/null 2>&1; then setsid -f "$@"; else nohup "$@" >/dev/null 2>&1 & fi; };'

# Hermetic-environment preamble for the e2e recipes: redirect HOME, the XDG dirs,
# and git config into a throwaway temp dir (cleaned on exit) so the suite can
# neither read the developer's real config/gitconfig nor leak test state into
# the daily DB. Specs further isolate XDG_STATE_HOME per case via case_tmp_env.
# Failure artifacts (muse's test-results/) are written OUTSIDE the temp dir, to
# `e2e-results/` in the repo, so they survive the cleanup and CI can upload them.
_e2e_env := '''
set -euo pipefail
_tmp="$(mktemp -d)"
# The cleanup must never decide the verdict: a root-owned leftover under the
# temp HOME (podman overlay dirs have done this on CI) would otherwise turn a
# 60/60 green suite into a red gate with an `rm: Permission denied` as the
# only message.
trap 'rm -rf "$_tmp" 2>/dev/null || true' EXIT
export HOME="$_tmp/home" XDG_CONFIG_HOME="$_tmp/config" XDG_STATE_HOME="$_tmp/state"
export GIT_CONFIG_GLOBAL="$_tmp/gitconfig" GIT_CONFIG_SYSTEM=/dev/null
# Determinism freeze (crates/thegn-host/src/e2e_freeze.rs): pins stats, the
# clock, the version wordmark, the activity FSM and the media badge, so text
# and pixel snapshots are byte-stable across runs and machines.
export THEGN_E2E=1
# Panes run a plain `sh` with a fixed `$ ` prompt: the developer's $SHELL and
# prompt (user@host, cwd — also mirrored into the pane title and the sidebar
# row label) would make every pane-bearing snapshot machine-specific. A wrapper
# rather than $ENV because thegn's curated pane env doesn't carry ENV/PS1.
mkdir -p "$_tmp/bin"
printf '#!/bin/sh\nexport PS1="$ " PROMPT_COMMAND= ENV=/dev/null\nexec /bin/sh -i\n' > "$_tmp/bin/e2esh"
chmod +x "$_tmp/bin/e2esh"
export SHELL="$_tmp/bin/e2esh"
# Cut the session D-Bus: otherwise the developer's live media player leaks
# into the statusbar/masthead media badge, flapping the text the specs match.
export DBUS_SESSION_BUS_ADDRESS="unix:path=/dev/null/e2e-no-dbus"
# In-process panes: muse kills compositors without a quit path — daemon-backed
# panes would detach into never-reaped sessions (a leaked daemon + shell per
# case), and the async "persist" chip would flake the statusbar.
# The runtime dir is isolated for the same reason smoke isolates it: the
# daemon socket path prefers $XDG_RUNTIME_DIR.
# Safe override (b175): there is no daemon and the backend is `none` (below), so no sandbox is launched whose masks would follow this dir. If a spec ever enables a sandbox backend, drop this override.
export THEGN_NO_DAEMON=1 XDG_RUNTIME_DIR="$_tmp/run"
# Start in the normal UI, not the first-run onboarding wizard / keymap picker —
# those modals would swallow the specs' driven keystrokes (fresh per-case DB).
export THEGN_SKIP_ONBOARDING=1
mkdir -p "$HOME" "$XDG_CONFIG_HOME/thegn" "$XDG_STATE_HOME" "$XDG_RUNTIME_DIR"
printf '[user]\nname = e2e\nemail = e2e@example.invalid\n' > "$_tmp/gitconfig"
# Run panes on the host (no container): this suite exercises thegn's UI, not the
# sandbox runtime (that is sandbox-e2e-*). A container backend would also fail
# to reach the cut session bus and log a pane-crash ERROR the guard rejects.
# Media is off (THEGN_E2E forces it too): the player watcher reaches the
# session bus / playerctl even with DBUS_SESSION_BUS_ADDRESS cut.
printf '[sandbox]\nbackend = "none"\n[media]\nenabled = false\n' > "$XDG_CONFIG_HOME/thegn/config.toml"
# The same env-level override 30-lsp.yaml documents for its XDG_CONFIG_HOME
# bypass, so a spec that re-points config cannot silently re-enable podman.
export THEGN_SANDBOX_BACKEND=none
export E2E_RESULTS="$(pwd)/e2e-results"
rm -rf "$E2E_RESULTS"
'''

# Snapshot-diff arguments for the e2e recipes (interpolate after `_e2e_env`: it
# needs `$_tmp`). Baselines are committed for Linux only. On darwin, record
# throwaway baselines into the temp dir so nothing is ever diffed (semantic
# asserts and the log guard still run); elsewhere a missing baseline is a failure.
_e2e_snap := '''
if [ "$(uname -s)" = Darwin ]; then
    echo "e2e: no darwin baselines yet — snapshot diffs skipped; semantic asserts and the log guard still run" >&2
    E2E_SNAP_ARGS=(--update-snapshots --snapshots-dir "$_tmp/snapshots")
else
    E2E_SNAP_ARGS=(--ci --snapshots-dir test/muse/snapshots)
fi
'''

# Resolve the binary once for every Muse recipe. By default, build and use the
# active Cargo target directory; a native gate can pass an existing binary with
# THEGN_E2E_BINARY and avoid a second build.
_e2e_binary := '''
set -e
if [ -n "${THEGN_E2E_BINARY:-}" ]; then
    E2E_BINARY="$THEGN_E2E_BINARY"
else
    just build
    E2E_BINARY="${CARGO_TARGET_DIR:-target}/debug/thegn"
fi
case "$E2E_BINARY" in
    /*) ;;
    *) E2E_BINARY="$(pwd)/$E2E_BINARY" ;;
esac
[ "$(basename "$E2E_BINARY")" = thegn ] || {
    echo "Muse binary must be named thegn: $E2E_BINARY" >&2
    exit 2
}
[ -f "$E2E_BINARY" ] && [ -x "$E2E_BINARY" ] || {
    echo "Muse binary is not a regular executable: $E2E_BINARY" >&2
    exit 2
}
E2E_BINARY="$(cd "$(dirname "$E2E_BINARY")" && pwd -P)/$(basename "$E2E_BINARY")"
E2E_BIN_DIR="$(dirname "$E2E_BINARY")"
'''

# Show available recipes (default).
default:
    @just --list

# --- build / package ------------------------------------------------------

# Debug build (the whole cargo workspace: core, svc, host).
build:
    cargo build --workspace

# Fast inner-loop check: typecheck + clippy on lib/bin code only (no test/bench
# targets, no tests, no coverage). Pass a crate to scope it further, e.g.
# `just quick thegn-host`. Use this while iterating; run the heavy gates
# (`just test` / `just coverage` / `just ci`) only when preparing to push/PR.
quick pkg="":
    #!/usr/bin/env bash
    set -euo pipefail
    if [ -n "{{pkg}}" ]; then scope="-p {{pkg}}"; else scope="--workspace"; fi
    cargo clippy $scope -- -D warnings

# Cross-platform regression gate: typecheck per-OS code for macOS + Windows on
# this box. Catches the #1 cross-platform breakage — won't-compile — without
# needing macOS/Windows runners.
#
# macOS coverage is every crate that builds WITHOUT a darwin cross C toolchain
# (there isn't one here): the C-free leaves plus tg-kit. The C-dependent
# `thegn-core`/`-svc`/`-host` use ring or bundled sqlite, and `thegn-jobs` /
# `thegn-lease` also bundle sqlite. `check-host-cross` (part of `release-gate`)
# covers the host on a Mac; see the on-device checklist in CONTRIBUTING for what
# a typecheck cannot prove.
#
# Windows checks the WHOLE workspace (the native-Windows port): windows-gnu
# shares `cfg(windows)` with -msvc, so this catches any newly ungated unix API
# use; the C build scripts use the mingw-w64 cc the dev shells wire via
# CC_x86_64_pc_windows_gnu. The msvc truth gate is the opt-in `windows` CI job.
#
# The wasm32 and aarch64-linux-android legs typecheck the crates shared with the
# graphical and Android clients (`check-wasm`, `check-android`).
#
# EACH LEG SKIPS LOUDLY when its toolchain is absent rather than failing, so the
# recipe (and therefore `just ci`) is runnable in a shell without the cross
# toolchains. THEGN_CROSS_STRICT=1 turns a skipped or partial macOS/Windows leg
# into a failure; CI sets it, so nothing is silently skipped there.
check-cross:
    #!/usr/bin/env bash
    set -euo pipefail
    rustlib="$(rustc --print sysroot)/lib/rustlib"
    strict_fail() {
      if [ "${THEGN_CROSS_STRICT:-}" = 1 ]; then
        echo "check-cross: FAIL — THEGN_CROSS_STRICT=1 does not allow that gap." >&2
        exit 1
      fi
    }
    # The C-dep-free leaves: no build script compiles C for the target, so these
    # typecheck against any target with rust-std, no cross cc required. In
    # particular, -jobs and -lease are omitted because rusqlite bundles sqlite.
    # They also carry most of the per-OS code (sysinfo metrics; MPRIS/SMTC/
    # AppleScript media). thegn-core/-svc/-host are NOT here — ring and bundled
    # sqlite need a real cross cc. -jobs and -lease are omitted because
    # rusqlite bundles sqlite, so they also need a target C compiler.
    leaves="thegn-proto thegn-ui-core thegn-metrics thegn-media thegn-proc thegn-cas thegn-job-spec thegn-guest-proto thegn-sandbox-proto tg-kit"
    if [ -d "$rustlib/aarch64-apple-darwin" ]; then
      for crate in $leaves; do
        cargo check -p "$crate" --target aarch64-apple-darwin
      done
      # Only the leaves above were checked. thegn-host needs an Apple SDK, so
      # complete coverage means a Mac ran `check-host-cross`; strict mode will
      # not call the leaves a pass unless the caller says that happened.
      if [ "$(uname -s)" != Darwin ] && [[ " ${THEGN_CROSS_COVERED_ELSEWHERE:-} " != *" aarch64-apple-darwin "* ]]; then
        echo "check-cross: aarch64-apple-darwin — leaves only." >&2
        echo "  NOT covered: thegn-host (name it in THEGN_CROSS_COVERED_ELSEWHERE once 'check-host-cross' ran on a Mac)." >&2
        strict_fail
      fi
    else
      echo "check-cross: SKIP aarch64-apple-darwin — no rust-std for that target." >&2
      echo "  Use 'nix develop' — the flake toolchain declares it." >&2
      strict_fail
    fi
    if [ ! -d "$rustlib/x86_64-pc-windows-gnu" ]; then
      echo "check-cross: SKIP x86_64-pc-windows-gnu — no rust-std for that target." >&2
      echo "  Use 'nix develop' — the flake toolchain declares it." >&2
      strict_fail
    elif [ -n "${CC_x86_64_pc_windows_gnu:-}" ]; then
      cargo check --workspace --target x86_64-pc-windows-gnu
    else
      # No mingw-w64 cross cc — expected outside the default dev shell (the lean
      # `.#ci` shell and a bare rustup toolchain have none).
      # Partial cover beats none: the leaves still typecheck, so a Windows break
      # in the per-OS media/metrics code stays visible from a Mac. Say plainly
      # what is NOT covered rather than reporting a silent pass.
      echo "check-cross: x86_64-pc-windows-gnu — no mingw-w64 cross cc; checking leaves only." >&2
      echo "  NOT covered: thegn-core, thegn-svc, thegn-host (need a cross cc)." >&2
      strict_fail
      for crate in $leaves; do
        cargo check -p "$crate" --target x86_64-pc-windows-gnu
      done
    fi
    # The browser leg: the crates shared with the graphical client must build
    # for wasm32 (see `check-wasm`). Same skip-loudly rule as the legs above.
    just check-wasm
    # The Android leg: the crates the Android client links (see `check-android`).
    just check-android

# `check-cross` in gate mode plus the host typecheck: a missing toolchain, or a
# Darwin leg that checked only the leaves, fails instead of passing partially.
# `just check-cross` stays the partial developer recipe.
check-cross-gate:
    THEGN_CROSS_STRICT=1 just check-cross
    just check-host-cross

# Typecheck thegn-host (and through it -core/-svc) for macOS and Windows, so a
# cfg(target_os = "macos") or cfg(windows) arm cannot land uncompiled (THE-4084;
# the alpha.179 FromRawFd break). Part of `release-gate`. A target this host has
# no toolchain for FAILS; a caller that checks it in another job names it in
# THEGN_CROSS_COVERED_ELSEWHERE (space-separated target triples).
#
# The darwin leg runs on a Mac only: ring and bundled sqlite need an Apple SDK,
# so Linux cannot run it. It names `--target aarch64-apple-darwin` explicitly, so
# an Intel Mac or a configured `build.target` cannot check some other target.
check-host-cross:
    #!/usr/bin/env bash
    set -euo pipefail
    covered=" ${THEGN_CROSS_COVERED_ELSEWHERE:-} "
    missing=()
    if [ "$(uname -s)" = Darwin ]; then
      cargo check --locked -p thegn-host --all-targets --target aarch64-apple-darwin
    elif [[ "$covered" == *" aarch64-apple-darwin "* ]]; then
      echo "check-host-cross: aarch64-apple-darwin covered elsewhere (THEGN_CROSS_COVERED_ELSEWHERE)." >&2
    else
      missing+=("aarch64-apple-darwin: no darwin cross C toolchain on $(uname -s); run the gate on the Mac")
    fi
    if [ -n "${CC_x86_64_pc_windows_gnu:-}" ]; then
      cargo check --locked -p thegn-host --all-targets --target x86_64-pc-windows-gnu
    elif [[ "$covered" == *" x86_64-pc-windows-gnu "* ]]; then
      echo "check-host-cross: x86_64-pc-windows-gnu covered elsewhere (THEGN_CROSS_COVERED_ELSEWHERE)." >&2
    else
      missing+=("x86_64-pc-windows-gnu: CC_x86_64_pc_windows_gnu is unset; run inside 'nix develop'")
    fi
    if [ "${#missing[@]}" -gt 0 ]; then
      echo "check-host-cross: FAIL — thegn-host was not typechecked for:" >&2
      printf '  %s\n' "${missing[@]}" >&2
      exit 1
    fi

# Typecheck the crates the Android client links for aarch64-linux-android
# (THE-3212). Check only: no NDK, because thegn-client's WebSocket is TLS-free
# (no ring). Skips loudly without cargo, rustc or the target's rust-std.
check-android:
    #!/usr/bin/env bash
    set -euo pipefail
    if ! command -v cargo >/dev/null 2>&1 || ! command -v rustc >/dev/null 2>&1; then
      echo "check-android: SKIP — cargo/rustc not on PATH; use 'nix develop'." >&2
      exit 0
    fi
    rustlib="$(rustc --print sysroot)/lib/rustlib"
    if [ ! -d "$rustlib/aarch64-linux-android" ]; then
      echo "check-android: SKIP aarch64-linux-android — no rust-std for that target." >&2
      echo "  Use 'nix develop' — the flake toolchain declares it." >&2
      exit 0
    fi
    cargo check --target aarch64-linux-android -p thegn-proto -p thegn-term -p thegn-client

# Regression check for check-android's skip, exact cargo invocation and failure paths.
check-android-test:
    bash test/check-android-test.sh

# Typecheck the crates a browser client links for wasm32-unknown-unknown. The
# list is PORTABLE_CRATES in crates/thegn-core/tests/crate_boundaries.rs
# (`shared_crates_are_wasm_clean`): that test forbids the wrong DIRECT
# dependencies, this proves the whole graph compiles there. Keep the two lists
# in step; each shared-crate slice adds its name to both.
check-wasm:
    #!/usr/bin/env bash
    set -euo pipefail
    if [ -z "${IN_NIX_SHELL:-}" ]; then
      echo "check-wasm: SKIP outside 'nix develop' — run inside the dev shell." >&2
      exit 0
    fi
    rustlib="$(rustc --print sysroot)/lib/rustlib"
    if [ ! -d "$rustlib/wasm32-unknown-unknown" ]; then
      echo "check-wasm: SKIP wasm32-unknown-unknown — no rust-std for that target." >&2
      echo "  Use 'nix develop' — the flake toolchain declares it." >&2
      exit 0
    fi
    crates=(thegn-proto thegn-ui-core thegn-term thegn-client)
    if [ "${#crates[@]}" -eq 0 ]; then
      echo "check-wasm: no shared crates configured — nothing to check." >&2
      exit 0
    fi
    for crate in "${crates[@]}"; do
      cargo check -p "$crate" --target wasm32-unknown-unknown
    done

# Regression check for check-wasm's outside-dev-shell SKIP path. Uses a rustc
# stub that fails if the recipe probes for a toolchain before deciding to skip.
check-wasm-test:
    bash test/check-wasm-test.sh

# RUN the test suite as Windows binaries: cross-compile the tests for
# x86_64-pc-windows-gnu and execute every test process under Wine
# (test/wine-runner.sh, wired as the cargo target runner). `check-cross` only
# proves the Windows code TYPECHECKS; this is the cheapest way to see it run
# without a Windows machine. Not part of `just ci`: it is a fourth full-
# workspace compile, plus a ~790 MB Wine download on first use.
#
#   just test-windows-wine                       # whole workspace
#   just test-windows-wine -p thegn-core         # one crate
#   just test-windows-wine -p thegn-proc fallback  # nextest filter args
#
# Wine is NOT a Windows truth gate: it has no ConPTY parity, partial job-object
# and named-pipe semantics, and its own filesystem quirks. The `wine` nextest
# profile (.config/nextest.toml) lists the tests skipped for that reason, each
# with its cause; the msvc truth gate stays the opt-in `windows` CI job.
#
# Wine comes from the flake (`.#wine`, pinned by flake.lock), not the dev
# shell — see the comment on that package for why.
[positional-arguments]
test-windows-wine *args:
    #!/usr/bin/env bash
    set -euo pipefail
    if [ "$(uname -s)-$(uname -m)" != "Linux-x86_64" ]; then
      echo "test-windows-wine: x86_64 Linux only (Wine runs x86_64 PE natively)." >&2
      exit 1
    fi
    if [ -z "${CC_x86_64_pc_windows_gnu:-}" ] || [ -z "${CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS:-}" ]; then
      echo "test-windows-wine: no mingw-w64 cross env; run inside 'nix develop'." >&2
      exit 1
    fi
    wine_out="$(nix build --no-link --print-out-paths .#wine)"
    # Link through test/mingw-link.sh, which stubs the one dependency DLL
    # (iroh-relay's cdylib) that exceeds the PE export table; see that file.
    # Only the linker path changes, so this costs a relink, not a rebuild.
    export THEGN_MINGW_CC="${CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER:?}"
    export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER="{{ justfile_directory() }}/test/mingw-link.sh"
    export THEGN_WINE="$wine_out/bin/wine"
    export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUNNER="{{ justfile_directory() }}/test/wine-runner.sh"
    # One persistent wineserver for the whole run, against the prefix the
    # runner will use. Without it every test process (nextest runs one per
    # test, thousands per crate) starts a wineserver and waits out its
    # shutdown timer, which roughly doubles the per-test cost.
    "$CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUNNER" --init-only
    prefix="$("$CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUNNER" --print-prefix)"
    #
    # It also prevents a HANG: the first wine process of a server session starts
    # Wine's resident services (services.exe, winedevice.exe, rpcss.exe, ...)
    # and they inherit that process's stdout/stderr. Under nextest those are
    # the capture pipes, so nextest waits forever for an EOF the services never
    # send. Booting the services here, with stdio on /dev/null, means no test
    # process is ever their parent.
    # Exit 2 = a server already holds this prefix (a concurrent run or a stale
    # persistent one): reuse it instead of aborting under `set -e`.
    WINEPREFIX="$prefix" "$wine_out/bin/wineserver" --persistent </dev/null >/dev/null 2>&1 || [ $? -eq 2 ]
    trap 'WINEPREFIX="$prefix" "$wine_out/bin/wineserver" --kill 2>/dev/null || true' EXIT
    WINEPREFIX="$prefix" WINEDEBUG=-all "$THEGN_WINE" wineboot </dev/null >/dev/null 2>&1
    export THEGN_WINE_WARM=1
    if [ "$#" -eq 0 ]; then
      set -- --workspace
    fi
    cargo nextest run --profile wine --target x86_64-pc-windows-gnu "$@"

# A convenience for hand-installing on a non-packaged install and for eyeballing
# the generator's output — deliberately NOT part of `just ci`: it is not a gate.
# Real installs get their scripts from the packager (nix/package.nix installs
# bash/zsh/fish; release.yml ships an arch-independent tarball with all five).
#
# Generate the shell completion scripts for BOTH names (`thegn`, `tg`) into
# target/completions/<shell>/, from the debug binary.
completions: build
    #!/usr/bin/env bash
    set -euo pipefail
    out="target/completions"
    rm -rf "$out"
    # This shell often runs INSIDE a live thegn, and `completions` reaches the
    # generator via run_subcommand — which loads the layered config and opens the
    # SQLite state DB. Point the whole XDG surface at a scratch dir so a
    # generation run cannot touch the real state (DEVELOPMENT.md).
    scratch="$(mktemp -d)"
    trap 'rm -rf "$scratch"' EXIT
    export HOME="$scratch" XDG_STATE_HOME="$scratch/state" XDG_CONFIG_HOME="$scratch/config"
    export THEGN_NO_MIGRATE=1
    unset THEGN_LOG
    # The generator names the script from argv[0], so the `tg` script has to come
    # from a binary *invoked as* `tg`. A symlink beside the real one is enough.
    mkdir -p "$out"
    ln -sf "{{bin}}" "$out/tg"
    # Per-shell filenames follow each shell's own convention, matching what a
    # packager installs (bash: <name>, zsh: _<name>, fish: <name>.fish).
    dest() { case "$1" in
      bash) echo "$2" ;;
      zsh) echo "_$2" ;;
      fish) echo "$2.fish" ;;
      elvish) echo "$2.elv" ;;
      powershell) echo "_$2.ps1" ;;
    esac; }
    for sh in bash zsh fish elvish powershell; do
      mkdir -p "$out/$sh"
      "{{bin}}" completions "$sh" > "$out/$sh/$(dest "$sh" thegn)"
      "$out/tg" completions "$sh" > "$out/$sh/$(dest "$sh" tg)"
    done
    rm -f "$out/tg"
    echo "completions written to $PWD/$out/{bash,zsh,fish,elvish,powershell}/ (thegn + tg)"

# Debug build of the host with the in-process sampling profiler compiled in
# (the `profiling` feature → SIGUSR2 flamegraph capture). Same artifact path as
# `build` (target/debug/thegn), so `start-term` picks it up transparently.
build-profiling:
    cargo build --features profiling -p thegn-host

# Release build (the whole cargo workspace).
release:
    cargo build --workspace --release

# Release host binary for the opt-in cross-platform flood budget gate.
release-host:
    cargo build -p thegn-host --release --bin thegn

# Build a static x86_64-linux-musl `thegn` — the resident bridge binary pushed
# into Firecracker provider envs (Sprites). Self-contained (musl + bundled
# sqlite + rustls, no openssl) so it runs in a bare microVM. Needs the musl
# target (`rustup target add x86_64-unknown-linux-musl`) + a musl cross cc; in
# nix use `nix build .#thegn-musl` instead. Output:
# target/x86_64-unknown-linux-musl/release/thegn — point THEGN_BRIDGE_BINARY
# at it (or drop it next to the host exe as `thegn-musl`).
build-musl:
    cargo build --release -p thegn-host --bin thegn --target x86_64-unknown-linux-musl

# Build the resident musl bridge (hermetically, via nix — no host musl toolchain
# needed) and drop it next to BOTH the debug and release host binaries as
# `thegn-musl`, where `bridge_sup::bridge_binary_path()` auto-discovers it. Without
# it, `bridge_binary_path()` is None, the bridge is never pushed to provider envs,
# and every reverse tunnel (nix cache :8484) execs a missing binary →
# in-sandbox `:8484 could not connect` + slow from-source devShell builds. Run once
# (nix caches it, so unchanged rebuilds are instant); re-run after source changes,
# then restart the instance so the fresh bridge is pushed.
bridge:
    nix build .#thegn-musl -o result-bridge
    mkdir -p target/debug target/release
    install -m755 result-bridge/bin/thegn target/debug/thegn-musl
    install -m755 result-bridge/bin/thegn target/release/thegn-musl
    # Strip the installed copies — the bridge is pushed byte-for-byte over the exec
    # stream into each fresh env, so shedding the (runtime-unneeded) symbol/debug
    # tables cuts ~20% off every push. The nix store artifact stays intact.
    strip target/debug/thegn-musl target/release/thegn-musl
    @echo "bridge: installed → target/{debug,release}/thegn-musl ($(du -h target/release/thegn-musl | cut -f1), stripped)"

# Run the native host compositor. Builds it first. Run from a real terminal —
# it acquires raw mode and owns the screen. Throwaway state (scripts/thegn-debug.sh).
host *args: build
    THEGN_DEBUG_BIN="{{bin}}" "$PWD/scripts/thegn-debug.sh" {{args}}

# Regenerate the help allowlists from the current state: test/help-ratchet.txt
# (actions no page claims), test/help-prose-ratchet.txt (actions a page claims
# but never writes about), and test/help-panel-prose-ratchet.txt (panel
# sections the panel overview never writes about). The ratchet tests only let
# these files shrink; run after documenting actions in docs/help/ to lock in
# the win. (test/help-context-ratchet.txt is frozen — seeded empty, no updater.)
help-ratchet-update:
    THEGN_HELP_RATCHET_UPDATE=1 cargo test -p thegn-host help_ratchet_update -- --ignored
    THEGN_HELP_RATCHET_UPDATE=1 cargo test -p thegn-host help_prose_ratchet_update -- --ignored
    THEGN_HELP_RATCHET_UPDATE=1 cargo test -p thegn-host help_panel_prose_ratchet_update -- --ignored
    THEGN_HELP_RATCHET_UPDATE=1 cargo test -p thegn-host help_section_keys_ratchet_update -- --ignored

# Regenerate every architecture ratchet allowlist (test/*-ratchet.txt) from the
# current tree, headers preserved. Use after paying debt down; never to add
# debt (the lists are shrink-only — review the diff). The first line covers the
# whole platform_ratchet_tests module, thread-qos-ratchet.txt (threads that
# declare no QoS class) included.
ratchet-update:
    THEGN_RATCHET_UPDATE=1 cargo test -p thegn-host ratchet
    THEGN_RATCHET_UPDATE=1 cargo test -p thegn-core platform_ratchet
    THEGN_RATCHET_UPDATE=1 cargo test -p thegn-core --test safety_comment_ratchet
    THEGN_RATCHET_UPDATE=1 cargo test -p thegn-svc platform_ratchet
    THEGN_RATCHET_UPDATE=1 cargo test -p thegn-media platform_ratchet
    THEGN_RATCHET_UPDATE=1 cargo test -p thegn-metrics platform_ratchet
    RATCHET_UPDATE=1 bash test/ratchet.sh forge-leak 'thegn_core::github::|use thegn_core::github|Command::new\("gh"\)' crates/thegn-host/src crates/thegn-svc/src crates/thegn-core/src
    RATCHET_UPDATE=1 bash test/ratchet.sh runtime-leak 'Command::new\("podman"\)|Command::new\("docker"\)|have\("podman"\)|have\("docker"\)|vec!\[\s*"(podman|docker)"' crates/thegn-host/src crates/thegn-svc/src crates/thegn-core/src
    RATCHET_UPDATE=1 bash test/ratchet.sh async-trait '#\[allow\(async_fn_in_trait\)\]' crates
    RATCHET_UPDATE=1 bash test/ratchet.sh ignored-result 'let _ = |let _ =[[:space:]]*$|\.ok\(\);' crates
    RATCHET_UPDATE=1 bash test/ratchet.sh json-emit 'serde_json::to_string(_pretty)?\(' crates/thegn-host/src/cmd ':!crates/thegn-host/src/cmd/mod.rs'
    RATCHET_UPDATE=1 bash test/ratchet.sh element 'draw_text\(' crates/thegn-host/src ':!crates/thegn-host/src/logotype.rs' ':!crates/thegn-host/src/loading/screen.rs' ':!crates/thegn-host/src/chrome_tests.rs'
    RATCHET_UPDATE=1 bash test/ratchet.sh api-bypass '{{api_bypass_pat}}' {{api_bypass_paths}}
    RATCHET_UPDATE=1 bash test/ratchet.sh daemon-import '{{daemon_import_pat}}' {{daemon_import_paths}}
    RATCHET_UPDATE=1 bash test/ratchet.sh daemon-back-edge '{{daemon_back_edge_pat}}' {{daemon_back_edge_paths}}
    RATCHET_UPDATE=1 bash test/ratchet.sh daemon-view-timer 'tokio::time::(interval|sleep)|time::(interval|sleep)|tokio::spawn' crates/thegn-host/src/daemon/view*.rs ':!crates/thegn-host/src/daemon/views.rs' ':!*_tests.rs' ':!*/tests.rs'
    RATCHET_UPDATE=1 bash test/ratchet.sh frontend-db '{{frontend_db_pat}}' {{frontend_db_paths}}
    RATCHET_UPDATE=1 bash test/ratchet.sh frontend-git '{{frontend_git_pat}}' {{frontend_git_paths}}
    RATCHET_UPDATE=1 bash test/ratchet.sh gui-direct-io '{{gui_direct_io_pat}}' {{gui_direct_io_paths}}
    RATCHET_UPDATE=1 bash test/ratchet.sh gui-purity '{{gui_purity_pat}}' {{gui_purity_paths}}
    RATCHET_UPDATE=1 bash test/ratchet.sh gui-route-literal '{{gui_route_literal_pat}}' {{gui_route_literal_paths}}
    RATCHET_UPDATE=1 bash test/ratchet.sh cli-direct-connect '{{cli_direct_connect_pat}}' {{cli_direct_connect_paths}}
    RATCHET_UPDATE=1 bash test/ratchet.sh shared-frontend-io '{{shared_frontend_io_pat}}' {{shared_frontend_io_paths}}
    RATCHET_UPDATE=1 RATCHET_EXEMPT='{{policy_const_exempt}}' bash test/ratchet.sh --count policy-const '{{policy_const_pat}}' {{policy_const_paths}}
    bash test/policy-floors.sh --update crates gui
    RATCHET_UPDATE=1 bash test/ratchet.sh i18n-literal 'jump|type to filter|matches|dismiss|offline|VIM NORMAL|VIM INSERT|NORMAL|EMACS|LOC|New terminal|New folder|Move to folder' crates/thegn-host/src/chrome.rs crates/thegn-host/src/statusbar_left.rs crates/thegn-host/src/statusbar_badges.rs crates/thegn-host/src/run.rs crates/thegn-host/src/handlers/status_line.rs crates/thegn-host/src/palette.rs crates/thegn-host/src/keymap_specs.rs
    cargo test -p thegn-core --test env_overlay_coverage
    THEGN_RATCHET_UPDATE=1 cargo test -p thegn-core --test fsperm_path_write_ratchet
    THEGN_RATCHET_UPDATE=1 cargo test -p thegn-core surface_gaps_ratchet_update -- --ignored
    python3 -B test/dup_crates_guard.py --update

# Startup benchmarks (hyperfine; needs the dev shell). Not part of `just ci` —
# timings are machine-dependent. Three numbers: process/clap baseline; cold
# launch → first diff-flushed frame (fresh state: pays schema creation + first
# seed, i.e. the once-per-machine path); warm launch → first frame (existing
# state: the daily path). termwiz needs a PTY, so wrap in `script`, which adds
# a small constant overhead — fine for A/B deltas. Isolated XDG_STATE_HOME so
# the bench never touches the daily DB. The `script` wrapper goes through
# `test/lib/pty.sh` because its CLI differs between util-linux and BSD/macOS.
bench: release
    #!/usr/bin/env bash
    set -euo pipefail
    # shellcheck source=test/lib/pty.sh disable=SC1091
    source test/lib/pty.sh
    launch="env XDG_STATE_HOME=/tmp/tg-bench-state THEGN_NO_MIGRATE=1 THEGN_BENCH_FIRST_FRAME_EXIT=1 target/release/thegn"
    hyperfine --warmup 3 'target/release/thegn --version'
    hyperfine --warmup 3 --prepare 'rm -rf /tmp/tg-bench-state' "$(pty_cmd "$launch")"
    hyperfine --warmup 3 "$(pty_cmd "$launch")"

# Guard run by every perf recipe: refuse to measure a debug or stale binary.
# The debug-vs-release CPU gap is ~2.5x (and cargo test/clippy don't rebuild
# target/debug/thegn), so a perf number from the wrong binary is worse than
# none. Prints the resolved binary + mtime + profile so reports self-describe.
_perf-guard:
    #!/usr/bin/env bash
    set -euo pipefail
    b="target/release/thegn"
    if [ ! -x "$b" ]; then
      echo "perf: $b not built — run 'just release' first" >&2; exit 1
    fi
    src_newest="$(find crates apps -name '*.rs' -newer "$b" 2>/dev/null | head -1 || true)"
    if [ -n "$src_newest" ]; then
      echo "perf: $b is STALE (newer source: $src_newest) — run 'just release'" >&2; exit 1
    fi
    echo "perf: binary=$b mtime=$(date -r "$b" '+%F %T') profile=release" >&2

# Idle CPU benchmark: launch thegn in a PTY over a fixture of N worktrees, let
# it settle, sample /proc CPU over a window, and assert it stays under the
# 0%-idle ceiling. This is the steady-state cost `just bench` never sees.
bench-idle: release _perf-guard
    bash test/perf/cpu-sample.sh --scenario idle --settle-ms 10000 --window-ms 60000 --ceiling 0.02 --wake-ceiling 20 --context-switch-ceiling 20 --db-write-ceiling 1

# Five-minute release idle observation with a configurable worktree fixture.
# Keep stdout reserved for the harness's single JSON result.
[positional-arguments]
bench-idle-5m worktrees rss-ceiling: release _perf-guard
    @test -n "$2" || { echo "bench-idle-5m: provide an RSS ceiling in KiB" >&2; exit 1; }
    @bash test/perf/cpu-sample.sh --bin target/release/thegn --scenario idle --sample-daemon --darwin-resources --settle-ms 8000 --window-ms 300000 --ceiling 0.12 --json --worktrees "$1" --rss-ceiling "$2"

# Worktree-count regression for idle CPU. The same harness and fixed idle
# ceiling run against a 1,000-linked-worktree fixture.
bench-idle-many-worktrees: release _perf-guard
    bash test/perf/cpu-sample.sh --scenario idle --worktrees 1000 --dirty 0 --settle-ms 10000 --window-ms 8000 --ceiling 0.12 --wake-ceiling 20

# Remote-configured idle gate: 40 worktrees, inert SSH/Sprites/Vercel
# environments and a quiet resident plugin. Linux also requires zero process
# starts during the measured minute and prints wake-source attribution.
bench-idle-remote: release _perf-guard
    bash test/perf/cpu-sample.sh --scenario idle-remote --worktrees 40 --dirty 0 --settle-ms 10000 --window-ms 70000 --ceiling 0.12 --wake-ceiling 20

# Record the current idle reading as this machine's baseline (machine-scoped).
bench-idle-record: release _perf-guard
    bash test/perf/cpu-sample.sh --scenario idle --record

# Steady-workload CPU benchmark (A/B only — feeds scripted keystrokes).
bench-steady: release _perf-guard
    bash test/perf/cpu-sample.sh --scenario steady-workload --window-ms 6000

# Resource-soak gate: the same harness over a 40-worktree fixture for a minute,
# asserting the axes CPU sampling cannot see — unreaped children, descriptors,
# threads, resident memory and the read-syscall RATE. The incident that motivated this ran a
# process to 4,408 zombie children and 26,063 reads/sec while its cores-used
# looked ordinary, so `bench-idle` passing says nothing about accumulation.
# Machine-dependent, so out of `just ci` like the rest of perf — but unlike the
# advisory A/B recipes above this one FAILS (exit 2) on a ceiling, because a leak
# is not a measurement, it is a defect.
bench-soak *args: release _perf-guard
    bash test/perf/cpu-sample.sh --scenario soak {{args}}

# The same soak with the pane DAEMON left running, and both processes asserted.
# Separate from `bench-soak` because it is the only scenario that starts a
# daemon: every other one passes THEGN_NO_DAEMON=1, which is exactly why the
# daemon's own per-pane child leak (THE-704) went unnoticed for three days while
# `bench-idle` and `bench-soak` stayed green. The daemon is the longest-lived
# process thegn runs, so it is where a per-event leak compounds. Its RSS is
# reported as `rss_daemon_kb` alongside the host's `rss_host_kb`.
bench-soak-daemon *args: release _perf-guard
    bash test/perf/cpu-sample.sh --scenario soak-daemon {{args}}

# Opt-in, Linux only: strace the first frame of the release binary under full isolation and list
# every connect() target; exits 1 on any non-AF_UNIX connect. Report format: scripts/first-run-net-trace.sh.
net-trace *args: release _perf-guard
    bash scripts/first-run-net-trace.sh {{args}}

# Hermetic test for the net-trace summariser: canned strace text, no strace, no thegn.
test-net-trace:
    python3 -B scripts/first_run_net_trace_test.py

# Switch/input latency under a multi-pane output flood (A/B only — advisory,
# machine-dependent). Reads switch_p99/input_p99 from the perf rollup while
# several worktree shells scroll at full speed and Alt+Down fires mid-flood.
perf-flood *args: release _perf-guard
    bash test/perf/flood.sh {{args}}

# Four-pane release flood gate: 100 individual quiet-pane replies, p99 <= 50 ms,
# and no failed output frames while one other pane floods.
perf-flood-gate: release-host _perf-guard test-perf-flood-budget
    #!/usr/bin/env bash
    set -euo pipefail
    bash test/perf/flood.sh --bin target/release/thegn --mode many-panes --panes 4 --floods 1 --worktrees 2 \
      --switches 0 --tab-switches 0 --enforce-budget

# Fast regression test for the flood gate's latency, sample-count, and frame-drop decisions.
test-perf-flood-budget:
    bash test/perf/lib/test_flood_budget.sh
    bash test/perf/lib/test_flood_echo_wait.sh
    bash test/perf/lib/test_harness_assumptions.sh
    python3 -B -m unittest discover -s test/perf/lib -p test_flood_echo.py

# Workspace-switch (T3) latency: registers several fixture repos as
# workspaces, then bursts Shift+Alt+Down around the ring and reads
# switch_ws_p99/render_full_p99 from the perf rollup (A/B only — advisory).
perf-t3 *args: release _perf-guard
    bash test/perf/t3-workspace-switch.sh {{args}}

# thegn vs tmux vs zellij on this machine (THE-2661): startup, `cat` of 100 MiB
# and `yes | head -n 5e7`, idle CPU + RSS with 1 and 8 panes — same PTY wrapper
# and pane shell for every tool (test/perf/compare/). Prints one table plus a
# manifest under target/perf-compare/. Fails if a tool is missing or its version
# differs from test/perf/compare/pins.json. Takes ~10 minutes (60 s settle x
# 2 pane counts x 3 tools); results go in docs/performance-results.md.
perf-compare *args: release _perf-guard
    python3 -I test/perf/compare/compare.py {{args}}

# Quiet-session keystroke echo: types N keys at fixed spacing into `cat` and
# reports p50/p95/p99 of key → first PTY output (submission, not paint).
# Advisory, machine-dependent. --tool thegn|tmux.
perf-echo *args: release _perf-guard
    bash test/perf/echo.sh {{args}}

# Criterion micro-benchmarks across the workspace (hot git path, core models).
# `cargo bench` uses the release-grade bench profile. For a debug-vs-release
# A/B, append `--profile dev`. Pass extra criterion args after `--`.
bench-micro *args:
    cargo bench --workspace {{args}}

# Just the git hot-path benches plus the gix-vs-CLI working-tree diff suite.
bench-micro-svc *args:
    cargo bench -p thegn-svc --bench git_hot {{args}}

# Compare worktree status and numstat on a medium fixture; also measure the
# current CLI-backed inline file preview. Advisory, machine-dependent, not CI.
bench-git-diff *args:
    cargo bench -p thegn-svc --bench git_hot -- diff_operations {{args}}

# Umbrella: startup (hyperfine) + idle CPU + micro-benches. Self-describing
# (each sub-recipe prints its binary/profile). Machine-dependent — not in CI.
perf: bench bench-idle bench-micro
    @echo "perf: startup + idle + micro complete"

# Cheap hermetic regression checks for perf harness internals.
perf-selftest: test-perf-flood-budget
    bash test/perf/pause-process-scan.sh
    bash test/perf/rss-sample.sh
    bash test/perf/lib/test_macos_resources.sh
    bash test/perf/idle-cpu-selftest.sh
    bash test/perf/darwin-spawn-selftest.sh
    python3 -B test/perf/lib/spawn-trace.py --self-test
    bash test/perf/remote-idle-gate-selftest.sh

# Build thegn with the in-process sampling profiler (release + profiling
# feature). SIGUSR2 toggles a flamegraph capture written to
# $XDG_STATE_HOME/thegn/profiles/. Profiles the live process (sidesteps
# ptrace_scope=1, which blocks external perf/gdb attach).
# An empty override disables wrappers from both the dev shell and Cargo
# config, so launching the live build cannot depend on an sccache daemon.
release-profiling:
    RUSTC_WRAPPER='' cargo build --release --features profiling -p thegn-host

# Launch thegn under the profiler and print how to drive it. Run from a real
# terminal. `kill -USR2 <pid>` once to start sampling, again to dump.
profile *args: release-profiling
    #!/usr/bin/env bash
    set -euo pipefail
    echo "profiler: send 'kill -USR2 \$(pgrep -n thegn)' to start, again to dump."
    echo "profiles land in \$XDG_STATE_HOME/thegn/profiles/ (or ~/.local/state/...)."
    THEGN_LOG=thegn::perf=info target/release/thegn {{args}}

# Build the Nix package; symlinks ./result.
nix-build:
    nix build .#thegn-nobridge

# The full default install — host binary plus the adjacent static-musl bridge,
# i.e. exactly what `nix profile install github:blakeashleyjr/thegn` produces.
# On x86_64-linux that is TWO release compiles of the workspace (native +
# cross-to-musl), so it is roughly double `nix-build` and is kept out of the
# routine gate. Run it before cutting a release, or via a CI dispatch.
nix-build-full:
    nix build .#default

# Print the store path without creating ./result.
path:
    @nix build .#default --no-link --print-out-paths

# Evaluate all flake outputs.
flake-check:
    nix flake check

# --- spec-driven development (OpenSpec) -----------------------------------
# thegn manages its OWN development with OpenSpec (see docs/delivery-governance.md).
# The `openspec` binary is the hermetic, pinned build from nix/openspec.nix,
# provided on PATH by `nix develop`. tasks.md stays the roadmap index.

# Passthrough to the pinned openspec CLI (telemetry off). e.g. `just openspec list`.
openspec *args:
    OPENSPEC_TELEMETRY=0 DO_NOT_TRACK=1 openspec {{args}}

# (Re)generate the Claude Code /opsx commands + skills under .claude/ (gitignored,
# so each clone/worktree regenerates them). Run once after a fresh checkout.
openspec-setup:
    OPENSPEC_TELEMETRY=0 DO_NOT_TRACK=1 openspec init --tools claude --profile core --force

# Validate every spec and change strictly. Part of `ci`.
openspec-validate:
    OPENSPEC_TELEMETRY=0 DO_NOT_TRACK=1 openspec validate --all --strict

# Network-backed nightly/dispatch validation of the published control API client.
api-client-check:
    #!/usr/bin/env bash
    set -euo pipefail
    out=target/api-client-ts
    rm -rf "$out"
    mkdir -p "$out"
    nix shell --inputs-from . nixpkgs#check-jsonschema nixpkgs#openapi-generator-cli nixpkgs#typescript -c bash -c '\
      check-jsonschema --schemafile docs/api/control/oas-3.1.schema.json docs/api/control/openapi.json && \
      openapi-generator-cli generate -i docs/api/control/openapi.json -g typescript-fetch -o "'"$out"'" \
        --additional-properties=supportsES6=true,typescriptThreePlus=true && \
      tsc -p scripts/api-client/tsconfig.json'

# Offline delivery truth: schema + every active OpenSpec directory + lifecycle,
# Linear/project ownership, stale archive links, live-count prose, and the public
# plugin/control contract projections. The fixture pass deliberately removes
# tracker credentials; this command has no network client and never mutates Linear.
delivery-check:
    python3 scripts/delivery_state.py validate
    python3 scripts/test_agent_workflow.py
    env -u LINEAR_API_KEY -u LINEAR_TOKEN python3 scripts/delivery_state.py fixtures

# Derive portfolio totals from the index and task files. An optional JSON export
# from a read-only Linear query can be supplied as `--linear-json path`; the
# command never fetches or writes tracker data itself.
delivery-report *args:
    python3 scripts/delivery_state.py report {{args}}

# Show issue-specific project memory. Works offline in fresh worktrees.
[positional-arguments]
agent-context issue:
    @python3 scripts/delivery_state.py context "$1"

# Each worktree owns its symbol index. The MCP server watches while connected.
graph-sync:
    @python3 scripts/check_codegraph.py --sync

# Read-only freshness check for this checkout after a fold or tool upgrade.
graph-check:
    @python3 scripts/check_codegraph.py

[positional-arguments]
graph-find +query: graph-sync
    @codegraph explore --path . --max-files 3 -- "$@"

[positional-arguments]
memory-check *args:
    @python3 scripts/check_agent_memory.py "$@"

# Run on the integrator's checkout as soon as the two dependent lane tips meet.
[positional-arguments]
integration-check crate filter first_tip second_tip:
    @git merge-base --is-ancestor -- "$3" HEAD || { echo "Cannot verify first tip $3 in HEAD" >&2; exit 1; }
    @git merge-base --is-ancestor -- "$4" HEAD || { echo "Cannot verify second tip $4 in HEAD" >&2; exit 1; }
    @git log -1 --format='Combined checkout HEAD: %H'
    @if [ -n "$(git status --porcelain --untracked-files=normal)" ]; then echo "Local edits included. Repeat on the clean combined commit for handoff evidence."; fi
    cargo clippy -p "$1" -- -D warnings
    cargo nextest run -p "$1" --no-tests=fail -E "$2"
    just release-gate

[positional-arguments]
agent-metrics csv:
    @python3 scripts/agent_metrics.py "$1"

# These generated/runtime ratchets deliberately name their owning capability on
# failure. They are also selected by the full workspace test below, but keeping
# this focused preflight explicit prevents a future test-layout change from
# silently removing contract drift detection from the normal gate. The filters
# are `--workspace` so they reuse the `just test` build: `-p` would resolve
# different features and recompile core and its dependents.
contract-ratchets:
    #!/usr/bin/env bash
    set -euo pipefail
    run_gate() {
      label="$1"
      owner="$2"
      shift 2
      if ! "$@"; then
        echo "ERROR: $label drifted; owning capability/change: $owner" >&2
        return 1
      fi
    }
    run_gate "plugin API schema and accepted extension points" "plugin-api / align-plugin-v03-contract" \
      cargo nextest run --workspace --no-tests=fail -E 'package(thegn-core) & binary(/plugin_api_wire/)'
    run_gate "control v1 generated schema" "control-plane / audit-remote-surface-map" \
      cargo nextest run --workspace --no-tests=fail -E 'package(thegn-svc) & binary(/control_schema/)'
    run_gate "cross-client surface-gap ledger" "capability-catalog / audit-remote-surface-map" \
      cargo nextest run --workspace --no-tests=fail -E 'package(thegn-proto) & test(ratchet_pins_surface_gaps)'

# The full gate. `lint` now runs the treefmt fail-on-change check first, so the
# formatting gate lives there (no separate `fmt-check` stage needed here).
ci: lint deps-audit build check-cross-gate check-features check-msrv test test-doc doc-check openspec-validate coverage smoke term-check nix-build
    @echo "ci: all green"

# The local superset: everything `ci` gates plus the full muse e2e suite (which
# CI also runs, sharded). On darwin the e2e leg skips snapshot diffs.
ci-local: ci e2e
    @echo "ci-local: all green"

# Shared integration and pre-tag gate. Without a candidate, build one from this
# checkout; pre-tag callers supply the release-configured candidate they built.
# Pre-tag callers also run `serve-tcp-release` (THE-3001), the release-profile
# process test. Batch and merge-queue callers skip it (THE-4246).
[positional-arguments]
release-gate *args:
    #!/usr/bin/env bash
    set -euo pipefail
    candidate="${1:-}"
    pre_tag=0
    if [ -z "$candidate" ]; then
      CARGO_TARGET_DIR="$PWD/target" cargo build --release --locked -p thegn-host --bin thegn --features iroh
      candidate=target/release/thegn
    else
      pre_tag=1
    fi
    candidate="$(python3 -c 'import os, sys; print(os.path.relpath(os.path.realpath(sys.argv[1]), os.getcwd()))' "$candidate")"
    case "$candidate" in
      /*|..|../*|*/../*|*/..) echo "release-gate: candidate must be inside the checkout: $candidate" >&2; exit 1 ;;
    esac
    [ -x "$candidate" ] || { echo "release-gate: candidate is missing or not executable: $candidate" >&2; exit 1; }
    cargo clippy --locked -p thegn-host --no-default-features --features iroh --all-targets -- -D warnings
    cargo clippy --locked -p thegn-host --features iroh --all-targets -- -D warnings
    cargo clippy --locked -p thegn-host --no-default-features --all-targets -- -D warnings
    just check-host-cross
    just test-iroh
    just _test-shell
    if [ "$pre_tag" = 1 ]; then
      just serve-tcp-release
    fi
    just smoke
    just release-smoke "$candidate"

# THE-5463: the Iroh process and control tests. Iroh ships in every release, but
# `just test` runs default features only, so this is the one place these tests
# run. `check-features` and `release-gate` both call it, and
# test/justfile-bin-test.sh fails if either stops.
#
# The host tests share one invocation: serve_iroh_relay_process is Linux-only, and
# on the macOS release gate a run that selects no test is an error.
# remote_tui_outage_process stays in check-features until `[serve.iroh] bind`
# (THE-4606) lands: it cannot pass without that key.
test-iroh:
    cargo nextest run -p thegn-svc --features iroh -E 'test(iroh_reach::) | test(control::iroh::tests::) | test(control::iroh_session::tests::) | test(/^control::tests::.*(iroh|relay|relay_policy|control_address)/)'
    cargo nextest run -p thegn-client --features iroh -E 'test(iroh_transport::) | binary(views_integration) | binary(attach_integration)'
    cargo nextest run -p thegn-client --features iroh-test-relay -E 'test(iroh_transport::) | test(invitation::) | binary(views_integration) | binary(attach_integration)'
    cargo nextest run -p thegn-host --features iroh --test serve_iroh_relay_process --test pair_direct_qr_process

# Feature matrix: every named feature compiles alone and all together, so a
# feature nobody enables by default (`test-utils`, `profiling`, `standalone`)
# can't rot. `dev` is covered by `build`.
check-features:
    cargo check --workspace --all-features
    cargo check -p thegn-core --features test-utils
    cargo check -p thegn-host --features profiling
    cargo check -p thegn-host --features iroh
    cargo clippy -p thegn-svc -p thegn-host --features thegn-host/iroh --all-targets -- -D warnings
    cargo clippy -p thegn-client --features iroh-test-relay --all-targets -- -D warnings
    cargo clippy -p thegn-client --features tls --all-targets -- -D warnings
    just test-iroh
    cargo nextest run -p thegn-client --features tls -E 'test(platform::)'
    cargo nextest run -p thegn-host --features iroh --test remote_tui_outage_process
    cargo check -p tg-kit --features standalone

# Offline conformance for `thegn plugin preview` and the embedded app-tab PTY conformance (build the host first: `cargo build -p thegn-host`). Not part of `ci`.
plugin-conformance:
    python3 test/plugin-preview.py --binary "{{bin}}"
    python3 test/plugin-apps.py --selftest
    python3 test/plugin-apps.py --binary "{{bin}}" || test $? -eq 77

# The declared MSRV (`rust-version` in Cargo.toml) actually builds. `cargo-1.96`
# is the flake's pinned MSRV toolchain (msrvRustToolchain) — bump both together.
# When a lockfile bump raises a dependency's `rust-version` past this, raise it
# here; `cargo-<ver>` must match.
check-msrv:
    @command -v cargo-1.96 >/dev/null 2>&1 || { echo "check-msrv: 'cargo-1.96' not found — run inside 'nix develop' (or 'direnv allow')"; exit 1; }
    cargo-1.96 check --workspace --locked

# --- local CI (act) -------------------------------------------------------
# Run the GitHub Actions workflow (.github/workflows/ci.yml) locally in a
# container with `act`, to reproduce/debug the SERVER-side gate. This is HEAVY:
# every job installs nix in-container and cold-builds. For routine pre-push
# checks prefer `just ci` (or a single stage: `just lint` / `just test` /
# `just smoke`) — the CI jobs literally run `nix develop --command just <stage>`,
# so those give the same result without a container. See docs/local-ci.md.
#
# Needs: a running Docker (or podman) daemon. Credentials are an explicit
# per-invocation act flag; config defaults live in .actrc.

_act-check:
    @command -v act >/dev/null 2>&1 || { echo "act not found — run inside 'nix develop' (or 'direnv allow'); it's in the dev-shell packages"; exit 1; }

# List jobs from the CI workflow and its pull_request event only.
act-list:
    act pull_request -l -W .github/workflows/ci.yml

# Local workflow execution is held until independent source, OCI image,
# credential, and disposable-state admission is provided by a trusted launcher.
# Pass extra act flags after `--`, e.g. `just act -- --verbose`.
act *ARGS: _act-check
    python3 -B test/act_guard.py pull_request -W .github/workflows/ci.yml {{ARGS}}

# Run a selected CI job for pull_request, e.g. `just act-job name=lint`.
act-job name: _act-check
    python3 -B test/act_guard.py pull_request -W .github/workflows/ci.yml -j {{name}}

# Remove containers left by a wedged or half-installed run.
act-clean:
    -docker ps -aq --filter 'name=act-' | xargs -r docker rm -f
    @echo "act containers removed"

# Dependency gates: security advisories, license policy, duplicate majors
# (cargo-deny; policy in deny.toml) and unused dependencies (cargo-machete).
# `cargo deny check advisories` fetches the RustSec DB, so this needs network
# on first run.
deps-audit:
    @for t in cargo-deny cargo-machete; do command -v "$t" >/dev/null 2>&1 || { echo "deps-audit: '$t' not found — run inside 'nix develop' (or 'direnv allow')"; exit 1; }; done
    cargo deny check
    cargo machete

# Semantic + snapshot + crash e2e gate: run every muse spec against a live thegn
# binary in a real PTY. Specs assert on stable UI text (`expect_visible` /
# `expect_count` / `expect_not_visible` / `expect_style`), diff text/styled
# snapshots against the committed baselines in test/muse/snapshots/ (byte-
# stable thanks to the THEGN_E2E freeze — see _e2e_env), and end with a
# `check_file` guard that fails on any panic / overflow / corruption in the log
# (panics reach the log through the hook `thegn_core::log_trace` installs).
# `--ci` makes a missing baseline a failure: add one deliberately with
# `just e2e-update`, never by accident. A failing case leaves e2e-results/<case>/
# with final.txt/.png, per-snapshot actual/diff/baseline files and a trace.
# thegn is put on PATH so specs can use spawn: ["thegn"] portably.
#
# The suite is hermetic w.r.t. the developer's environment: `_e2e_env` isolates
# HOME, the XDG dirs, and git config into a throwaway temp dir (cleaned on exit),
# so warm/shared envs can neither change behavior nor leak test state. Each spec
# additionally isolates XDG_STATE_HOME per case via `case_tmp_env`.
e2e *specs:
    #!/usr/bin/env bash
    {{_e2e_binary}}
    {{_e2e_env}}
    {{_e2e_snap}}
    # Optional spec files (CI shards the suite); default is every spec.
    set -- {{specs}}
    [ $# -gt 0 ] || set -- test/muse/specs/*.yaml
    for spec in "$@"; do
        case "$spec" in
            test/muse/specs/*.yaml) ;;
            *) echo "expected a spec under test/muse/specs/: $spec" >&2; exit 2 ;;
        esac
        [ -f "$spec" ] || { echo "Muse spec not found: $spec" >&2; exit 2; }
    done
    # muse takes spec FILES (a bare directory is "Is a directory" — os error 21).
    # One worker: the stress specs fire resize/chord storms whose timing is
    # the point; a second compositor competing for the CPU turned those into
    # load-dependent flakes (and masked a real race, tasks.md 748). ~8 min.
    PATH="$E2E_BIN_DIR:$PATH" muse run "$@" \
        --reporter pretty --workers 1 --deadline-ms 20000 --case-timeout-ms 180000 \
        "${E2E_SNAP_ARGS[@]}" --artifacts "$E2E_RESULTS"

# Run one assertion-only Muse spec with the same isolated environment. This is
# useful for platform checks whose new spec intentionally has no snapshots.
e2e-spec spec:
    #!/usr/bin/env bash
    {{_e2e_binary}}
    {{_e2e_env}}
    {{_e2e_snap}}
    spec="{{spec}}"
    case "$spec" in
        test/muse/specs/*.yaml) ;;
        *) echo "expected a spec under test/muse/specs/: $spec" >&2; exit 2 ;;
    esac
    [ -f "$spec" ] || { echo "Muse spec not found: $spec" >&2; exit 2; }
    PATH="$E2E_BIN_DIR:$PATH" muse run "$spec" \
        --reporter pretty --workers 1 --deadline-ms 20000 --case-timeout-ms 180000 \
        "${E2E_SNAP_ARGS[@]}" --artifacts "$E2E_RESULTS"

# Re-record the snapshot baselines (after an intentional UI change). Review the
# diff under test/muse/snapshots/ before committing it. Records `__<os>` baselines
# for the host OS only: run on Linux for the committed set.
e2e-update:
    #!/usr/bin/env bash
    {{_e2e_binary}}
    {{_e2e_env}}
    if [ "$(uname -s)" = Darwin ]; then
        echo "e2e-update: WARNING — recording __macos baselines into the repo; the committed set is Linux-only, do not commit them" >&2
    fi
    PATH="$E2E_BIN_DIR:$PATH" muse run test/muse/specs/*.yaml \
        --reporter pretty --workers 1 --deadline-ms 20000 --case-timeout-ms 180000 \
        --update-snapshots --snapshots-dir test/muse/snapshots --artifacts "$E2E_RESULTS"

# Run only the glitch-hunt specs (18–28) — the boundary/stress subset.
e2e-glitch:
    #!/usr/bin/env bash
    {{_e2e_binary}}
    {{_e2e_env}}
    {{_e2e_snap}}
    PATH="$E2E_BIN_DIR:$PATH" muse run \
        test/muse/specs/1[89]-*.yaml test/muse/specs/2[0-8]-*.yaml \
        --reporter pretty --workers 1 --deadline-ms 20000 --case-timeout-ms 180000 \
        "${E2E_SNAP_ARGS[@]}" --artifacts "$E2E_RESULTS"

# (e2e/stress/perf harnesses drove the old zellij CLI's worktree-creation
# commands headlessly; worktree/workspace/pin creation is now an interactive
# compositor action, exercised by the host's unit tests.)

# The gate covers the testable core only (crate `thegn-core`). EXCLUDED: the
# exec / exit / subprocess seams that can't be unit-covered without real external
# tools (git/gh/podman/ssh) — exercised by smoke instead. See docs/coverage.md.
# Everything NOT matched here (config, db, theme, diff_highlight, models) is gated
# at 95% lines. The native host and the svc layer carry their own tests but are
# not part of this gate (their I/O-heavy surface is the same reason the seams
# above are excluded).
cov_ignore := 'thegn-core/src/(repo|worktree|sandbox|sandbox_mounts|sandbox_preflight|sandbox_prefetch|sandbox_events_podman|remote|github|picker|util|msg|out|log|devenv|direnv|profile|host_probe)\.rs'

# Coverage gate: core ≥95% lines. Writes lcov to target/coverage.
# `thegn-proto` is measured with it: its modules were carved out of core and
# are re-exported there, so a move must never take code out of the gate.
coverage:
    mkdir -p target/coverage
    # Discard any stale .profraw from earlier instrumented runs — merging them
    # produces a false-low (or false-high) line %, which can spuriously fail the
    # gate locally (CI's clean checkout never sees this).
    cargo llvm-cov clean --workspace
    cargo llvm-cov -p thegn-core -p thegn-proto -p thegn-ui-core --lib --fail-under-lines 95 \
      --ignore-filename-regex '{{cov_ignore}}' \
      --lcov --output-path target/coverage/lcov.info
    @echo "coverage: core and proto ≥95% lines"

# Coverage as a browsable HTML report (target/llvm-cov/html).
coverage-html:
    cargo llvm-cov -p thegn-core -p thegn-proto -p thegn-ui-core --lib --html \
      --ignore-filename-regex '{{cov_ignore}}'

# API-bypass ratchet inputs (shared by `ratchets` and `ratchet-update`; the rule,
# boundary and burn-down target are in test/api-bypass-ratchet.txt). The pattern
# names the direct state/git/forge/filesystem/process reads a frontend must not
# make; the pathspec excludes the service side and the documented exemptions.
api_bypass_pat := 'with_db\(|(^|[^A-Za-z_:])Db([^A-Za-z0-9_ ]|$)|(^|[^A-Za-z_])Db::|db::Db([^A-Za-z0-9_ ]|$)|db_task::|rusqlite|git_handle::|forge_handle::|gitmut::|git_worktree::|thegn_core::(repo|worktree|git_run)::|thegn_svc::(git::backend_for|forge::|ci::(provider|cache_context|validate)|issue::block_on|calendar::|weather::|provider::|revtunnel::|push::|host::|vps::|fly::|machine0::|lsp::diagnostics_channel)|Command::new\(|thegn_proc::|portable_pty::|read_dir\(|WalkBuilder|File::create\(|notify::(Recommended|Recursive|Event|Config|Result|Watcher)|reqwest|TcpStream::connect|config_write::|keyring_available|secret_store::|CliGit|GitBackend|PlumbingOps|RebaseOps|IssueRouter|ForgeSet|CiProvider'
api_bypass_paths := "crates/thegn-host/src ':!crates/thegn-host/src/daemon' ':!crates/thegn-host/src/platform' ':!crates/thegn-host/src/testkit' ':!*_tests.rs' ':!*/tests.rs' ':!*fixture*' ':!crates/thegn-host/src/testenv.rs' ':!crates/thegn-host/src/perf_workloads.rs' ':!crates/thegn-host/src/perf_workloads_pty.rs' ':!crates/thegn-host/src/proc_workload.rs' ':!crates/thegn-host/src/profile.rs' ':!crates/thegn-host/src/clipboard.rs' ':!crates/thegn-host/src/font.rs' ':!crates/thegn-host/src/desktop_notify.rs' ':!crates/thegn-host/src/notification_sound.rs' ':!crates/thegn-host/src/ide_handoff.rs' ':!crates/thegn-host/src/voice.rs' ':!crates/thegn-host/src/media_art.rs' ':!crates/thegn-host/src/recorder.rs' ':!crates/thegn-host/src/cmd/plugin' ':!crates/thegn-host/src/cmd/doctor.rs' ':!crates/thegn-host/src/cmd/doctor_pins.rs' ':!crates/thegn-host/src/cmd/batteries_doctor.rs' ':!crates/thegn-host/src/cmd/config_health.rs' ':!crates/thegn-host/src/cmd/db.rs' ':!crates/thegn-host/src/cmd/debug.rs' ':!crates/thegn-host/src/cmd/release.rs' ':!crates/thegn-host/src/cmd/voice.rs' ':!crates/thegn-host/src/cmd/mod.rs' ':!crates/thegn-host/src/cmd/daemon.rs' ':!crates/thegn-host/src/cmd/sandbox_containers.rs' ':!crates/thegn-host/src/cmd/skills_doctor.rs' ':!crates/thegn-host/src/cmd/env_image.rs' ':!crates/thegn-host/src/machine0_bridge.rs' ':!crates/thegn-host/src/vps_bridge.rs' ':!crates/thegn-host/src/sprite_bridge.rs' ':!crates/thegn-host/src/complete.rs' ':!crates/thegn-host/src/gate_capture.rs' ':!crates/thegn-host/src/handlers/status.rs' ':!crates/thegn-host/src/help/pages.rs' ':!crates/thegn-host/src/panel/sections/merge_queue.rs' ':!crates/thegn-host/src/plugin_stats.rs' ':!crates/thegn-host/src/plugins.rs' ':!crates/thegn-host/src/pool_lease.rs' ':!crates/thegn-host/src/remote_sync.rs' ':!crates/thegn-host/src/secret.rs' ':!crates/thegn-host/src/theme_rename.rs' ':!crates/thegn-host/src/handlers/daemon_lifecycle.rs' ':!crates/thegn-host/src/perf_lsp.rs'"

# The paths scanned by the `daemon-import` ratchet: non-test frontend files that
# import the service's own modules. The service side (`daemon/`) and the handle
# itself (`control_handle*`) are the only places that may. Rule and burn-down in
# test/daemon-import-ratchet.txt.
daemon_import_pat := '(crate|super)::daemon\b'
daemon_import_paths := "crates/thegn-host/src ':!crates/thegn-host/src/daemon' ':!crates/thegn-host/src/control_handle*' ':!*_tests.rs' ':!*/tests.rs' ':!*fixture*' ':!crates/thegn-host/src/testenv.rs' ':!crates/thegn-host/src/testkit'"

# The `daemon-back-edge` ratchet: daemon/ files that reach back into the rest of the
# host crate (`crate::<non-daemon>`). Must reach zero before daemon/ can become its
# own crate. Rule and burn-down in test/daemon-back-edge-ratchet.txt.
daemon_back_edge_pat := '(^|[^A-Za-z0-9_])crate::([^d]|d[^a]|da[^e]|dae[^m]|daem[^o]|daemo[^n]|daemon[A-Za-z0-9_])'
daemon_back_edge_paths := "crates/thegn-host/src/daemon"

# Thin frontends use the control API for state, git and providers. These typed
# scans separate DB access from git/provider access; daemon-import above already
# covers every frontend `use crate::daemon::` and remains its single ratchet.
frontend_db_pat := 'rusqlite|\bDb::|\bwith_db\(|db_task::|state_db\(|open_state_db|Connection::open'
frontend_db_paths := "crates/thegn-host/src ':!crates/thegn-host/src/daemon' ':!crates/thegn-host/src/cmd/daemon' ':!crates/thegn-host/src/cmd/db.rs' ':!crates/thegn-host/src/db' ':!crates/thegn-host/src/db_maintain.rs' ':!crates/thegn-host/src/db_task.rs' ':!crates/thegn-host/src/control_handle*' ':!*_tests.rs' ':!*/tests.rs' ':!*fixture*' ':!crates/thegn-host/src/testkit'"
frontend_git_pat := 'Command::new\("git"\)|git2::|gix::|git_handle::|gitmut::|git_worktree::|CliGit::|GitBackend::|PlumbingOps|RebaseOps|thegn_core::(repo|worktree|git_run)::|thegn_svc::(git|forge|ci|issue|calendar|weather|provider)::'
frontend_git_paths := "crates/thegn-host/src ':!crates/thegn-host/src/daemon' ':!crates/thegn-host/src/cmd/daemon' ':!crates/thegn-host/src/git_handle.rs' ':!crates/thegn-host/src/gitmut.rs' ':!crates/thegn-host/src/git_worktree.rs' ':!crates/thegn-host/src/control_handle*' ':!*_tests.rs' ':!*/tests.rs' ':!*fixture*' ':!crates/thegn-host/src/testkit'"
gui_direct_io_pat := 'std::(fs|process|net)::|Tcp(Stream|Listener)|Udp(Socket|Socket)|Unix(Stream|Datagram)|socket2::|libc::socket|socket\(|reqwest|ureq|web_sys::(Request|WebSocket|XmlHttpRequest|Storage)|\.fetch\('
gui_direct_io_paths := "gui/thegn-gui/src ':!gui/thegn-gui/src/shell' ':!gui/thegn-gui/src/shell.rs' ':!gui/thegn-gui/src/web.rs' ':!gui/thegn-gui/src/live' ':!*_tests.rs' ':!*/tests.rs' ':!*/tests/*'"
gui_purity_pat := 'Instant::now|SystemTime::now|std::env|rand::|thread_rng|random\('
gui_purity_paths := "gui/thegn-gui/src/app.rs gui/thegn-gui/src/app gui/thegn-gui/src/view gui/thegn-gui/src/surfaces gui/thegn-gui/src/ui ':!*_tests.rs' ':!*/tests.rs' ':!*/tests/*'"
gui_route_literal_pat := '"/v1/'
gui_route_literal_paths := "gui/thegn-gui/src ':!gui/thegn-gui/src/net' ':!gui/thegn-gui/src/live/conformance.rs' ':!gui/thegn-gui/src/live/conformance' ':!*_tests.rs' ':!*/tests.rs' ':!*/tests/*'"
cli_direct_connect_pat := 'cmd::session::connect\(|connect_daemon\(|ControlClient::new\(|direct_peer::(redeem|me)\('
cli_direct_connect_paths := "crates/thegn-host/src/cmd ':!crates/thegn-host/src/cmd/session.rs' ':!crates/thegn-host/src/cmd/daemon.rs' ':!*_tests.rs' ':!*/tests.rs'"
shared_frontend_io_pat := 'rusqlite|std::(fs|process)::|\btokio::|\b(tokio|rusqlite)\s*='
shared_frontend_io_paths := "crates/thegn-proto/src crates/thegn-ui-core/src crates/thegn-term/src crates/thegn-client/src ':!crates/thegn-client/src/platform/native.rs' ':!crates/thegn-client/src/platform/iroh_transport.rs' ':!crates/thegn-client/src/platform/tls_tests.rs' ':!crates/thegn-client/src/tests.rs'"

# Policy-constant ratchet inputs (shared by `ratchets` and `ratchet-update`; the
# rule and tags are in test/policy-const-ratchet.txt). Counts named Duration
# consts and limit-named integer consts per file; a `// policy: <config key>`,
# `// mechanism:` or `// floor:` tag exempts one. `// floor:` consts are also
# listed in docs/help/configuration.md by test/policy-floors.sh.
policy_const_pat := 'const[[:space:]]+[A-Z][A-Z0-9_]*[[:space:]]*:[[:space:]]*((std::time|core::time|time)::)?Duration([^A-Za-z0-9_]|$)|const[[:space:]]+([A-Z0-9]+_)*(MAX|MIN|LIMIT|CAP|CAPACITY|QUOTA|BUDGET|TIMEOUT|THRESHOLD|CEILING|FLOOR|INTERVAL|DEADLINE|RETRIES|MS|SECS|BYTES)(_[A-Z0-9]+)*[[:space:]]*:[[:space:]]*[ui](8|16|32|64|128|size)([^A-Za-z0-9_]|$)'
policy_const_exempt := '//[[:space:]]*(policy|mechanism|floor):[[:space:]]*[^[:space:]]'
policy_const_paths := "crates/thegn-host/src gui/thegn-gui/src crates/thegn-svc/src/control ':!*_tests.rs' ':!*/tests.rs' ':!*/tests/*' ':!*fixture*' ':!*testkit*' ':!*test_support*'"

# --- quality --------------------------------------------------------------

# Comprehensive linting: rust (clippy), bash (shellcheck), yaml (yamllint), toml (taplo).
# Source ratchets + grep guardrails. NO COMPILE — `git grep` over the
# source and the checked-in allowlists, so this runs in seconds and its verdict
# depends on the code alone.
#
# That last property is why this is a separate target. These checks used to live
# inside `just lint`, BEHIND `cargo clippy --workspace --all-targets`, so running
# them cost a full workspace compile — which is why nothing cheap ever ran them,
# including the merge-queue fold gate. Over one week that let 27 unpinned
# `ignored-result` violations and 2 `json-emit` violations reach main unseen.
#
# Unlike treefmt/clippy these are NOT toolchain-relative: a rustfmt or clippy
# bump cannot retroactively fail them, so they are safe in `[merge_queue]
# gate_command` where a formatter would wedge the whole queue.
#
# The Rust-side ratchets (platform-cfg, hostkey, surface-gaps, completion-slot,
# help) are Rust tests and run in `just test`.
#
# `delivery-check` is deliberately NOT a dependency here, and moved to the END of
# `just lint` instead. Two reasons, the first of which this recipe's own docstring
# already states:
#
#   - Its verdict does NOT depend on the code alone. It fails on the OpenSpec
#     archive backlog and on the CALENDAR — "exceeded the 7-day archive
#     reconciliation window" — so an unchanged tree passes one day and fails the
#     next. That is the opposite of the property the comment above claims for
#     everything in this target, and it is why this target is the one recommended
#     for `[merge_queue] gate_command`.
#   - Running first, it ABORTED the chain. `just lint` depends on `ratchets`, so
#     18 stale bookkeeping rows meant `cargo clippy` never ran at all — nobody
#     had seen the full lint output for weeks while the gate reported red for an
#     unrelated reason. A gate that hides the thing it is supposed to check is
#     worse than no gate.
#
# It still gates: `just lint` runs it last, and `just ci` depends on `just lint`.
ratchets:
    python3 -B test/reqwest-provider-ratchet.py
    python3 -B test/treefmt-cache-guard.py
    # config/config.toml.example must match its fragments in config/example/.
    python3 -B scripts/gen_config_example.py --check
    bash test/blocking-handler-ratchet.sh
    bash test/client-caps-boundary-ratchet.sh
    # User-facing error emitters must never format values with Rust Debug.
    python3 -B test/user-error-format-ratchet.py
    # Guardrail: all git must route through util::git_cmd / GitLoc so GIT_ENV_VARS
    # is scrubbed (the core.worktree-pollution class). Only the builder in util.rs
    # may call `git` directly; raw `Command::new("git")` anywhere else is rejected.
    # Comment lines are ignored (doc-comments legitimately name the pattern they forbid).
    # `build.rs` is exempt: a build script cannot depend on thegn-core, so it
    # scrubs GIT_ENV_VARS inline instead (see the comment at that call site).
    # Lines tagged `plain-git-control:` are exempt: fsmonitor positive-control tests
    # (THE-225) must run unfenced git to prove the fence matters.
    ! grep -rIn 'Command::new("git")' crates --include='*.rs' | grep -v 'thegn-core/src/util.rs' | grep -v '/build.rs:' | grep -v 'plain-git-control:' | grep -vE ':[0-9]+:[[:space:]]*//' || (echo 'ERROR: raw Command::new("git") outside util::git_cmd — route through git_cmd/GitLoc to scrub GIT_ENV_VARS' && exit 1)
    # Guardrail: startup/request probe paths cannot add raw unbounded process
    # output/wait calls. The two `child.wait()` sites in daemon/client.rs run on
    # a blocking waiter after readiness or after an explicit kill.
    ! { for f in crates/thegn-host/src/startup_heal.rs crates/thegn-host/src/nixcache.rs crates/thegn-host/src/ssh_probe.rs crates/thegn-host/src/bounded_git_probe.rs crates/thegn-host/src/daemon/client.rs crates/thegn-host/src/daemon/mod.rs crates/thegn-core/src/sandbox_userns.rs; do awk '/^#\[cfg\(test\)\]/{exit} {print FILENAME ":" FNR ":" $0}' "$f"; done; } | grep -E '\.(wait|output)\(' | grep -v 'child.wait()' || (echo 'ERROR: unbounded process output/wait on a startup or request probe path' && exit 1)
    # Guardrail: pre-rename brand tokens must not come back — this is thegn.
    # Token list + allowlist live in the script. See test/brand-guard.sh.
    bash test/brand-guard.sh
    # Lane scratch (.lane/) must never be tracked; see scripts/check-no-lane-scratch.sh (THE-4278).
    bash scripts/check-no-lane-scratch.sh
    bash test/check-no-lane-scratch-test.sh
    python3 -B test/privacy_guard.py
    # Guardrail: stale architecture claims (old emulator name, never-landed ssh crate,
    # removed per-file size limit, "e2e runs every push") must not come back.
    bash test/stale-docs-guard.sh
    bash test/tracked-ignored-guard.sh
    # Guardrail: the hand-run Muse recipe must keep the same config and D-Bus
    # isolation as the hermetic e2e environment.
    bash test/muse-docs-guard.sh
    # Architecture ratchets (shrink-only allowlists; test/*-ratchet.txt headers
    # explain each rule). The Rust-side ones run in `just test`.
    bash test/ratchet.sh forge-leak 'thegn_core::github::|use thegn_core::github|Command::new\("gh"\)' crates/thegn-host/src crates/thegn-svc/src crates/thegn-core/src
    bash test/ratchet.sh runtime-leak 'Command::new\("podman"\)|Command::new\("docker"\)|have\("podman"\)|have\("docker"\)|vec!\[\s*"(podman|docker)"' crates/thegn-host/src crates/thegn-svc/src crates/thegn-core/src
    bash test/ratchet.sh async-trait '#\[allow\(async_fn_in_trait\)\]' crates
    # `let _ =[[:space:]]*$` catches the rustfmt-wrapped form (`let _ =` alone on
    # its line, expression on the next) — how a swallowed budget-enforcement write
    # sat unpinned in thegn-proxy for a whole release.
    bash test/ratchet.sh ignored-result 'let _ = |let _ =[[:space:]]*$|\.ok\(\);' crates
    bash test/ratchet.sh db-open 'Db::open\(' crates/thegn-host/src ':!crates/thegn-host/src/daemon/**' ':!crates/thegn-host/src/cmd/**'
    bash test/ratchet.sh json-emit 'serde_json::to_string(_pretty)?\(' crates/thegn-host/src/cmd ':!crates/thegn-host/src/cmd/mod.rs'
    bash test/ratchet.sh i18n-literal 'jump|type to filter|matches|dismiss|offline|VIM NORMAL|VIM INSERT|NORMAL|EMACS|LOC|New terminal|New folder|Move to folder' crates/thegn-host/src/chrome.rs crates/thegn-host/src/statusbar_left.rs crates/thegn-host/src/statusbar_badges.rs crates/thegn-host/src/run.rs crates/thegn-host/src/handlers/status_line.rs crates/thegn-host/src/palette.rs crates/thegn-host/src/keymap_specs.rs
    # Element contract: no NEW interactive chrome painted with raw `draw_text` +
    # a hand-built hit table — build it through `crate::element` instead (see
    # test/element-ratchet.txt for the rule + burn-down).
    bash test/ratchet.sh element 'draw_text\(' crates/thegn-host/src ':!crates/thegn-host/src/logotype.rs' ':!crates/thegn-host/src/loading/screen.rs' ':!crates/thegn-host/src/chrome_tests.rs'
    # One API for every interface: no NEW frontend code that opens the state
    # database, runs git, calls a forge, scans the filesystem or spawns a process
    # on its own behalf (see test/api-bypass-ratchet.txt and
    # openspec/changes/add-native-client/api-bypass-inventory.md).
    bash test/ratchet.sh api-bypass '{{api_bypass_pat}}' {{api_bypass_paths}}
    # Frontend code reaches the service only through ControlHandle: no new
    # `crate::daemon::` import outside the service and the handle (see
    # test/daemon-import-ratchet.txt).
    bash test/ratchet.sh daemon-import '{{daemon_import_pat}}' {{daemon_import_paths}}
    # The service does not reach back into host modules: no new file with a
    # `crate::<non-daemon>` path under daemon/ (see test/daemon-back-edge-ratchet.txt).
    bash test/ratchet.sh daemon-back-edge '{{daemon_back_edge_pat}}' {{daemon_back_edge_paths}}
    # View builders never poll on their own; timed refresh is registry-pacer owned.
    bash test/ratchet.sh daemon-view-timer 'tokio::time::(interval|sleep)|time::(interval|sleep)|tokio::spawn' crates/thegn-host/src/daemon/view*.rs ':!crates/thegn-host/src/daemon/views.rs' ':!*_tests.rs' ':!*/tests.rs'
    # Frontend isolation: typed state DB/git gates, GUI direct-I/O and pure
    # update/view gates, route-literal guard, and CLI connection chokepoint.
    bash test/ratchet.sh frontend-db '{{frontend_db_pat}}' {{frontend_db_paths}}
    bash test/ratchet.sh frontend-git '{{frontend_git_pat}}' {{frontend_git_paths}}
    bash test/ratchet.sh gui-direct-io '{{gui_direct_io_pat}}' {{gui_direct_io_paths}}
    bash test/ratchet.sh gui-purity '{{gui_purity_pat}}' {{gui_purity_paths}}
    bash test/ratchet.sh gui-route-literal '{{gui_route_literal_pat}}' {{gui_route_literal_paths}}
    bash test/ratchet.sh cli-direct-connect '{{cli_direct_connect_pat}}' {{cli_direct_connect_paths}}
    bash test/ratchet.sh shared-frontend-io '{{shared_frontend_io_pat}}' {{shared_frontend_io_paths}}
    # Hardcoded timings and limits: no NEW untagged `const X: Duration` or
    # limit-named integer const in render/daemon/GUI/control code (per-file
    # counts, shrink-only; rule and tags in test/policy-const-ratchet.txt). The
    # `// floor:` consts are listed in docs/help/configuration.md, drift-checked.
    bash test/ratchet-count-test.sh
    RATCHET_EXEMPT='{{policy_const_exempt}}' bash test/ratchet.sh --count policy-const '{{policy_const_pat}}' {{policy_const_paths}}
    bash test/policy-floors.sh crates gui
    # NOTE: the host-key policy-chokepoint ratchet (THE-66) is enforced as a Rust
    # test in each crate's `platform_ratchet_tests.rs`
    # (`host_key_literals_stay_in_the_chokepoint`, allowlists
    # test/hostkey-{core,svc,host}-ratchet.txt), so it runs in `just test` — the
    # pre-push gate — not here. `just ratchet-update` regenerates it via the
    # `cargo test -p <crate> platform_ratchet` lines above.
    # Guardrail: the git read engine is config-selected — host code takes it from
    # `git_handle::get()`, never constructs `GixGit` itself (writes use `CliGit`
    # explicitly, by design).
    ! grep -rIn 'GixGit::new()' crates/thegn-host/src --include='*.rs' | grep -vE ':[0-9]+:[[:space:]]*//' || (echo 'ERROR: GixGit constructed in the host — use crate::git_handle::get()' && exit 1)
    # Guardrail: the idle loop never polls. Every `poll_input(` in the host is
    # either a zero-timeout drain, the attach client's blocking `None`, or THE
    # one timed site that consumes `idle_poll::poll_timeout` (tested pure).
    bash test/idle-poll-guard.sh --self-test
    bash test/idle-poll-guard.sh
    # The interactive Tokio runtime must keep using the tested, explicit TUI
    # thread budgets instead of growing an unbounded default pool.
    python3 -B test/client-runtime-builder-guard.py --self-test
    # Supply-chain policy: prove the checker rejects mutable refs and recursively
    # scans local actions, then enforce it against the checked-in workflows.
    python3 -B test/action_pin_test.py --self-test
    python3 -B test/action_pin_test.py
    # Guardrail: the terminal emulator owns the tty winsize (we never
    # TIOCSWINSZ ourselves back into a SIGWINCH), and every window-size
    # adoption funnels through the one `adopt_window_size!` site.
    bash test/winsize-guard.sh --self-test
    bash test/winsize-guard.sh
    # Dependency hygiene: no net-new duplicate crate versions in Cargo.lock (THE-196;
    # baseline test/dup-crates-ratchet.txt, shrink-only).
    python3 -B test/dup_crates_guard.py --self-test
    python3 -B test/dup_crates_guard.py
    # Doctests are off `just ci` (THE-4332): permitted tags are text, ignore, sh, bash,
    # toml, json, no_run and compile_fail; other fences fail the guard.
    python3 -B test/doctest-fence-guard.py --self-test
    python3 -B test/doctest-fence-guard.py

# The complete ratchet contract. Unlike `ratchets`, this also executes the
# Rust-side platform/host-key/surface/completion/help checks and therefore
# compiles their test targets. Keep the cheap source-only target suitable for
# merge-fold inner loops; use this target when claiming all architecture
# ratchets have passed. One `--workspace` run, so it reuses the `just test`
# build instead of re-resolving features per `-p` crate.
ratchets-all: ratchets
    cargo nextest run --workspace --no-tests=fail -E 'test(/ratchet/)'

# No-compile tier (THE-4257): source ratchets, OpenSpec, formatting, lockfile
# freshness. `delivery-check` is deliberately absent (calendar-dependent, see the
# note on `ratchets`). `treefmt --ci` formats in place before failing, untracked
# files included.
gate-0: ratchets openspec-validate
    treefmt --ci
    cargo metadata --locked --format-version 1 >/dev/null

# Fast tier (THE-4257): gate-0, ONE --all-targets clippy, ONE workspace nextest
# narrowed to the crates changed since `base` and their reverse dependencies
# (plus ratchet and contract tests). Any change outside crates/<member>/ runs all
# tests. Keeps --workspace so feature resolution matches `just test`.
gate-fast base="origin/main": gate-0
    #!/usr/bin/env bash
    set -euo pipefail
    # Assigned first: a failure inside `-E "$(...)"` would not abort.
    filter="$(python3 -B scripts/gate_changed_crates.py "{{base}}")"
    echo "gate-fast: test filter: $filter" >&2
    cargo clippy --workspace --all-targets --locked -- -D warnings
    cargo nextest run --workspace --locked -E "$filter"

lint:ratchets perf-selftest check-wasm-test check-android-test
    @for t in treefmt shellcheck yamllint taplo; do command -v "$t" >/dev/null 2>&1 || { echo "lint: '$t' not found — run inside 'nix develop' (or 'direnv allow'); 'just doctor' for details"; exit 1; }; done
    # Formatting gate (treefmt, fail-on-change) — FIRST so drift fails fast before
    # the clippy compile. This is what makes `just lint` (and thus the merge-queue
    # `gate_command`) reject unformatted code: the fold-actor lands via plumbing
    # commits, so git's pre-commit/treefmt hook never fires on that path. `--ci`
    # disables treefmt's cache, formats in place, then exits nonzero on any change.
    treefmt --ci
    cargo clippy --workspace --all-targets {{_gate_cargo_timings}} -- -D warnings
    # GUI lockfile freshness (its own workspace; never compiled here).
    just gui-lock-check
    # Every tracked shell script, not a hand-kept list — the list had drifted to
    # 9 of 20 files, silently excluding the user-facing setup-macos.sh and all
    # of scripts/ci/. `git ls-files` keeps new scripts covered by default.
    git ls-files -z '*.sh' | xargs -0 shellcheck -x
    yamllint .
    # Tracked TOML only. Bare `taplo lint` walks the whole cwd and was linting
    # .direnv/flake-inputs (i.e. nixpkgs) and target/ — 122 files, almost none
    # of them ours.
    # starter.toml names its schema by URL, which this pass would fetch; it is
    # linted against the committed schema instead.
    git ls-files -z '*.toml' ':!config/starter.toml' | xargs -0 taplo lint
    just config-schema-lint
    # LAST, not first. Bookkeeping, not code: it fails on the OpenSpec archive
    # backlog and on the calendar, so putting it ahead of clippy meant a stale
    # archive row masked every real lint finding. Still a gate — just no longer
    # one that can hide the others. See the note on `ratchets`.
    just delivery-check
    @if [ "{{gate_timings}}" = 1 ]; then echo "gate timings: clippy build report {{_gate_target}}/cargo-timings/cargo-timing.html"; fi

# Validate the shipped configs against the committed schema, offline. Files go
# through stdin: given a path, taplo skips `config.toml.example` (not `*.toml`)
# and still exits 0. The probe proves the schema is really being applied.
config-schema-lint:
    #!/usr/bin/env bash
    set -euo pipefail
    schema="file://$PWD/docs/api/config-v1.json"
    if printf 'window_margin = "wide"\n' | taplo lint --schema "$schema" - 2>/dev/null; then
      echo "ERROR: taplo accepted an invalid config; $schema is not being applied" >&2
      exit 1
    fi
    for file in config/config.toml.example config/starter.toml; do
      taplo lint --schema "$schema" - <"$file" || {
        echo "ERROR: $file does not match docs/api/config-v1.json" >&2
        exit 1
      }
    done

# Explicit developer repair only (never a checkout hook): strip a stray
# `core.worktree` that an external
# worktree tool (herdr) or a GIT_*-exporting child leaked into the shared
# `.git/config`. Symptom: `git add`/`commit`/`status` mis-target another tree,
# or (once the leaked path is deleted) git aborts with "Invalid path" / "must be
# run in a work tree". Pure-text repair — needs no working git, so it fixes the
# case a pre-commit hook can't (git dies before hooks run). Same key thegn heals
# in-process at startup + on worktree switch; this covers manual/CI git. No-op
# when clean. This shell command is not generation-fenced or race-safe; shared
# config repair belongs to THE-371. Review the checkout and invoke it deliberately.
heal-git:
    sh test/git-hooks/heal-worktree.sh -v || true
    @top=$(git rev-parse --show-toplevel 2>/dev/null) && echo "heal-git: ok — worktree $top" || echo "heal-git: git still wedged — inspect .git/config by hand"

# Diagnose the dev environment: report any missing toolchain bit with a one-line
# fix. Exits non-zero if anything is missing — handy for agents/CI to confirm the
# gates won't silently skip. (thegn panes get the devShell automatically via
# `[sandbox] inject_devshell`; this is for working ON thegn directly.)
doctor:
    #!/usr/bin/env bash
    set -uo pipefail
    echo "thegn dev-env doctor"
    miss=0
    check() { if command -v "$1" >/dev/null 2>&1; then echo "  ok    $1"; else echo "  MISS  $1 — $2"; miss=1; fi; }
    check nix            "install Nix (or you're on a non-Nix host)"
    check cargo          "rust toolchain — enter 'nix develop'"
    check just           "task runner — enter 'nix develop'"
    check shellcheck     "lint dep — enter 'nix develop' (or 'direnv allow')"
    check yamllint       "lint dep — enter 'nix develop'"
    check taplo          "lint/fmt dep — enter 'nix develop'"
    check treefmt        "formatter ('nix fmt') — enter 'nix develop'"
    check cargo-llvm-cov "coverage — enter 'nix develop'"
    if [ -z "${IN_NIX_SHELL:-}" ]; then
      echo "  note: not in a 'nix develop' shell (IN_NIX_SHELL unset)."
      echo "        Run 'nix develop', or 'direnv allow' (a .envrc is provided)."
    fi
    if [ "$miss" -eq 0 ]; then echo "all dev tools present ✔"; else echo "missing tools above — apply the fixes, then re-run 'just doctor'"; fi
    exit "$miss"

# Rustdoc must stay warning-clean; public API docs are part of the release gate.
# Rustdoc gate. `--document-private-items` is load-bearing, not cosmetic: this
# codebase is overwhelmingly private/pub(crate), so without it rustdoc never
# looks at most of the doc comments and broken intra-doc links rot unseen (six
# were hiding behind exactly that gap when this flag was added).
doc-check:
    RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --workspace --document-private-items

# Lint CHANGELOG.md headings: no internal process labels in sections newer than the pinned baseline.
changelog-lint:
    python3 -B test/changelog_lint.py

# Hermetic self-test of the changelog heading lint.
test-changelog-lint:
    python3 -B test/changelog_lint.py --selftest

# THE-4257: hermetic fixtures for the gate-fast changed-crate filter.
test-gate-changed-crates:
    python3 -B scripts/gate_changed_crates.py --self-test

# THE-3233: keep the GUI aggregate gate's recipe coverage hermetic.
test-gui-gates:
    python3 -B -m unittest discover -s test/gui -p 'test_gui_gates.py'

# Format everything via treefmt (rust, nix, bash, toml, yaml, markdown).
fmt:
    nix fmt

# Check formatting without writing (CI-friendly).
fmt-check:
    nix fmt -- --ci

# Unit tests. cargo-nextest runs the suite with better parallelism than
# `cargo test`. This recipe is the single source of truth shared by the CI
# `test` job and the pre-push hook. Doctests are `test-doc` (CI-only) — see
# the note there.
_test-shell: test-bootstrap test-dev-live test-heredoc-guard test-build-metadata test-the429 test-the3201 test-action-pins test-apply-backend test-nix-metadata test-nextest-setup test-packaging test-cargo-provenance test-third-party-notices test-config-example test-changelog-lint test-gui-gates demo-script-check demo-media-check test-net-trace test-devel-launch test-sprites-exec-repro test-remote-parity-selftest test-remote-parity-tui test-update-instance test-mobile-tools test-justfile-bin test-env-scrub test-devshell-env test-gate-timings test-gate-changed-crates test-fold-regenerate
    @echo "test shell checks passed"

test: _test-shell
    #!/usr/bin/env bash
    set -euo pipefail
    if [ "{{gate_timings}}" = 1 ]; then
      trap 'echo "gate timings: nextest JUnit {{_gate_target}}/nextest/gate/junit.xml; cargo build report {{_gate_target}}/cargo-timings/cargo-timing.html"' EXIT
    fi
    if ! cargo nextest run --workspace {{_gate_nextest_args}}; then
      just contract-ratchets
      exit 1
    fi

    # Main currently discovers three plugin_api_wire tests, three control_schema
    # tests, and one surface-gap ratchet: seven tests total. Keep this pin here
    # so a silently narrowed workspace filter cannot make the gate incomplete.
    expected_contract_tests=7
    contract_filter='binary(/plugin_api_wire/) or binary(/control_schema/) or test(ratchet_pins_surface_gaps)'
    print_contract_owners() {
      echo "  plugin API schema and accepted extension points: plugin-api / align-plugin-v03-contract"
      echo "  control v1 generated schema: control-plane / audit-remote-surface-map"
      echo "  cross-client surface-gap ledger: capability-catalog / audit-remote-surface-map"
    }
    if ! contract_test_count="$(
      cargo nextest list --workspace -E "$contract_filter" --message-format json |
        python3 -c 'import json, sys
    data = json.load(sys.stdin)
    print(sum(
        1
        for suite in data.get("rust-suites", {}).values()
        for case in suite.get("testcases", {}).values()
        if case.get("filter-match", {}).get("status") == "matches"
    ))'
    )"; then
      echo "ERROR: contract-discovery could not enumerate the contract tests" >&2
      print_contract_owners >&2
      exit 1
    fi
    if (( contract_test_count < expected_contract_tests )); then
      echo "ERROR: contract-discovery found $contract_test_count tests; expected at least $expected_contract_tests" >&2
      print_contract_owners >&2
      exit 1
    fi
    echo "contract-discovery: found $contract_test_count tests (minimum $expected_contract_tests)"
    print_contract_owners

# THE-3001: CARGO_BIN_EXE_thegn follows the test profile, so this explicit
# release-profile invocation proves the process test launches the release CLI.
# THE-4133: keep the full release compile out of `_test-shell` / `just test`.
# THE-4246: run it from `release-gate` only when a pre-tag candidate is supplied.
serve-tcp-release:
    cargo nextest run --release -p thegn-host --test serve_tcp_process -E 'test(cli_serve_tcp_pairs_and_requires_a_token)'

# Doctest pass. Split out of `test` (and therefore off pre-push) because it is
# a THIRD full-workspace compile, on top of clippy's and nextest's, and this
# repo has ZERO runnable doctests to show for it: every doc fence is tagged
# non-Rust or `ignore`. It is not in `just ci` either; it runs only in the CI
# `doc` job. `test/doctest-fence-guard.py` (in `ratchets`) fails if a doc fence
# that rustdoc would compile is added. `text`, `ignore`, `sh`, `bash`, `toml`,
# `json`, `no_run`, and `compile_fail` fences are permitted.
test-doc:
    cargo test --doc --workspace

# Run the test gate on another machine over ssh (a Mac with nix, a Windows box,
# any ssh host). Ships this worktree as git sees it (tracked + untracked, never
# target/), runs `nix develop --command just test` there (or, with a crate,
# `cargo nextest run -p <crate> [filter...]`; on Windows, `cargo test`), streams
# the output and exits with the remote status. The remote target/ is kept warm
# between runs. Auth is your ssh config; nothing machine-specific lives here.
# Env knobs (THEGN_REMOTE_DIR, THEGN_REMOTE_CMD, ...) are documented at the top
# of scripts/test-remote.sh. Usage: `just test-remote host=mymac [crate [filter]]`.
[positional-arguments]
test-remote host *args:
    scripts/test-remote.sh "$@"

# Hermetic check of the runner itself: a local ssh shim stands in for the host,
# so packing, layout, exit-status propagation and cleanup are exercised with no
# network and no compile. Seconds; safe to run anywhere.
test-remote-selftest:
    bash test/remote-runner-selftest.sh

# Ship this worktree to a build host (default $THEGN_MOBILE_HOST) and run one
# mobile/tools/step.sh step inside `nix develop .#mobile`. Humans/verify only.
[positional-arguments]
mobile-remote host="" step="" *args:
    scripts/mobile-remote.sh "$@"

# Static guard for the androidenv mobile shell (THE-3128): NDK r28+, scoped
# licence/unfree, README versions match flake.nix. Also checks that the mobile
# spike lockfile matches the root Cargo.lock (THE-4399). No nix, no network.
test-mobile-tools:
    python3 -B test/mobile/androidenv_shell_test.py
    python3 -B test/mobile/androidenv_shell_test.py --selftest
    python3 -B test/mobile/spike_lock_parity_test.py
    python3 -B test/mobile/spike_lock_parity_test.py --selftest
    bash test/mobile/step-selftest.sh

# Hermetic evidence-runner checks and the opt-in macOS OCI runtime capture.
# The latter requires an interactive owner-provided output path and runs only
# on the Apple-silicon Mac; see test/macos/README.md.
macos-ondevice-selftest:
    bash test/macos/selftest.sh

[positional-arguments]
macos-ondevice *args:
    bash test/macos/on-device.sh "$@"

# Ship this worktree to an owner-provided Mac and run the native OCI capture
# into a new, timestamped private directory under that user's home.
[positional-arguments]
macos-ondevice-remote host:
    THEGN_REMOTE_CMD='nix develop --command just macos-ondevice "$HOME/spike-evidence/WS05-P0-01-$(date +%F-%H%M%S)"' scripts/test-remote.sh "$@"

# Opt-in local Windows 11 VM (KVM + quickemu from the flake's nixpkgs, state
# under $XDG_DATA_HOME/thegn-dev/windows-vm, never in the repo). `setup`
# downloads Microsoft's ISO and prepares an unattended install that comes up
# with OpenSSH, VS Build Tools, git and rustup; it needs
# THEGN_WINVM_ACCEPT_LICENSES=1 because that is a licence decision. See
# scripts/windows-vm.sh and CONTRIBUTING "Testing on other platforms".
windows-vm-setup:
    scripts/windows-vm.sh setup

# Boot the VM headless and wait until it is provisioned and reachable over ssh.
windows-vm-up:
    scripts/windows-vm.sh up

# Clean guest shutdown (falls back to killing qemu after two minutes).
windows-vm-down:
    scripts/windows-vm.sh down

windows-vm-status:
    scripts/windows-vm.sh status

# Delete the VM and everything under its state dir (ISO, disk, keys).
windows-vm-destroy:
    scripts/windows-vm.sh destroy

# up + test-remote against the VM. With no args, runs the same msvc check and
# test groups as the CI `windows` job; with args, `cargo test -p <crate> [filter]`.
[positional-arguments]
test-windows-vm *args:
    scripts/windows-vm.sh test "$@"

# Run PowerShell device checks in the VM and save transcripts under target/.
[positional-arguments]
test-windows-sandbox *names:
    scripts/windows-vm.sh device "$@"

# Hermetic selection and evidence checks for the Windows device runner.
test-windows-sandbox-selftest:
    bash test/windows-device-runner-selftest.sh

# Formal verification (bounded model checking, CBMC via Kani) of the pure
# color-quantization math in `thegn-proto::termcaps` (the `#[cfg(kani)]`
# proofs). Opt-in and machine-local: needs a one-time `cargo install --locked
# kani-verifier && cargo kani setup`. Deliberately NOT part of `just ci` — Kani's
# bundled CBMC toolchain is non-hermetic and the solve is slow.
#
# The proofs now live in the portable leaf crate, so Kani no longer has to
# build the core's sqlite dependency graph.
verify-kani:
    cargo kani -p thegn-proto

# Live integration tests against the REAL Sprites API (creates + destroys throwaway
# sprites — real cloud spend). Sources SPRITES_TOKEN from .envrc.local. Validates
# the provider exec/fs/checkpoint primitives + the env-provisioning clone path that
# back the transparent sandbox/remote feature. `#[ignore]` so normal `just test`
# skips them.
test-sprite:
    [ -f .envrc.local ] && set -a && . ./.envrc.local && set +a; \
      [ -n "${SPRITES_TOKEN:-}" ] || { echo "SPRITES_TOKEN not set (put it in .envrc.local)" >&2; exit 1; }; \
      cargo test -p thegn-svc --test sprites_live -- --ignored --nocapture

# Live sprite-recycle verification (hosts-as-resources S1/S2): checkpoint
# capture, stale restore-in-place, claimed-delete round trip, bad-checkpoint
# fallback. Real cloud spend; serial (the tests hold the crate env lock).
sprites-live-recycle:
    #!/usr/bin/env bash
    set -euo pipefail
    [ -f .envrc.local ] && . ./.envrc.local
    [ -n "${SPRITES_TOKEN:-}" ] || { echo "SPRITES_TOKEN not set (put it in .envrc.local)" >&2; exit 1; }
    cargo test -p thegn-host --bin thegn live_recycle -- --ignored --nocapture --test-threads=1

# Hermetic end-to-end test against the debug binary.
smoke: build
    #!/usr/bin/env bash
    set -euo pipefail
    ./test/install-plan.sh
    ./test/check-glibc-floor-test.sh
    ./test/make-app.sh
    ./test/dev-tui-plan.sh
    ./test/instance-lifecycle.sh
    ./test/smoke.sh {{quote(bin)}}
    ./test/pty-smoke.sh {{quote(bin)}}

# Release-only first-run gate. Supply the release-configured candidate binary;
# Linux runs it in the release workflow's Ubuntu image, while Darwin runs as the
# unprivileged nobody account so leak cleanup cannot signal unrelated jobs.
[positional-arguments]
release-smoke binary:
    #!/usr/bin/env bash
    set -euo pipefail
    candidate="$1"
    candidate="$(python3 -c 'import os, sys; print(os.path.relpath(os.path.realpath(sys.argv[1]), os.getcwd()))' "$candidate")"
    case "$candidate" in
      /*|..|../*|*/../*|*/..) echo "release-smoke: candidate must be inside the checkout: $candidate" >&2; exit 1 ;;
    esac
    [ -x "$candidate" ] || { echo "release-smoke: candidate is missing or not executable: $candidate" >&2; exit 1; }
    case "$(uname -s)" in
      Linux)
        scripts/check-glibc-floor.sh "$candidate" 2.28
        docker build --file scripts/first-run-smoke.Containerfile --tag thegn-first-run-smoke scripts
        docker run --rm --network none --read-only \
          --tmpfs /run/thegn:rw,nosuid,nodev,size=64m \
          --tmpfs /dev/shm:ro,noexec,nosuid,nodev,size=16m \
          --env THEGN_FIRST_RUN_ROOT=/run/thegn \
          --volume "$PWD:/src:ro" --workdir /src \
          thegn-first-run-smoke "$candidate"
        docker run --rm --network none --read-only \
          --tmpfs /run/thegn:rw,exec,nosuid,nodev,size=64m \
          --tmpfs /dev/shm:ro,noexec,nosuid,nodev,size=16m \
          --env THEGN_FIRST_RUN_ROOT=/run/thegn \
          --volume "$PWD:/src:ro" --workdir /src --entrypoint bash \
          thegn-first-run-smoke test/first-run-smoke-test.sh
        ;;
      Darwin)
        sudo -u nobody -- bash scripts/first-run-smoke.sh "$candidate"
        sudo -u nobody -- bash test/first-run-smoke-test.sh
        ;;
      *)
        echo "release first-run smoke supports Linux and macOS" >&2
        exit 1
        ;;
    esac

# Sandbox integration tests: require podman (or docker) to be available.
# They run under `cargo test`, not nextest: nextest forces THEGN_SANDBOX_BACKEND=none
# (.config/nextest.toml). Without PODMAN_E2E_FORCE=1 every podman test skips (UNSUPPORTED).
# The recipes set it when podman is found; set it yourself to make them fail when podman is missing.
sandbox-e2e: build
    @if command -v podman >/dev/null 2>&1; then \
      echo "sandbox-e2e: podman found, running integration tests"; \
      PODMAN_E2E_FORCE=1 cargo test -p thegn-core -- sandbox; \
    elif [ "${PODMAN_E2E_FORCE:-}" = "1" ]; then \
      echo "sandbox-e2e: PODMAN_E2E_FORCE=1 but podman not found"; exit 1; \
    else \
      echo "sandbox-e2e: podman not found, skipping (set PODMAN_E2E_FORCE=1 to fail on missing)"; \
    fi


# DB audit trail — Tier 1, no podman. Only the CI `sandbox-e2e` job calls this
# (`just test` already runs these tests in the workspace suite); `--workspace`
# keeps the same feature resolution as that run.
sandbox-e2e-db:
    cargo nextest run --workspace --no-tests=fail -E 'package(thegn-core) & test(/db::tests::container_events/)'

# Full podman-backed suite (Tier 2). Discovers podman and exits cleanly if absent.
sandbox-e2e-full: build
    @if command -v podman >/dev/null 2>&1; then \
      echo "sandbox-e2e-full: podman found, running Tier 2 tests"; \
      PODMAN_E2E_FORCE=1 cargo test -p thegn-core \
        --test sandbox_lifecycle \
        --test sandbox_credentials \
        --test sandbox_health \
        --test sandbox_network_policy \
        --test sandbox_audit \
        --test sandbox_profile \
        --test devcontainer_e2e; \
    elif [ "${PODMAN_E2E_FORCE:-}" = "1" ]; then \
      echo "sandbox-e2e-full: PODMAN_E2E_FORCE=1 but podman not found"; exit 1; \
    else \
      echo "sandbox-e2e-full: podman not found — skipping Tier 2 tests"; \
    fi

# THE-307 security gate; requires Linux, bwrap, and working user namespaces.
# The sealed-home bwrap tests are required too.
security-e2e:
    THEGN_REQUIRE_SECURITY_TESTS=1 cargo nextest run -p thegn-host --test security_e2e --test stage_worker_commit_e2e
    THEGN_REQUIRE_SECURITY_TESTS=1 cargo nextest run -p thegn-host --test lead_native_acceptance_process -E 'test(lead_wake_guest_hides_both_state_roots_and_keeps_registered_repo_read_only)'
    THEGN_REQUIRE_SECURITY_TESTS=1 cargo nextest run -p thegn-core --test sandbox_sealed_home -E 'test(real_bwrap_sealed_) | test(user_gnupg_mount_never_reaches_a_sealed_argv)'
    THEGN_REQUIRE_SECURITY_TESTS=1 cargo nextest run -p thegn-core --test sandbox_audit -E 'test(sealed_bwrap_)'

# Registry of user-namespace / confinement suites (test/userns-e2e.d/*.sh); each
# exits 0 (pass), 77 (skip) or another status (fail). Dispatch/nightly only: a
# step of the `security-e2e` CI job, never a pull-request gate. Set
# THEGN_REQUIRE_SECURITY_TESTS=1 to make a skip fail.
sandbox-userns-e2e:
    ./test/userns-e2e.sh

# Opt-in adversarial runtime probes for the local bwrap and OCI backends.
# TMPDIR must be outside /tmp because the sandboxes mount a private /tmp.
# THEGN_REQUIRE_SECURITY_TESTS makes an absent required backend fail the run.
sandbox-redteam:
    #!/usr/bin/env bash
    set -uo pipefail
    : "${TMPDIR:?set TMPDIR to a writable directory outside /tmp}"
    image='docker.io/alpine/git@sha256:e4b3f90659bd0bb4f68a3ebbefe976ec5d7b65e9297ec7f11448ecb876b719ec'
    # Pull during setup, outside the network-none probes. Tests then exercise policy against a cached digest.
    setup_status=0
    docker pull "$image" || setup_status=1
    if [[ "$(uname -s)" == Darwin ]]; then
      podman pull "$image" || setup_status=1
      if command -v colima >/dev/null 2>&1; then
        export THEGN_SANDBOX_REDTEAM_COLIMA_SOCKET="unix://$HOME/.colima/default/docker.sock"
        colima status || setup_status=1
        docker -H "$THEGN_SANDBOX_REDTEAM_COLIMA_SOCKET" pull "$image" || setup_status=1
      fi
    fi
    printf 'attack\tbackend\tprofile\texpected\tactual\tresult\n'
    THEGN_SANDBOX_REDTEAM=1 THEGN_REQUIRE_SECURITY_TESTS=1 cargo test -p thegn-host --test sandbox_redteam_bwrap -- --nocapture
    bwrap_status=$?
    THEGN_SANDBOX_REDTEAM=1 THEGN_REQUIRE_SECURITY_TESTS=1 cargo test -p thegn-host --test sandbox_redteam_oci -- --nocapture
    oci_status=$?
    printf 'target\tbwrap\t%s\n' "$bwrap_status"
    printf 'target\toci\t%s\n' "$oci_status"
    printf 'setup\timage-pull\t%s\n' "$setup_status"
    [[ "$setup_status" -eq 0 && "$bwrap_status" -eq 0 && "$oci_status" -eq 0 ]]

# Same, but against the built Nix package (verifies the wrapper + injected deps).
smoke-pkg:
    ./test/smoke.sh "$(nix build .#default --no-link --print-out-paths)/bin/thegn"

# --- run / install --------------------------------------------------------

# Run a subcommand against the debug build, e.g. `just run list`. Throwaway state (scripts/thegn-debug.sh).
run *args: build
    THEGN_DEBUG_BIN="{{bin}}" "$PWD/scripts/thegn-debug.sh" {{args}}

# Build and run the native host locally in an isolated state root.
# Do not override XDG_RUNTIME_DIR: masks and the control-socket guard key off the env runtime dir.
start name="dev": build
    base="$HOME/.thegn-{{name}}"; state="$base/state"; run="$base/run"; pidfile="$run/thegn.pid"; mkdir -p "$state" "$run" "$base/home" "$base/config" "$base/dir"; \
      . "$PWD/test/lib/instance.sh"; INST_STATE="$state" inst_restart "$pidfile" $$ || exit 1; exec env \
      "THEGN_ALACRITTY_CONFIG=$PWD/config/alacritty.toml" \
      "HOME=$base/home" \
      "THEGN_CONFIG_DIR=$base/config" \
      "THEGN_DIR=$base/dir" \
      "XDG_STATE_HOME=$state" \
      "THEGN_STATE_DIR=$state" \
      "THEGN_NO_MIGRATE=1" \
      "{{bin}}"

# Alias for `start`.
attach: start

# Install the latest published release (or `just clean-install-check --tag TAG`)
# into clean podman containers (ubuntu, debian, fedora, musl) and smoke-test it.
clean-install-check *args:
    bash test/clean-install-check.sh {{args}}

# Start the DEV instance with the DEBUG build and its own state (~/.thegn-devel-debug): a debug build refuses the dev instance's root, which `just live` runs. The first launch writes ~/.config/thegn-dev/overlay.toml with instance keys (dev ports shifted, secrets not copied) over the shared stable config. See `thegn help two-instances`.
devel: build
    exec env THEGN_DEVEL_BIN="{{bin}}" "$PWD/scripts/devel-launch.sh" --debug

# Print the dev instance's environment as `export` lines (no side effects), for
# scripts. For CLI calls use `thegn-dev`; `thegn` on PATH stays stable.
devel-env:
    @"$PWD/scripts/devel-launch.sh" --print-env

# Print a desktop entry for the dev instance (writes nothing)
devel-desktop:
    @"$PWD/scripts/devel-launch.sh" --desktop-entry

test-devel-launch:
    bash test/devel-launch-test.sh

# Install the repo's lint and format tools (.#lint-tools) into <state_dir>/nix/profile. Workers whose
# XDG_STATE_HOME is <state_dir> then find them after their login shell resets PATH.
pipeline-tools state_dir:
    @case "{{state_dir}}" in /*) ;; *) echo "pipeline-tools: give the agents' absolute XDG_STATE_HOME"; exit 2;; esac
    mkdir -p "{{state_dir}}/nix"
    nix build ".#lint-tools" --profile "{{state_dir}}/nix/profile"

# Show what a worker's login shell resolves for the lint tools, given its XDG_STATE_HOME.
pipeline-tools-check state_dir:
    @env -i HOME="$HOME" USER="$USER" XDG_STATE_HOME="{{state_dir}}" bash -lc 'for t in treefmt shellcheck yamllint taplo rustfmt shfmt; do printf "%s: %s\n" "$t" "$(command -v "$t" || echo MISSING)"; done'

test-sprites-exec-repro:
    python3 -B test/sprites_exec_repro_test.py

# Headless terminal-capability matrix: run `thegn doctor` under a set of
# degraded environments (each a clean `env -i`, so the outer terminal's
# COLORTERM / TERM_PROGRAM can't leak in and mask a degradation) and assert the
# resolved color depth + glyph level match what each terminal should get. Proves
# the graceful-degradation layer (`thegn_core::termcaps`) end to end without a
# tty, complementing the pure unit tests. For the real rendered proof, launch
# `just start-term` under a degraded TERM (e.g. `TERM=xterm LANG=C`).
term-check: build
    #!/usr/bin/env bash
    set -euo pipefail
    bin="{{bin}}"
    tmp="$(mktemp -d)"; trap 'rm -rf "$tmp"' EXIT
    base=(PATH="$PATH" HOME="$tmp" XDG_STATE_HOME="$tmp/state" XDG_CONFIG_HOME="$tmp/cfg")
    fail=0
    # check <name> <want-color> <want-glyph> <env...>
    check() {
      local name="$1" ec="$2" eg="$3"; shift 3
      local out; out="$(env -i "${base[@]}" "$@" "$bin" doctor 2>&1)"
      local caps color glyph
      caps="$(printf '%s\n' "$out" | sed -n '/Resolved capabilities/,/Summary/p')"
      # Consume the whole stream: under `pipefail`, an early awk exit can send
      # SIGPIPE to printf and turn a correct capability result into exit 141.
      color="$(printf '%s\n' "$caps" | awk '/^  color / && !found {print $2; found=1}')"
      glyph="$(printf '%s\n' "$caps" | awk '/^  glyphs / && !found {print $2; found=1}')"
      if [ "$color" = "$ec" ] && [ "$glyph" = "$eg" ]; then
        printf '  PASS  %-11s color=%-10s glyphs=%s\n' "$name" "$color" "$glyph"
      else
        printf '  FAIL  %-11s color=%s (want %s)  glyphs=%s (want %s)\n' \
          "$name" "$color" "$ec" "$glyph" "$eg"; fail=1
      fi
    }
    echo "terminal-capability matrix (thegn doctor, clean env):"
    check kitty      truecolor  full  TERM=xterm-kitty COLORTERM=truecolor LANG=en_US.UTF-8
    check bare       16-color   ascii TERM=xterm LANG=C
    check no-color   monochrome full  TERM=xterm-kitty COLORTERM=truecolor NO_COLOR=1 LANG=en_US.UTF-8
    check 256color   256-color  basic TERM=xterm-256color LANG=en_US.UTF-8
    check glyph=asci truecolor  ascii TERM=xterm-kitty COLORTERM=truecolor LANG=en_US.UTF-8 THEGN_THEME_GLYPHS=ascii
    check color=16   16-color   full  TERM=xterm-kitty COLORTERM=truecolor LANG=en_US.UTF-8 THEGN_THEME_COLOR=16
    if [ "$fail" = 0 ]; then echo "term-check: all green"; else echo "term-check: MISMATCH"; exit 1; fi

# Point THIS repo (all its worktrees) at a sandbox backend / managed-sandbox
# provider. Writes a per-repo `.thegn.toml` overlay at the main worktree.
# Existing overlays are replaced only when absent or byte-for-byte equal to a
# backend value generated here. Hand-written overlays are refused by design;
# only generated overlays apply, so unrelated content must be edited by hand.
# The stdlib script serializes Sprites config writes with thegn's
# config-writer lock, generation-checks both destinations, fsyncs installs and
# restores the prior global config if the overlay install fails.
# Empty `backend` is a no-op. To revert the overlay, remove it from the main
# checkout (`rm "$(git rev-parse --show-toplevel)/.thegn.toml"`).
_apply-backend backend="":
    if [ -n "{{backend}}" ]; then python3 -B "{{justfile_directory()}}/scripts/apply_backend.py" "{{backend}}"; fi

# Opt-in: run the scripted demo (needs muse, git and a built release binary; see test/demo/README.md).
demo-script *args:
    bash test/demo/demo.sh {{args}}

# Post-process a Muse/asciinema capture with the checked-in overlay recipe.
demo-postprocess *args:
    python3 test/demo/postprocess.py {{args}}

# Opt-in: capture the hero clip in a clean room (muse, git, network for the OSS clone; see test/demo/README.md).
demo-hero *args:
    env -i PATH="$PATH" HOME="$HOME" THEGN_BIN="${THEGN_BIN:-}" bash -p test/demo/hero-capture.sh {{args}}

# Render a hero capture to captioned MP4 + WebM + GIF (ffmpeg/ffprobe; agg for .cast input).
demo-hero-render *args:
    python3 test/demo/hero.py {{args}}

# Hermetic: validate the demo steps file and driver WITHOUT launching thegn or muse.
demo-script-check:
    python3 -B test/demo/check_demo.py --selftest
    python3 -B test/demo/check_demo.py
    python3 -B test/demo/postprocess.py --selftest
    python3 -B test/demo/hero.py --selftest

# Hermetic: validate the checked-in launch stills and social preview.
demo-media-check:
    python3 -B scripts/check-demo-media.py

# Dogfood the local merge queue (the fold-actor): same isolated state root as
# `start`, but with `[merge_queue]` switched on via --set overrides (no daily
# config edit needed). Folds eligible worktree branches into the target branch
# with a compile gate; Super+K → "Integrate" / "Merge queue", or it auto-drains
# ~5s after an agent finishes. Override the gate with `gate='just test'` etc.
# Do not override XDG_RUNTIME_DIR: masks and the control-socket guard key off the env runtime dir.
start-mq name="dev" gate="cargo build --workspace": build
    base="$HOME/.thegn-{{name}}"; state="$base/state"; run="$base/run"; pidfile="$run/thegn.pid"; mkdir -p "$state" "$run" "$base/home" "$base/config" "$base/dir"; \
      . "$PWD/test/lib/instance.sh"; INST_STATE="$state" inst_restart "$pidfile" $$ || exit 1; exec env \
      "THEGN_ALACRITTY_CONFIG=$PWD/config/alacritty.toml" \
      "HOME=$base/home" \
      "THEGN_CONFIG_DIR=$base/config" \
      "THEGN_DIR=$base/dir" \
      "XDG_STATE_HOME=$state" \
      "THEGN_STATE_DIR=$state" \
      "THEGN_NO_MIGRATE=1" \
      "{{bin}}" --set merge_queue.enabled=true \
              --set 'merge_queue.gate_command={{gate}}' \
              --set merge_queue.regenerate_command="cargo update --workspace"

# Build and open the native host in a fresh ghostty window with the FULL
# dev/debug/profiling toolchain wired up. ghostty runs a hermetic, perf-tuned
# profile (config/ghostty.config: --config-default-files=false keeps your
# personal ghostty config out): no decorations/scrollback/URL-detection, vsync
# off for minimum input-to-present latency, and a dedicated single-instance
# process so the pidfile + `pgrep -n thegn` + SIGUSR2 drill all hit it. Plus:
#   - binary built with the `profiling` feature → SIGUSR2 flamegraph capture
#     (kill -USR2 once to start sampling, again to dump);
#   - every instrumentation channel on: startup waterfall + frame + hydrate +
#     perf logs land in $XDG_STATE_HOME/thegn/logs/thegn.log, and the
#     runtime self-profiler rollup is enabled (THEGN_PERF=1);
#   - state stays isolated per instance (~/.thegn-<name>).
# NOTE: this is a DEBUG binary (~2.5x slower than release), so read the
# flamegraph/perf rollup for structure & relative cost — for absolute timings
# use the release-grade `just bench` / `just bench-idle` harnesses.
# Optional `backend=` flips THIS repo's worktrees onto a sandbox backend /
# managed provider (e.g. `just start-term dev backend=sprites`) — see
# `_apply-backend`. Empty (the default) leaves config untouched.
start-term name="dev" backend="": build-profiling (_apply-backend backend)
    base="$HOME/.thegn-{{name}}"; state="$base/state"; run="$base/run"; pidfile="$run/thegn.pid"; mkdir -p "$state" "$run" "$base/home" "$base/config" "$base/dir"; \
      if [ -f "$PWD/.envrc.local" ]; then set -a; . "$PWD/.envrc.local"; set +a; fi; \
      . "$PWD/test/lib/instance.sh"; INST_STATE="$state" inst_restart "$pidfile" || exit 1; \
      echo "profiler: 'kill -USR2 \$(pgrep -n thegn)' to start sampling, again to dump → $state/thegn/profiles/"; \
      echo "logs: $state/thegn/logs/thegn.log (startup waterfall + frame/hydrate/perf)"; \
      echo "bridge: $([ -x "$PWD/target/debug/thegn-musl" ] && echo "present (reverse tunnel :8484 live)" || echo "MISSING — run 'just bridge'; the nix-cache :8484 tunnel is disabled")"; \
      {{ _detach }} \
      command -v ghostty >/dev/null 2>&1 || { echo "start-term needs 'ghostty' on PATH (this recipe launches a dedicated window; use 'just start' for the current terminal)" >&2; exit 1; }; \
      _detach ghostty --config-default-files=false --config-file="$PWD/config/ghostty.config" -e sh -lc \
      'pidfile="$1"; lib="$2"; shift 2; . "$lib"; inst_record "$pidfile" $$ || exit 1; exec env "$@"' \
      sh "$pidfile" "$PWD/test/lib/instance.sh" \
      "HOME=$base/home" \
      "THEGN_CONFIG_DIR=$base/config" \
      "THEGN_DIR=$base/dir" \
      "XDG_STATE_HOME=$state" \
      "THEGN_STATE_DIR=$state" \
      "SPRITES_TOKEN=${SPRITES_TOKEN:-}" \
      "THEGN_LOG=info,thegn::frame=debug,thegn::hydrate=debug,thegn::perf=debug" \
      "THEGN_PERF=1" \
      "{{bin}}"

# Same dev/profiling/instrumentation rig as `start-term`, but a RELEASE binary —
# the daily-driver launcher. `start-term` stays debug for fast `cargo watch`
# rebuilds (`just dev-tui`); this gets the ~2.5x release speedup while keeping
# every log channel + the SIGUSR2 flamegraph profiler on, so live perf readings
# (frame render_ms, the thegn::perf rollup, idle CPU) reflect real shipped cost
# instead of the debug penalty. Use this to inhabit thegn all day.
# LOGGING IS MAXED OUT here for crash diagnosis: THEGN_LOG=debug globally with
# all thegn crates at trace → $logs/thegn.log, RUST_BACKTRACE=full, and the
# host's stderr (where panics print, normally swallowed when the ghostty window
# closes on a crash) is captured to $logs/stderr.log. After a crash, read
# stderr.log first (the panic + backtrace), then thegn.log for the lead-up.
# Optional `backend=` flips THIS repo's worktrees onto a sandbox backend /
# managed provider before launch — `just start-term-release backend=sprites`
# dogfoods the thegn repo onto sprites (auto-scaffolds the global
# `[env.sprites]`; needs the `sprite` CLI + SPRITES_TOKEN). Also accepts a real
# sandbox backend: podman|docker|bwrap|systemd|none. Affects ONLY this repo (a
# `.thegn.toml` overlay at the main worktree); empty leaves config untouched.
# See `_apply-backend` for the full mechanics.
start-term-release name="dev" backend="": release-profiling (_apply-backend backend)
    base="$HOME/.thegn-{{name}}"; state="$base/state"; run="$base/run"; pidfile="$run/thegn.pid"; logs="$state/thegn/logs"; mkdir -p "$state" "$run" "$logs" "$base/home" "$base/config" "$base/dir"; \
      if [ -f "$PWD/.envrc.local" ]; then set -a; . "$PWD/.envrc.local"; set +a; fi; \
      . "$PWD/test/lib/instance.sh"; INST_STATE="$state" inst_restart "$pidfile" || exit 1; \
      : "ROTATE the release daemon + detached pane shells before relaunch — otherwise the persisted daemon reattaches OLD-binary pane sessions and a rebuild is never reflected (the 'restarted but still bwrap/sh-5.3' trap)."; \
      inst_rotate_scoped "$state"; \
      echo "profiler: 'kill -USR2 \$(pgrep -n thegn)' to start sampling, again to dump → $state/thegn/profiles/"; \
      echo "logs: $logs/thegn.log (full trace: startup/frame/hydrate/perf + every crate) + $logs/stderr.log (panic message + full backtrace)"; \
      echo "sprites token: $([ -n "${SPRITES_TOKEN:-}" ] && echo "loaded (len ${#SPRITES_TOKEN})" || echo "NOT set — sprites envs will halt; put SPRITES_TOKEN in .envrc.local")"; \
      echo "bridge: $([ -x "$PWD/target/release/thegn-musl" ] && echo "present (reverse tunnel :8484 live)" || echo "MISSING — run 'just bridge'; the nix-cache :8484 tunnel is disabled")"; \
      {{ _detach }} \
      command -v ghostty >/dev/null 2>&1 || { echo "start-term-release needs 'ghostty' on PATH (this recipe launches a dedicated window; use 'just start' for the current terminal)" >&2; exit 1; }; \
      _detach ghostty --config-default-files=false --config-file="$PWD/config/ghostty.config" -e sh -lc \
      'pidfile="$1"; errlog="$2"; lib="$3"; shift 3; . "$lib"; inst_record "$pidfile" $$ || exit 1; exec env "$@" 2>"$errlog"' \
      sh "$pidfile" "$logs/stderr.log" "$PWD/test/lib/instance.sh" \
      "HOME=$base/home" \
      "THEGN_CONFIG_DIR=$base/config" \
      "THEGN_DIR=$base/dir" \
      "XDG_STATE_HOME=$state" \
      "THEGN_STATE_DIR=$state" \
      "SPRITES_TOKEN=${SPRITES_TOKEN:-}" \
      "RUST_BACKTRACE=full" \
      "THEGN_LOG=debug,thegn=trace,thegn_core=trace,thegn_svc=trace" \
      "THEGN_PERF=1" \
      "$PWD/target/release/thegn"

# The DEV instance from this checkout: builds a release binary (`--features profiling`, private
# cache target/live-cache) only when the build inputs changed since the last `just live`,
# including uncommitted edits, installs it to ~/.thegn-devel/bin/thegn, and starts the dev
# instance (own state, database, config dir ~/.config/thegn-dev, THEGN_DIR). Only the previous
# dev UI is restarted. The dev daemon keeps running (pass --restart-daemon to replace it; that
# ends every dev pane). The stable instance is installed by Nix/home-manager and is never
# touched. Log level, rotation size (MiB) and file count as before:
#   just live trace             # firehose, same 120 MB ceiling
#   just live debug 5 2         # 15 MB ceiling
# Inside a thegn pane it opens a new window (alacritty); --here starts it in the pane.
# See `thegn help two-instances`.
[positional-arguments]
live level="info" size_mb="20" files="5" *flags:
    a="$1"; b="$2"; c="$3"; shift 3; python3 -B scripts/dev_live.py --level "$a" --size-mb "$b" --files "$c" "$@"

# What `just live` would do (build needed or not, paths, running dev daemons); changes nothing.
[positional-arguments]
live-plan level="info" size_mb="20" files="5" *flags:
    a="$1"; b="$2"; c="$3"; shift 3; python3 -B scripts/dev_live.py --plan --level "$a" --size-mb "$b" --files "$c" "$@"

# Update an instance from a verified GitHub release or a source build. No target
# prints stable/dev/latest versions. `just update stable [VERSION|latest]
# [--dry-run] [--force] [--no-attest] [--rollback]` swaps ~/.local/lib/thegn/thegn
# atomically (previous kept as thegn.prev). Afterwards the instance's daemon is
# restarted (prompt; --yes skips, --no-launch skips the relaunch) so a newer DB
# schema can migrate. `just update dev [release[=VERSION]|main|checkout|<branch>]` installs via
# scripts/dev_live.py --prebuilt; source targets build on the remote Mac first
# (THEGN_REMOTE_BUILD) and compile locally only after an explicit yes. Extra
# args (--level debug ...) pass through to dev_live.py --install-only. Release
# updates reuse verified archives; --from-file accepts an archive with its sidecar.
# See docs/just-recipes.md.
[positional-arguments]
update target="" *args:
    python3 -B scripts/update_instance.py "$@"

# `just update` helper tests; no network, no real home.
test-update-instance:
    python3 -B test/update_instance_test.py

# Offline checks for authenticated CI and contributor bootstrap artifacts.
test-bootstrap:
    bash test/ci-runner-setup-test.sh
    bash test/setup-macos-test.sh

# Live Vercel Sandbox run (spends money; plan-only without flags). Not in ci/smoke.
[positional-arguments]
vercel-live *args:
    bash test/vercel-live.sh "$@"

# `just live` helper tests; no Cargo, no launch, no real home.
test-dev-live:
    python3 -B test/dev_live_test.py

# The agent PreToolUse guard that refuses an unquoted heredoc whose body would
# execute `$(...)`/backticks (.claude/settings.json). Pure; no Cargo.
test-heredoc-guard:
    python3 -B test/heredoc_guard_test.py

# Real tiny Cargo fixtures exercise Git-only invalidation and linked-worktree
# freshness without rebuilding the application.
test-build-metadata:
    python3 -B test/build_metadata_test.py

# `bin` follows CARGO_TARGET_DIR and smoke refuses a binary from another commit
# (THE-3101). Needs just and git; builds nothing.
test-justfile-bin:
    bash test/justfile-bin-test.sh

# The GUI fixture and web-demo harnesses must not pass the caller's THEGN_*, git
# or credential variables to their children, also under a bash without
# `compgen` (THE-3774). Stub binaries; builds and starts nothing.
test-env-scrub:
    bash test/env-scrub-test.sh

# The fold's regenerate dispatcher routes each conflicted path to its generator
# and refuses unknown paths (THE-4527). Stub cargo/python3; builds nothing.
test-fold-regenerate:
    bash test/fold-regenerate-test.sh

# Nix package identity and license metadata drift regression; pure Python.
test-nix-metadata:
    python3 -B test/nix_metadata_test.py

# Dev-shell compile-cache env: sccache stays wired, CARGO_INCREMENTAL is not
# forced off (THE-4233). Static read of flake.nix; pure Python.
test-devshell-env:
    python3 -B test/devshell_env_test.py

# The remote-parity TUI probe drives a real pty; every child gets a throwaway
# HOME, config and state so the owner's thegn is never written. Pure Python.
# The self-test drives a real daemon, so it builds first and names the fresh
# binary (THE-3115); without THEGN_BIN it fell back to a `thegn` on PATH.
test-remote-parity-selftest: build
    bash test/remote-parity-startup-test.sh
    python3 -B test/remote_parity_driver_test.py
    THEGN_BIN="{{bin}}" test/remote-parity.sh --self-test

test-remote-parity-tui:
    python3 -B test/remote_parity_tui_test.py

# Backend overlay preservation regression; uses throwaway Git + HOME fixtures.
test-apply-backend:
    python3 -B test/apply_backend_test.py

# Supply-chain policy: every external GitHub Action is pinned to an immutable
# commit SHA, recursively through local composite actions. Also check sandbox
# publication authority, input handling, generation binding, and receipt rules.
# Pure local checks; no Cargo or network. Also self-test the local act guard.
test-action-pins:
    python3 -B test/action_pin_test.py
    python3 -B .github/scripts/sandbox-image-receipt.py self-test
    python3 -B .github/scripts/sandbox-image-receipt.py check-workflow
    python3 -B test/act_guard.py --self-test

# THE-789: the nextest isolate-state setup script tolerates /tmp churn.
# Pure; no Cargo.
test-nextest-setup:
    python3 -B test/nextest_setup_test.py

# THE-4212: THEGN_GATE_TIMINGS=1 adds clippy/nextest timing flags and the
# nextest `gate` profile only when set. `just --dry-run`; no Cargo.
test-gate-timings:
    python3 -B test/gate_timings_test.py

# THE-421/THE-424: release admission policy (.github/workflows) and
# packaging/release.py archive-limit regressions. Pure Python; no Cargo/network.
test-packaging:
    python3 -B -m unittest discover -s packaging/tests -p 'test_*.py'

# Read-only checkout-hook regression; intentionally runs before the Rust suite
# and uses only throwaway repositories, isolated Git config, and XDG state.
test-the429:
    binary="${THEGN_TEST_BINARY:-}"; if [ -z "$binary" ] && [ -x "${CARGO_TARGET_DIR:-target}/release/thegn" ]; then binary="${CARGO_TARGET_DIR:-target}/release/thegn"; fi; if [ -z "$binary" ]; then echo "THE-429 native fixture: missing compiled binary; set THEGN_TEST_BINARY for the final native gate" >&2; else binary="$(realpath -- "$binary")"; echo "THE-429 native fixture: selected $binary"; fi; THEGN_TEST_BINARY="$binary" python3 -B test/the429_checkout_hooks.py

# Merge-base pre-push guard integration fixtures using temporary Git repositories.
test-the3201:
    python3 -B test/the3201_pre_push_guard.py

# Regenerate THIRD_PARTY_NOTICES.md from `cargo metadata --all-features --locked --offline`
# (commit the result; the release workflow copies it into the release assets).
third-party-notices:
    python3 -B scripts/third_party_notices.py

# Same output without cargo: licences come from Cargo.lock plus the extracted crate
# manifests in the local cargo registry cache. Use it where `cargo metadata` cannot
# run; the builder's `just third-party-notices` stays the authoritative run.
third-party-notices-from-lock:
    python3 -B scripts/third_party_notices.py --from-lock

# Fail when THIRD_PARTY_NOTICES.md is stale against Cargo.lock (needs cargo and a warm
# registry cache). Not part of `just test`; the nightly deps-audit job runs it, and the
# release workflow's completions job runs the same check on the admitted commit.
third-party-notices-check:
    python3 -B scripts/third_party_notices.py --check

# Hermetic test for the notices generator; pure Python, no Cargo.
test-third-party-notices:
    python3 -B test/third_party_notices_test.py

# Regenerate config/config.toml.example from config/example/*.toml (commit both).
config-example:
    python3 -B scripts/gen_config_example.py

# Hermetic test for the config example generator; pure Python.
test-config-example:
    python3 -B test/gen_config_example_test.py

# Install/update the native thegn host onto your PATH (standalone, non-Nix):
# builds release artifacts, installs `tg` as the dedicated alacritty launcher,
# `tg-tui` for the current terminal window, and the direct `thegn`
# native-host binary. Pass a bindir to override the default (~/.local/bin),
# e.g. `just operator-install ~/bin`. This is a source-based OPERATOR install of the stable
# entry point, not part of the dev workflow: `just live` is the dev instance and
# `just update stable` installs a verified release.
operator-install *bindir:
    ./install.sh {{bindir}}

# Enter the dev shell (default), or `just dev tui` for the auto-refreshing
# sandboxed TUI (see `dev-tui`).
dev what="shell":
    {{ if what == "tui" { "just dev-tui" } else { "nix develop" } }}

# Auto-refreshing native host TUI (also reachable as `just dev tui`). Watches
# Rust crates and, on every save, rebuilds/relaunches a fresh ghostty running the
# repo-local host. Runs once immediately; Ctrl-C stops the watcher.
# The watch set is scoped to source dirs, so build outputs don't retrigger it.
dev-tui name="dev":
    cargo watch -w crates -s "just start-term {{name}}"

# Remove build artifacts.
clean:
    cargo clean
    rm -f result result-*

# Remove the AUXILIARY target subtrees while keeping the warm `debug`/`release`
# build. `just coverage`, `just check-cross` and `just doc` each leave a whole
# second/third crate graph behind, and nothing ever reaps them: measured on this
# repo (2026-08-26) `target/` was 33G, of which llvm-cov-target 2.8G,
# x86_64-pc-windows-gnu 1.7G, aarch64-apple-darwin 307M, doc 272M and
# advisory-dbs 48M — ~5.1G of gate leftovers on a tree nobody thinks of as dirty.
# `cargo clean` would take the 28G you actually want to keep; this takes only
# what a gate regenerates from scratch anyway.
clean-aux:
    #!/usr/bin/env bash
    set -euo pipefail
    target="${CARGO_TARGET_DIR:-target}"
    [ -d "$target" ] || { echo "clean-aux: no $target/"; exit 0; }
    before=$(du -sb "$target" | cut -f1)
    # Cross-compilation trees are any <target>/<triple>/ dir; the rest are the
    # named gate outputs. `debug/` and `release/` are never touched.
    for d in llvm-cov llvm-cov-target coverage doc advisory-dbs package; do
      rm -rf "${target:?}/$d"
    done
    for d in "$target"/*-*-*/; do
      [ -d "$d" ] && rm -rf "$d"
    done
    after=$(du -sb "$target" | cut -f1)
    echo "clean-aux: reclaimed $(( (before - after) / 1024 / 1024 )) MiB from $target/"

# THE-1837: read-only report of the Cargo provenance of the current target dir
# (toolchain, wrapper, sccache stats, newest thegn-core artifact hash, and whether its
# dep-info names this checkout, including omitted current core sources). Opt-in; not
# part of `just ci`. Pass --strict to fail on foreign or incomplete dep-info.
cargo-provenance *args:
    bash test/cargo-provenance.sh {{args}}

# Hermetic fixture test for the provenance script; Python 3 + Bash, no Cargo.
test-cargo-provenance:
    python3 -B test/cargo_provenance_test.py

# Real Cargo A→B→A worktree provenance probe. Run through the Mac build bridge.
cargo-worktree-provenance:
    python3 -B test/cargo_worktree_provenance.py

# --- release artifacts -------------------------------------------------------

# Render every currently active package-manager input from synthetic, local
# release archives. This is a pure rehearsal: no project binary, network,
# credential, package manager, or live thegn state directory is touched.
release-package-dry-run tag:
    #!/usr/bin/env bash
    set -euo pipefail
    tag_arg="{{tag}}"; tag="${tag_arg#tag=}"
    tmp="$(mktemp -d)"; trap 'rm -rf "$tmp"' EXIT
    assets="$tmp/assets"; stage="$tmp/stage"; output="$tmp/output"
    mkdir -p "$assets" "$stage"
    cp LICENSE-MIT LICENSE-APACHE README.md "$stage/"
    printf '#!/bin/sh\nexit 0\n' >"$stage/thegn"
    printf '#!/bin/sh\nexit 0\n' >"$stage/thegn-musl"
    chmod +x "$stage/thegn" "$stage/thegn-musl"
    for target in x86_64-unknown-linux-gnu x86_64-unknown-linux-musl aarch64-apple-darwin; do
      stem="thegn-$tag-$target"
      (cd "$stage" && tar czf "$assets/$stem.tar.gz" thegn thegn-musl LICENSE-MIT LICENSE-APACHE README.md)
      (cd "$assets" && shasum -a 256 "$stem.tar.gz" >"$stem.sha256")
    done
    python3 packaging/release.py validate --tag "$tag" --assets-dir "$assets"
    python3 packaging/release.py render --tag "$tag" --assets-dir "$assets" --output-dir "$output"
    for path in homebrew/thegn.rb aur/PKGBUILD nfpm/thegn-deb.yaml nfpm/thegn-rpm.yaml; do
      test -s "$output/$path" || { echo "dry-run output is missing $path" >&2; exit 1; }
    done
    ! grep -R -E 'REPLACE_WITH_|@@[A-Z][A-Z0-9_]*@@|thegn-dev|\.SRCINFO' "$output"
    echo "release-package-dry-run: ok ($tag)"

# Validate and render a directory populated with real release archives and
# their companion `<stem>.sha256` files. Output remains temporary; this recipe
# is a rehearsal and never publishes or mutates the supplied assets.
release-package-validate tag assets:
    #!/usr/bin/env bash
    set -euo pipefail
    tag_arg="{{tag}}"; tag="${tag_arg#tag=}"
    assets_arg="{{assets}}"; assets="${assets_arg#assets=}"
    tmp="$(mktemp -d)"; trap 'rm -rf "$tmp"' EXIT
    python3 packaging/release.py validate --tag "$tag" --assets-dir "$assets"
    python3 packaging/release.py render --tag "$tag" --assets-dir "$assets" --output-dir "$tmp/output"
    echo "release-package-validate: ok ($tag)"

# Build the release archive + checksum for THIS machine's target, with the
# workflow's archive layout and feature set. This does not reproduce the CI build:
# a Nix-shell Linux build may use a /nix/store ELF interpreter and therefore runs
# only on this host. Use `just release-verify <tag> host_only=1` to rehearse its
# archive layout while allowing that host-only finding.
# `cargo build --release --locked -p thegn-host --bin thegn --target <t>`, then a
# tar.gz with the binary at the ROOT (no leading directory — the Homebrew formula
# does `bin.install "thegn"`), plus `<archive>.sha256` holding `shasum -a 256`
# output. The checksum filename deliberately has no `.tar.gz` infix, matching the
# action and what RELEASING.md tells users to verify.
# Output lands in target/release-artifacts/.
#   just release-artifacts v<workspace version>
release-artifacts tag:
    #!/usr/bin/env bash
    set -euo pipefail
    target="$(rustc -vV | sed -n 's|host: ||p')"
    archive="thegn-{{tag}}-$target"
    out="$PWD/target/release-artifacts"
    echo "building ${archive}…"
    cargo build --release --locked -p thegn-host --bin thegn --features iroh --target "$target"
    rm -rf "$out/stage"; mkdir -p "$out/stage"
    cp "${CARGO_TARGET_DIR:-target}/$target/release/thegn" "$out/stage/thegn"
    # Every archive ships the static Linux musl resident bridge beside the host
    # binary (Sprites/Vercel panes push it; a macOS host needs it too). Take it
    # from THEGN_BRIDGE_BINARY, else the `just bridge` output; refuse to ship
    # an archive without one.
    bridge="${THEGN_BRIDGE_BINARY:-$PWD/target/release/thegn-musl}"
    [ -f "$bridge" ] || { echo "release-artifacts: no bridge at $bridge — run 'just bridge' or set THEGN_BRIDGE_BINARY" >&2; exit 1; }
    install -m755 "$bridge" "$out/stage/thegn-musl"
    # Same `include:` set as the release workflow — a dual-licensed artifact
    # must carry its license text, and the rehearsal must match what ships.
    cp LICENSE-MIT LICENSE-APACHE README.md "$out/stage/"
    (cd "$out/stage" && tar czf "../$archive.tar.gz" thegn thegn-musl LICENSE-MIT LICENSE-APACHE README.md)
    # `shasum -a 256`, not `sha256sum`: macOS has no GNU coreutils by default,
    # which is the same fallback the release action makes.
    (cd "$out" && shasum -a 256 "$archive.tar.gz" >"$archive.sha256")
    rm -rf "$out/stage"
    (cd "$out" && shasum -a 256 -c "$archive.sha256")
    echo "  $out/$archive.tar.gz"
    echo "  $out/$archive.sha256"
    echo "sha256: $(cut -d' ' -f1 <"$out/$archive.sha256")"

# Verify the archive with the package job's strict validator, check that its
# binary is not tied to a Nix store interpreter, and run it on this host.
release-verify tag host_only="":
    #!/usr/bin/env bash
    set -euo pipefail
    tag_arg="{{tag}}"; tag="${tag_arg#tag=}"
    host_only_arg="{{host_only}}"; host_only="${host_only_arg#host_only=}"
    target="$(rustc -vV | sed -n 's|host: ||p')"
    out="$PWD/target/release-artifacts"; archive="thegn-$tag-$target"
    (cd "$out" && shasum -a 256 -c "$archive.sha256")
    tmp="$(mktemp -d)"; trap 'rm -rf "$tmp"' EXIT
    tar xzf "$out/$archive.tar.gz" -C "$tmp"
    [ -x "$tmp/thegn" ] || { echo "release archive must contain an executable root-level 'thegn'" >&2; exit 1; }
    for f in LICENSE-MIT LICENSE-APACHE README.md; do
      [ -f "$tmp/$f" ] || { echo "archive is missing '$f' required by packaging/release.json" >&2; exit 1; }
    done
    manager="$(python3 packaging/release_rehearsal.py manager --target "$target")"
    python3 packaging/release.py validate --tag "$tag" --assets-dir "$out" --manager "$manager"
    if [ -n "$host_only" ]; then
      python3 packaging/release_rehearsal.py check-binary --binary "$tmp/thegn" --host-only
    else
      python3 packaging/release_rehearsal.py check-binary --binary "$tmp/thegn"
    fi
    got="$("$tmp/thegn" --version)"
    echo "runs: $got"
    case "$(uname -s)" in
    Darwin)
      if xattr -l "$tmp/thegn" 2>/dev/null | grep -q com.apple.quarantine; then
        echo "unexpected: the freshly built binary is quarantined" >&2; exit 1
      fi
      echo "no com.apple.quarantine on the built binary (as expected — quarantine is applied by the DOWNLOADER, not the build)"
      ;;
    esac
    echo "release-verify: ok"

# Rehearse standalone deb/rpm packages in fresh Debian, Ubuntu and Fedora containers.
# This is a manual release check and is intentionally not part of ci, smoke or test.
rehearse-packages deb="" rpm="" previous_deb="" previous_rpm="" manifest="" previous_manifest="" evidence="target/package-rehearsal":
    #!/usr/bin/env bash
    set -euo pipefail
    args=()
    if [ -n {{quote(deb)}} ]; then args+=(--deb {{quote(deb)}}); fi
    if [ -n {{quote(rpm)}} ]; then args+=(--rpm {{quote(rpm)}}); fi
    if [ -n {{quote(previous_deb)}} ]; then args+=(--previous-deb {{quote(previous_deb)}}); fi
    if [ -n {{quote(previous_rpm)}} ]; then args+=(--previous-rpm {{quote(previous_rpm)}}); fi
    if [ -n {{quote(manifest)}} ]; then args+=(--release-manifest {{quote(manifest)}}); fi
    if [ -n {{quote(previous_manifest)}} ]; then args+=(--previous-release-manifest {{quote(previous_manifest)}}); fi
    cd {{quote(invocation_directory())}}
    python3 packaging/rehearse_packages.py "${args[@]}" --evidence-dir {{quote(evidence)}}

# --- macOS launcher ----------------------------------------------------------

# Generate/refresh the macOS `thegn.app` launcher in ~/Applications, pointed at
# whichever thegn is on PATH (nix profile, ~/.local/bin, Homebrew). Double-clicking
# it — or hitting it from Spotlight/Raycast/Alfred/the Dock — opens a terminal
# emulator running thegn; it is the Darwin counterpart to the `.desktop` entry
# install.sh writes on Linux. `./install.sh` already does this for source installs,
# so this recipe is for the Nix/Homebrew paths, which never run install.sh.
# Both arguments are positional (just passes `k=v` through verbatim, so write
# the values alone):  just macos-app "$(command -v thegn)" /Applications
macos-app bin="" dest="":
    #!/usr/bin/env bash
    set -euo pipefail
    args=(--alacritty-config "$PWD/config/alacritty.toml")
    # `[ … ] && …` as the whole statement would exit under `set -e` when the
    # default (empty) argument is used — keep the `if` form.
    if [ -n "{{bin}}" ]; then args+=(--bin "{{bin}}"); fi
    if [ -n "{{dest}}" ]; then args+=(--dest "{{dest}}"); fi
    ./packaging/macos/make-app.sh "${args[@]}"

# Re-render the owl app icons from the sprite in crates/thegn-host/src/owl.rs:
# config/thegn.svg (Linux launcher entry) + packaging/macos/thegn.icns (the .app
# bundle). Both are committed; run this after touching SPRITE/PALETTE in owl.rs.
icons:
    python3 scripts/gen-owl-icon.py
    python3 scripts/gen-owl-icns.py

# --- fonts ------------------------------------------------------------------

# Installed Nerd Font families (candidates for `just font`).
# fontconfig is Linux/BSD; stock macOS has none, so fall back to listing the
# font directories the way the in-app picker does (see `font.rs`).
fonts:
    #!/usr/bin/env bash
    set -uo pipefail
    if command -v fc-list >/dev/null 2>&1; then
      fc-list : family | tr ',' '\n' | grep -i 'nerd font' | grep -iv 'mono\b.*propo\|propo' | sort -u
    else
      echo "fc-list not found (no fontconfig) — listing font files instead:" >&2
      ls "$HOME/Library/Fonts" /Library/Fonts /System/Library/Fonts 2>/dev/null \
        | grep -iE '\.(ttf|otf|ttc)$' | sed -E 's/-(Thin|ExtraLight|Light|Regular|Medium|SemiBold|Bold|ExtraBold|Black|Italic|BoldItalic)?\.[^.]+$//' \
        | grep -i 'nerd' | sort -u
    fi

# Switch the bundled alacritty profile's font live (alacritty live-reloads,
# so the change is instant in a running session). e.g.
#   just font name="JetBrainsMono Nerd Font"
# `sed -i` is not portable: GNU takes a bare -i, BSD/macOS requires a backup
# suffix (`-i ''`). Write to a temp file and move it into place instead — one
# form that works everywhere.
font name:
    #!/usr/bin/env bash
    set -euo pipefail
    tmp="$(mktemp)"; trap 'rm -f "$tmp"' EXIT
    sed 's/^normal = { family = ".*" }$/normal = { family = "{{name}}" }/' config/alacritty.toml > "$tmp"
    cat "$tmp" > config/alacritty.toml
    echo "font → {{name}} (alacritty live-reloads in place)"

# --- sandbox base image (hosts-as-resources) ---------------------------------

# Build the base sandbox image for THIS machine's arch and load it into podman
# (`nix/sandbox-image.nix` → streamLayeredImage). The provisioner then delivers
# it registry-lessly to hosts (`thegn host provision <name>`).
image-build:
    nix build .#sandbox-image
    ./result | podman load

# Publish both arches + a manifest list to a registry, then print the list
# digest to pin as DEFAULT_BASE_DIGEST (thegn-core/src/image.rs). Needs
# native builders per arch (or remote builders); run on CI normally.
#   just image-publish registry=ghcr.io/you tag=v1
image-publish registry tag="v1":
    #!/usr/bin/env bash
    set -euo pipefail
    ref="{{registry}}/thegn-sandbox:{{tag}}"
    # `uname -m` is amd64/arm64 on some systems and x86_64/aarch64 on others;
    # Apple silicon in particular reports arm64.
    arch="$(uname -m)"; case "$arch" in x86_64|amd64) oci=amd64;; aarch64|arm64) oci=arm64;; *) echo "unsupported arch $arch" >&2; exit 1;; esac
    nix build .#sandbox-image
    ./result | podman load
    podman tag thegn-sandbox:latest "$ref-$oci"
    podman push "$ref-$oci"
    echo "pushed $ref-$oci — repeat on the other arch, then:"
    echo "  podman manifest create $ref $ref-amd64 $ref-arm64 && podman manifest push $ref"
    echo "  (the printed manifest-list digest pins DEFAULT_BASE_DIGEST)"

# Build the Fly.io boot image (sshd entrypoint + baked nix/rust/just) and push it
# to a registry Fly can pull, so a Fly machine boots STRAIGHT into a reachable
# shell with the toolchain baked — no per-VM install. Then set the printed
# `template` on the env. Run on a machine with a writable /nix + podman.
#   just fly-image-publish registry=ghcr.io/you tag=v1
fly-image-publish registry tag="v1":
    #!/usr/bin/env bash
    set -euo pipefail
    ref="{{registry}}/thegn-fly-sandbox:{{tag}}"
    nix build .#fly-sandbox-image
    ./result | podman load
    podman tag thegn-fly-sandbox:latest "$ref"
    podman push "$ref"
    echo "pushed $ref — point the Fly env at it:"
    echo "  [env.fly.provider]"
    echo "  template = \"image:$ref\"   # boots from the baked image (fast path)"

# Build and smoke the host-neutral server image with an isolated /data mount.
server-image-smoke:
    bash test/server-image-smoke.sh

# Publish a release-train artifact selected by its admitted tag. Download the
# `server-image-<tag>` artifact from the release run first; add `--dry-run` to
# load and tag it without pushing.
[positional-arguments]
server-image-publish *args:
    bash test/server-image-publish.sh "$@"

# Live Sprites run (real spend; plan-only without `--env <name> --i-accept-spend`
# and THEGN_CHANNEL=dev). Not part of ci/ci-local/smoke.
[positional-arguments]
sprites-live *args:
    bash test/sprites-live.sh "$@"

# Interactive provider-neutral remote parity run (plan-only without
# --env <name> --i-accept-spend and THEGN_CHANNEL=dev|stable).
[positional-arguments]
remote-parity *args:
    bash test/remote-parity.sh "$@"

# Daily live remote run: headless agent, pull, land, reap (real spend; plan-only
# without `--env <name> --i-accept-spend` and THEGN_CHANNEL=dev). Not in ci/smoke.
[positional-arguments]
remote-daily *args:
    bash test/remote-daily.sh "$@"

# ---- gui/ (the GPU client; its own workspace, not compiled by `just ci`) ----
# Only `gui-lock-check` runs from `just lint`.
# See gui/TESTING.md. These compile a wgpu/winit/cosmic-text graph: on the build
# box (`target/tools/bx run 'just gui-test'`), not on a busy laptop.

# Every test of the GUI workspace: unit, property (PROPTEST_CASES=n for more
# cases), scene-dump and CPU pixel goldens, input vectors. GPU tests skip loudly
# without an adapter (see gui-gpu-test).
gui-test *args:
    cd gui && cargo test --workspace {{args}}

# Fail when gui/Cargo.lock is stale against gui/ or its shared path crates.
# Fix: `cd gui && cargo update --workspace`.
gui-lock-check:
    cargo metadata --locked --manifest-path gui/Cargo.toml --format-version 1 >/dev/null

# Only the pixel goldens (app + renderer), compare mode. A mismatch writes
# <name>.actual.png and <name>.diff.png beside the golden; every run copies the
# frames to target/gui-shots/.
gui-golden *args:
    cd gui && cargo test -p thegn-gui --test pixels {{args}}
    cd gui && cargo test -p thegn-gfx --features cpu --test golden_png {{args}}

# Native visual comparison with retained logs and mismatch images. On the
# managed Mac route, assert Darwin/arm64 and Apple Metal in both GPU logs. The
# receipt directory must be outside the disposable checkout; quote paths with
# spaces, e.g. `just gui-visual-gate "$HOME/.cache/thegn-remote/thegn/artifacts/gui visual"`.
gui-visual-gate output="":
    bash test/gui/visual-regression.sh {{quote(output)}}

# Re-record every golden after an intended change — then LOOK at the images and
# review the text diffs (the scene dumps) in git.
gui-golden-update:
    cd gui && THEGN_GUI_UPDATE_GOLDEN=1 cargo test -p thegn-gui --test pixels
    cd gui && THEGN_GFX_UPDATE_GOLDEN=1 cargo test -p thegn-gfx --features cpu --test golden_png
    cd gui && THEGN_GUI_UPDATE_GOLDEN=1 cargo test -p thegn-gui --lib golden

# The renderer's shaders for real, on lavapipe (Mesa software Vulkan): no GPU,
# no sudo. THEGN_GFX_REQUIRE_ADAPTER=1 so a missing adapter FAILS. Also compares
# GPU pixels with the CPU renderer's.
gui-gpu-test *args:
    test/gui/gpu-test.sh {{args}}

# The browser build: clippy for wasm32 (-D warnings) and the bundle size budget
# (test/gui/wasm-size-budget.txt).
gui-check-wasm *args:
    test/gui/check-wasm.sh {{args}}

# Clippy for the whole GUI workspace: every target, every feature, warnings denied.
gui-clippy *args:
    cd gui && cargo clippy --workspace --all-targets --all-features {{args}} -- -D warnings

# The GUI's one aggregate gate (gui/ is its own workspace, so it is NOT in `just ci`).
# Linux only (gui-gpu-test needs lavapipe). Run it on the Linux VM.
# The wasm size budget joins this gate in G8a; this is the type-check part only.
gui-ci: gui-clippy gui-test gui-golden gui-gpu-test
    test/gui/check-wasm.sh --no-build
    @command -v cargo-deny >/dev/null 2>&1 || { echo "gui-ci: 'cargo-deny' not found — run inside 'nix develop' (or 'direnv allow')"; exit 1; }
    cd gui && cargo deny check
    just _gui-check-windows

# Compile the GUI's library and binaries for Windows MSVC. Missing std is a failure.
_gui-check-windows:
    #!/usr/bin/env bash
    set -euo pipefail
    rustlib="$(rustc --print sysroot)/lib/rustlib"
    [ -d "$rustlib/x86_64-pc-windows-msvc" ] || { echo "_gui-check-windows: no rust-std for x86_64-pc-windows-msvc; use nix develop" >&2; exit 1; }
    cd gui && cargo check --workspace --target x86_64-pc-windows-msvc
