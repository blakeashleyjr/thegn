# THE-2336 handoff

Base checked: `58cfb657700299b2711337cb7449f6921f82e65b` (`tg/b310-polish`). The pure
command authority was present on `tg/b299-features` but not on this launch-line worktree.
This change carries over only the substrate-free admission and receipt policy in
`crates/thegn-core/src/command_authority.rs`.

## Decision

Keep command normalization, lifetime bounds, route preference and unknown-submit recovery
policy in `thegn-core`. `start_service` returns an explicit unsupported capability until live
environment leasing is available. No sandbox, credential, environment passthrough, mount,
network or `on_missing` defaults changed.

## Verification

- `rustfmt --edition 2024 --check crates/thegn-core/src/command_authority.rs`: passed.
- `git diff --check`: passed.
- `cargo check -p thegn-core`, clippy, and `cargo nextest run -p thegn-core command_authority`
  were attempted through `macrun.sh`; all stopped before building because SSH rejected
  `/home/blake/.ssh/config` permissions while trying to ship base `58cfb657700299b2711337cb7449f6921f82e65b`.
- Local Cargo builds were not run.

## Remaining work and open questions

- Add the catalog, control protocol/handlers, and MCP tool projections for finite commands and
  services; route the stock harness shell boundary through this authority.
- Add durable receipt lookup, tail, result, cancel, renew and release, plus fixtures for the
  structured responses and unknown remote submit reconciliation.
- Live leasing is not available in this slice; when it is, return a private endpoint and expiry.
- The issue text assigns service-side implementation to its designated service repository. Confirm
  its owning endpoint and provider/harness registry before wiring runtime submission here.
