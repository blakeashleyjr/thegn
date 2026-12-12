# THE-2001 build gate report

Fix commit: `fix(THE-2001): gate` (the worktree's `HEAD`).

## Gate findings

- **Duplicate `#[test]` attribute** — `crates/thegn-host/src/pty_drain.rs`, `report_pane_connect_failure_opens_the_database_once`: the lane left two adjacent test attributes after removing the preceding test. Removed the extra attribute.
- **Clippy `collapsible_if`** — `crates/thegn-host/src/handlers/materialize.rs`, `halt_after_pending_connect_failures`: collapsed the nested condition into a let-chain.
- **`fast_failure_is_applied_before_the_respawn_halt_check` failed** — the fixture selects provider `machine0`, but reported healthy and failed health under `hetzner`; `env_halt_reason` checks the selected provider's health key. Updated both reports to `machine0` so the test exercises the configured provider.
- **`sandbox_pin_no_launch_site_drops_the_pin` failed** — the resolver moved from `report_pane_connect_failure` to `report_pane_connect_failure_at`, but `test/sandbox-pin-ratchet.txt` still allowed only the old function name. Updated the allowlist entry and reason to match the current resolver.
- **`thegn-core` unused dependency warning for `thegn-sandbox-proto`** — not caused by this lane: neither the lane diff nor the current `tg/lanes-trial` manifest changes this dependency, and there are no references in `crates/thegn-core/src`. Left the unrelated integration-branch warning unchanged.
- **`sccache: Compile terminated by signal 9`** — no source cause is established by the supplied output; it appears alongside the compile failure and may reflect the gate VM terminating a process. No build was run here, per instruction.

## Verification and open questions

- `git diff --check` passed before commit.
- No Cargo, Just, Nix, Rust, build, or test command was run, as requested. The central gate results after this fix remain unverified.
- No other uncertainties identified from the supplied errors and source inspection.
