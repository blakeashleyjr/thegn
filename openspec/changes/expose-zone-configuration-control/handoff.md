# THE-2507 scoped handoff

Reviewed source base: `de99bc50a255567e6ad107e4ab1ea3df1a835b4d` on
`tg/b334-the-2507`.

## Delivered slice

Adds `GET /v1/zones` and `POST /v1/zones/assign`, with `zones.list` read scope
and `zones.assign` Git scope. Assignment resolves worktree paths to the main
repository, looks up the current and target zone and checks policy widening in
the same immediate DB transaction as the write, then refreshes sidebar and
worktree views. The response includes the selected repo and resulting zone.
Picker dismissal and the cancel-default widening confirmation remain no-ops
because the UI only sends the assignment request after confirmation.

Source: `crates/thegn-host/src/daemon/service.rs`,
`crates/thegn-svc/src/control/{mod.rs,http.rs,routes.rs,route_types.rs}`, and
`crates/thegn-core/src/{control.rs,capability.rs}`. The OpenSpec delta is in
this change's `specs/control-plane/spec.md`.

## Evidence and gates

- TUI source tests already present: `zone_assign_after_pick_opens_the_right_confirm`,
  `zone_assign_write_assigns_unassigns_and_creates_the_workspace_row`, and
  `zone_assign_apply_persists_and_requests_a_model_refresh` in
  `crates/thegn-host/src/zone_ui.rs`.
- Added source tests: `zones_list_and_assign_require_read_and_git_scopes` in
  `crates/thegn-svc/src/control/tests.rs`,
  `zone_assign_matches_tui_state_and_requires_widening_confirmation` in
  `crates/thegn-host/src/daemon/service.rs` (tightening, refused widening,
  confirmed move, and confirmed clear), and
  `zone_routes_use_read_and_git_scopes_on_operator_surfaces` in
  `crates/thegn-core/src/capability.rs`.
- `python3 scripts/delivery_state.py validate` passed after registering the
  active OpenSpec change and THE-2507 in the delivery inventory.
- Added the four zone wire types and two routes to
  `docs/api/control-v1.json`. The canonical generator could not be run because
  the Mac bridge was unreachable, so the snapshot comparison is unverified.
- `rustfmt` and `git diff --check` passed locally; no Cargo, just, or Nix
  build/test was run locally.
- Mac bridge snapshot generation, `cargo check` for all three changed crates,
  clippy for all three changed crates, and focused nextest/schema tests were
  attempted. Each stopped before sync/build because SSH could not resolve
  `the Mac build host`. Passing clippy/nextest, compile evidence, and a successful
  control-schema snapshot comparison remain required before this slice is
  complete.

## Follow-ups

1. Restore Mac bridge DNS and run schema generation, then check and clippy for
   `thegn-core`, `thegn-svc`, and `thegn-host`; run the focused catalog, route,
   daemon assignment, and TUI zone tests through `macrun.sh`.
2. Add `environments.create` provider choice/results and `toolchain.install`
   completion/refusal to this branch's API; sandbox-profile read/set already
   exists at `/v1/worktrees/sandbox-profile` and `/set`.
3. Wire the native GUI actions and add their rows to `test/action-routes.tsv`
   once the native-client OpenSpec/action audit is present in this branch.
4. Wire and verify the ordinary native GUI zone picker assignment and
   cancellation on macOS, then compare the resulting membership with the TUI
   sidebar. Shared route registration coordination remains outstanding.

The instructed per-worktree state directory from `just agent-context` was not
writable (`mkdir` returned `Read-only file system`); this file is the fallback
handoff record. No AgentMemory writer is available in this session.
