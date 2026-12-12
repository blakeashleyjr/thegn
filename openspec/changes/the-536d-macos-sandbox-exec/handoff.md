# THE-536D handoff

## Decision

Base commit `eb18fa18d7` contains THE-536C's Linux bwrap implementation and
explicitly refuses non-trusted plugins on macOS. This change adds generated
Seatbelt profiles with deny-by-default file, network and process-exec rules,
then launches through `sandbox-exec -p`. Existing path validation and
capability refusal remain shared with Linux. Worktree sandbox defaults are
unchanged. The profile grants system library subpaths, not all of `/System`,
because modern macOS mounts the writable Data volume, including user homes,
under `/System/Volumes`.

## Source

- `crates/thegn-svc/src/plugin/sandbox.rs`
- `crates/thegn-svc/src/plugin/sandbox_tests.rs`
- `crates/thegn-svc/src/plugin/loader.rs`
- `crates/thegn-host/src/cmd/plugin.rs`
- `crates/thegn-host/src/cmd/doctor.rs`
- `docs/help/plugins.md`
- `docs/extending/plugin.md`
- `openspec/specs/plugin-api/spec.md`
- `CHANGELOG.md`

## Review fixes

- Profile: the lane's profile could not run a script plugin or make its tests
  meaningful. `/bin/sh` is a shim that reads `/private/var/select/sh` and
  execs `/bin/bash`, both denied; `/dev/null` was not writable, so every
  `2>/dev/null` redirect failed and the network-denial test passed whatever
  the network policy was. The profile now grants read, map and exec on
  `SANDBOX_EXEC_SYSTEM_PATHS` (system binaries, libraries, cryptexes, dyld
  cache, `/opt/homebrew`, `/nix/store`), read and write on `/dev/null` and
  `/dev/zero`, and keeps signals and process-info inside the sandbox.
- `network:any` was a blanket `(allow network-outbound)`, which also reaches
  Unix sockets such as the daemon control socket that Linux hides. It is now
  IP-only plus mDNSResponder for name resolution.
- `sandbox-exec` is the fixed `/usr/bin/sandbox-exec`, not a `PATH` lookup.
- The plugin program is passed by resolved absolute path, so the launcher
  never searches `PATH` inside the sandbox.
- Tests: the duplicate macOS-only read and connect tests had no positive
  control; the shared live tests (home read with `fs:` control, listener with
  `network:any` control, host exec and signal, state-dir-only writes) now run
  on macOS, and `macos_plugin_sandbox_backend_is_sandbox_exec` makes sure they
  cannot skip there.

## Verification

- `rustfmt --edition 2024 --check` and `git diff --check` pass.
- The Mac bridge was unreachable from the review sandbox too (no tailnet,
  `the Mac build host` does not resolve), so nothing has been compiled or run.
- Required follow-up: `cargo clippy -p thegn-svc -p thegn-host --all-targets
-- -D warnings`, and on macOS
  `cargo nextest run -p thegn-svc plugin::sandbox` plus
  `cargo nextest run -p thegn-host sandboxed_plugin plugins_trust_json`.

## Open question

The SBPL profile has not been confirmed on a real Mac. Confirm that
`/bin/sh` scripts start, that the default profile needs no `mach-lookup`, and
that name resolution works under `network:any`.
