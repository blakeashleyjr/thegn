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

## Verification

- `rustfmt --edition 2024` and `git diff --check` completed locally.
- The Mac bridge rejected all attempted check, clippy and targeted test runs
  before shipping the worktree: SSH reported `Bad owner or permissions on
/home/blake/.ssh/config`.
- Required follow-up: fix the Mac bridge SSH config permissions and run
  `cargo check` for `thegn-svc` and `thegn-host`, clippy for both crates, and
  the targeted sandbox profile/runtime tests through `macrun.sh`.
- No AgentMemory write tool is exposed in this session; this handoff records
  the decision, source paths and verification status instead.

## Open question

Confirm the generated SBPL profile against the supported macOS versions once
the bridge runs, especially launch-time system access and local network denial.
