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

- Pending targeted `just quick thegn-host` and nextest results.

## Open questions

- None identified for this slice.
