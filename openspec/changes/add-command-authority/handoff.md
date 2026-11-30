# THE-2336 handoff

Base checked: `eb18fa18d7d31975e278dbc96c32920a8f428893` (`tg/b310-polish`), equal to the
starting `tg/b334-the-2336b` HEAD. The pure command authority from `be0e6c3c27` was present, but had
no production callers. This slice routes the existing configured MCP `tools.run` launch through
that authority and refuses relative or `..`-carrying cwd values. A projected (`sshfs`/`sync`)
mountpoint cwd is admitted as the workspace root (review fix: refusing it broke those data modes).

## Decision

Keep command normalization, lifetime bounds, route preference and unknown-submit recovery
policy in `thegn-core`. `start_service` returns an explicit unsupported capability until live
environment leasing is available. No sandbox, credential, environment passthrough, mount,
network or `on_missing` defaults changed.

This worktree does not expose `run_command` or `start_service` as MCP tools. The current MCP command
execution door is `tools.run`, which resolves a trusted configured command and passes its resolved
launch to the same admission function before opening a session. The MCP request has no command,
environment or cwd override fields; configured environment values remain composed by the existing
launch resolver. `Source::Automation` distinguishes automations that share this daemon path.

## Verification

- `rustfmt --edition 2024 --check crates/thegn-core/src/command_authority.rs`: passed.
- `python3 scripts/delivery_state.py validate`: passed.
- `git diff --check`: passed.
- `cargo check -p thegn-core`, `cargo clippy -p thegn-core --all-targets -- -D warnings`, and
  `cargo nextest run -p thegn-core command_authority` were attempted through `macrun.sh`; all
  stopped before building because SSH rejected `/home/blake/.ssh/config` permissions while trying
  to ship the worktree.
- The regression `receipt_key_covers_execution_lifetime_and_service_ports` is present but remains
  unrun because the bridge could not ship the worktree. No local Cargo build was run.
- Local Cargo builds were not run.

This slice adds focused tests for an admitted in-worktree command, refusal of a relative or
parent-traversing cwd, admission of a projected mountpoint as the root, and MCP argument refusal when callers supply command/environment/cwd
overrides.

- The required bridge attempts for core/host `cargo check`, both crates' `cargo clippy --all-targets
-- -D warnings`, and targeted nextest for `command_authority`, MCP override refusal, and
  `configured_tool_launch` all stopped before shipping: SSH rejected `/home/blake/.ssh/config`
  permissions (`macrun: could not ship base`). No Cargo command ran.
- `rustfmt --edition 2024 --check` on all three changed Rust files and `git diff --check`: passed.

## Remaining work and open questions

- Add the catalog, control protocol/handlers, and MCP tool projections for finite commands and
  services; route the stock harness shell boundary through this authority.
- Add durable receipt lookup, tail, result, cancel, renew and release, plus fixtures for the
  structured responses and unknown remote submit reconciliation.
- `admit_command` now gates MCP/automation `tools.run`. The dedicated `run_command` projection,
  service admission wiring, and stock-shell wiring remain required.
- Live leasing is not available in this slice; when it is, return a private endpoint and expiry.
- Audit service restarts and any future caller-provided environment/cwd overrides when the dedicated
  `run_command` and `start_service` surfaces gain a runtime owner; they do not exist in this worktree.
- The issue text assigns service-side implementation to its designated service repository. Confirm
  its owning endpoint and provider/harness registry before wiring runtime submission here.
- AgentMemory could not be updated: its configured service at `localhost:3111` is not running.
