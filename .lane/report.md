Verdict: partial

## Changes

- `crates/thegn-core/src/stop.rs`: Project planning now uses explicit
  project-to-worktree registrations, refuses a group containing PID 1, the
  caller, or an ancestor, and checks protected membership across an owned
  scope. A departed leader is retained as a scope stop entry only when a
  process snapshot verifies a surviving member in that scope.
- `crates/thegn-core/src/lib.rs`: Placed `stop` in module order.
- `crates/thegn-host/src/cmd/stop.rs`: Added a dry-run-only `stop` command
  that lists dispatch and lane owners, resolving projects through their
  registered slug and worktree associations. It refuses rows without a
  verified process identity and never signals.
- `crates/thegn-host/src/main.rs`, `cmd/mod.rs`, `command_intent.rs`, and
  `command_discoverability.rs`: Registered the CLI command and its configured
  command classification/help inventory.
- `crates/thegn-host/src/command_intent_tests.rs`: Added parser coverage for
  project and worktree dry-run forms.
- `crates/thegn-svc/tests/common/sprites_mock_support.rs`: Removed the
  redundant `TcpStream::flush` and its trailing return branch.
- `docs/cli.md`, `docs/help/index.md`, and `docs/help/stop-owned-work.md`:
  Documented the dry-run command and its current legacy-identity refusal.
- `openspec/changes/stop-owned-work/specs/stop-owned-work/spec.md`: Replaced
  the non-delta heading with `## ADDED Requirements` and recorded the accepted
  ownership, safety, provider, untracked, and control requirements.
- `openspec/changes/stop-owned-work/tasks.md`: Expanded the ledger and left
  unfinished process identity, apply, provider, untracked, and control work
  unchecked.
- `delivery/index.json`: Kept the change active and updated its summary.
- `.lane/commit-msg.txt` and `.lane/report.md`: Wrote the fix-pass commit
  message and report.

## Tests added

- `project_uses_registered_worktree_membership_not_path_prefixes` proves an
  external linked worktree registered to the target project is included while
  a nested checkout registered to another project is excluded.
- `protected_member_refuses_group_even_when_owner_is_not_protected` proves a
  group is refused when an owned member is safe but another member is the
  caller/ancestor.
- `scope_stop_refuses_ancestor_in_another_process_group` proves protected
  membership is checked across the recorded scope, not only the process group.
- `departed_leader_retains_owned_scope_for_surviving_group` proves a departed
  leader can retain a stop entry only when its recorded scope has a live
  snapshot member.
- `departed_leader_without_verifiable_scope_is_reported_gone` proves an
  unverifiable surviving process does not authorize scope termination.
- `stop_dry_run_parses_project_and_worktree_targets` proves both dry-run target
  forms parse as the new CLI command. It does not prove live process survival.
- `stop_command_source_has_no_process_name_lookup_tools` guards the command
  module against process-name lookup tools.

No Rust tests or builds were run, as required by the lane brief. `rustfmt` ran
on `crates/thegn-core/src/stop.rs` and `crates/thegn-host/src/cmd/stop.rs`.
`git diff --check` passed. The requested lint
ratchets completed with no `ERROR` lines (`ratchets-done`).

## Uncertainty and remaining work

- `crates/thegn-host/src/cmd/stop.rs`: The DB and store method signatures were
  checked at their definitions, but the command was not compiled or exercised
  against a state database. In particular, project slug lookup behavior for
  older registrations is not runtime-verified.
- `crates/thegn-core/src/stop.rs`: `ProcessSnapshot.scope` is modeled and
  covered by pure tests, but no host process-table collector supplies that
  cgroup identity yet. The scope-survivor decision is therefore not wired to
  live process discovery.
- Durable owner records still do not store PID, process group, start time,
  scope, or a boot identifier. Start-time identity alone would also be
  insufficient across reboots without the boot identity requested by review.
- No CLI regression proves a spawned owned process remains alive after
  `--dry-run`; the current parser test only verifies CLI syntax. The command
  currently has no signal path.

## Deliberately not implemented

- TERM/grace/KILL supervision, systemd scope stopping, identity revalidation,
  survivor exit status, and the live process-table integration remain open
  because the durable launch records lack verifiable process identities.
- `--lanes` apply, remote job and sandbox provider cancellation, advisory
  untracked discovery and `--yes-untracked`, and lead-confined `stop.plan` /
  `stop.apply` remain open. The OpenSpec task ledger records these explicitly.
- The issue's full decoy, TERM-ignore, provider, unreachable-provider,
  untracked-confirmation, and command-boundary tests were not added because the
  corresponding apply and provider paths are not implemented in this pass.
