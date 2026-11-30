# THE-305B handoff

## Scope and decision

- Compared this worktree with its merge base `2311914648b356221003b9b12991b8005a743775`.
- THE-305B is not complete. OCI launch snapshots writable local source identities
  and checks those pathnames after create, but neither OCI inspect nor the bwrap
  and systemd launch paths attest the inode actually consumed by the backend.
- This slice documents that limitation and adds a unit test showing that a
  pathname replacement observed between identity reads, then restored, passes
  pathname re-attestation. The test models the race window; it does not launch a
  backend or verify its effective mount. No security defaults or launch behavior
  changed.

## Evidence

- OCI pre/post pathname checks: `crates/thegn-core/src/sandbox.rs`.
- Regression test: `reattest_does_not_detect_source_replaced_and_restored_between_observations`
  in `crates/thegn-core/src/sandbox_mountcheck_tests.rs`.
- User-facing limitation: `docs/help/known-limitations.md` and
  `docs/help/sandbox-security-model.md`.

## Verification

- `rustfmt --edition 2024 crates/thegn-core/src/sandbox_mountcheck_tests.rs`: passed.
- `git diff --check`: passed.
- Mac bridge targeted nextest and core Clippy could not run: the bridge failed
  to ship this worktree to the Mac (`Please make sure you have the correct
  access rights and the repository exists`).

## Open work

- Stable-identity consumption for bwrap/systemd, and daemon-side attestation or
  fail-closed bind policy for OCI engines.
- Synchronized backend-open race tests covering directory, file, symlink,
  hard-link, rename, mount-point and ancestor replacement races.
- Effective-mount attestation before untrusted execution, bounded cleanup on
  mismatch, and capability/status output separating race-safe support from
  unsupported binds.
