# THE-2800 handoff

## Scope and decision

- Base checked: `origin/main` at `f6728200f2590cba98feee5c3c72ab0c8dedf121`.
- Provisioning now rolls back only a sandbox reported as newly created by the
  current `ensure_exists` call. Existing sandboxes are kept. Errors report
  whether cleanup succeeded.
- Vercel Nix plans check the resolved egress allow list and name blocked hosts
  plus `[env.<name>.provider]` `egress` and `egress_allow` in the hint.
- Security defaults remain unchanged: `standard` profile, credential/env
  passthrough, `~/.gitconfig:ro`, `nat`, `on_missing = "warn"`, and Vercel
  default-deny egress.

## Evidence

- Implementation: `crates/thegn-host/src/agent.rs`.
- Regression tests: `crates/thegn-host/src/agent_provision_tests.rs`.
- OpenSpec delta: this change's `specs/sandbox/spec.md`.
- Base behavior was absent at the referenced base revision: `provision_provider_env_inner`
  called `ensure_exists` then returned step errors without a created-sandbox
  rollback guard; the Vercel provider egress resolver was not checked against
  Nix hosts.

## Verification

- `git diff --check 036af9442000e8c4fb14b10956a5682e85f60831 HEAD` passed.
- `just quick thegn-host` could not start because `just` attempted to create
  its temporary directory under the read-only `/run/user/1000/just`.
- Retrying with `TMPDIR=/tmp` still used `/run/user/1000/just`; setting
  `XDG_RUNTIME_DIR=/tmp TMPDIR=/tmp` reached Clippy, but `sccache` failed with
  `Operation not permitted`. Running `cargo clippy -p thegn-host -- -D warnings`
  with `RUSTC_WRAPPER=` entered `Checking thegn-host` but produced no further
  output and was stopped.
- `rustfmt --check --edition 2024 crates/thegn-host/src/agent.rs
  crates/thegn-host/src/agent_provision_tests.rs` passed.
- `RUSTC_WRAPPER= cargo nextest run -p thegn-host
  provision_failure_rollback_destroys_the_new_sandbox_once` compiled the host
  crate during a cold dependency build, then the execution runtime timed out
  before returning a test result. Treat the test result as inconclusive.
- The rollback and egress tests are present in
  `crates/thegn-host/src/agent_provision_tests.rs`; no dependency or lockfile
  changes were needed.

## Review

- Compared the implementation to base `036af9442000e8c4fb14b10956a5682e85f60831`
  and checked `origin/main` at `f6728200f2590cba98feee5c3c72ab0c8dedf121`;
  neither has the rollback guard or Vercel Nix egress hint.
- Reviewed the provider call path, destroy guard ownership, and Vercel egress
  expansion. No implementation defect was found. Security defaults remain
  unchanged.

## Open questions

- None identified for this slice.
