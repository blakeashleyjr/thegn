Verdict: done

## Fixed

- `crates/thegn-core/src/db_workspace_forget.rs`: offline forget's hibernation
  count and delete queries matched `repo_path` or registered worktree rows, but
  not the home checkout (`worktree_path = repo_path`), which `forget_worktree_paths`
  includes. A home-checkout hibernation row whose stored `repo_path` differs was
  left behind and uncounted. Both queries now also match `worktree_path=?1`.
  Test: `forget_cleans_a_home_checkout_hibernation_with_a_mismatched_repo_path`
  (fails before: counts.hibernations is 1, expected 2; also proves the row is
  deleted).
- `crates/thegn-core/src/delivery_registry.rs`: `register` adding an owner to an
  existing entry kept its `untracked_rationale`, producing an entry with both
  `owners` and `untracked_rationale`, which `scripts/delivery_state.py` rejects
  ("use owners or untracked_rationale, not both"). The existing-entry branch now
  drops `untracked_rationale` when registering the owner. Test:
  `registering_an_owner_drops_the_untracked_rationale` (fails before: the field
  remains; the fixture supplies a valid summary and matching issue inventory,
  and the test also checks the issue inventory mapping is written).
- `crates/thegn-core/src/db_worktree_identity.rs`: `verify_worktree_instance` and
  `reconcile_legacy_tab_quarantine` (empty `contested` stale-clear path) ran a
  deferred `Db::transaction` that reads then writes. Under a competing writer a
  deferred read snapshot cannot upgrade to a write lock and returns SQLITE_BUSY
  without honoring the busy timeout; both now use `transaction_immediate`,
  matching the repository's documented rule. Tests:
  `verify_worktree_instance_waits_for_a_writer_lock` and
  `reconcile_legacy_tab_quarantine_waits_for_a_writer_lock` (each holds a write
  lock in another connection and fails before with "database is locked").
- `crates/thegn-core/src/db_zones.rs`: the zone-name invariant (no empty or
  whitespace-only names, and not `none` in any casing or `-`) was enforced only
  by the CLI, so any other store caller could create/rename a zone to an
  unselectable/reserved name. Added a `validate_zone_name` check in the store's
  `create_zone`, `rename_zone` and `rename_zone_by_name`. Test:
  `invalid_zone_names_are_refused` (fails before: `create_zone("", ...)` and
  `create_zone("none", ...)` succeed).

## Tests added

- `db_workspace_forget_tests.rs`: `forget_cleans_a_home_checkout_hibernation_with_a_mismatched_repo_path`
- `delivery_registry.rs`: `registering_an_owner_drops_the_untracked_rationale`
- `db_worktree_identity.rs`: `verify_worktree_instance_waits_for_a_writer_lock`,
  `reconcile_legacy_tab_quarantine_waits_for_a_writer_lock`
- `db_zones.rs`: `invalid_zone_names_are_refused`

## Findings

- `forget_refusal` treats a merge-queue lease expiring exactly now as live
  Severity: low
  `crates/thegn-core/src/db_workspace_forget.rs:255`
  A landed row with `claim_owner` set and `claim_lease_until_ms == util::now_ms()`
  is still refused (`claim_lease_until_ms<?2`), while `reap_expired_landed_claim`
  (`db_aux.rs:327`) expires at `<= now` and the write guards require `> now`.
  A forget landing on the same millisecond refuses with `MergeClaimActive` even
  though the removal path would reap and delete the row.
  Suggested fix: change the refusal predicate to `claim_lease_until_ms<=?2`.
- `select_adapter` rustdoc ambiguously refers to an "empty/default" selection
  Severity: low
  `crates/thegn-core/src/debug.rs:320`
  The rustdoc says "The empty/default selection is the built-in BugStalker
  adapter", which reads as if `Some("")` were accepted, while the function and
  the debugger spec treat an omitted selector (`None`) as the default and
  refuse unknown IDs (including `""`). The host CLI uses `Option<AdapterId>`,
  so an empty string cannot reach it, but the wording is misleading for direct
  core callers.
  Suggested fix: reword the doc comment to say that `None` (the omitted
  selection) defaults to BugStalker and that unknown IDs are refused.
- `quarantined_worktree_rows` silently truncates at 1024 rows
  Severity: low
  `crates/thegn-core/src/db_worktree_identity.rs:569`
  The query has an undocumented `LIMIT 1024`. With 1025 quarantined worktree
  rows, the startup notice and `thegn doctor` see only the first 1024 ordered by
  worktree, with no indication that rows were omitted.
  Suggested fix: remove the cap or expose/report truncation and document the cap.
- `backup_to` leaves an unverified destination file behind on failure
  Severity: low
  `crates/thegn-core/src/db_workspace_forget.rs:471`
  `VACUUM INTO` creates `dest` before `quick_check` and `user_version` are
  verified. If either check fails the function returns an error but the bad
  file remains, so a retry with the same backup path fails with "already
  exists" and the user must remove it by hand.
  Suggested fix: remove the destination file when post-write verification fails.
- `forget_workspace_offline` can leave dispatches partially abandoned when it
  later fails
  Severity: low
  `crates/thegn-core/src/db_workspace_forget.rs:341`
  Each open dispatch is abandoned in its own transaction before the main
  registry transaction. If there are two open dispatches and the second
  `set_dispatch_status_checked` fails (for example a concurrent status change
  makes the CAS stale), or a refusal re-check fails after the dispatches were
  abandoned, the function returns an error with earlier dispatches already
  marked `abandoned` and the rest of the registry untouched.
  Suggested fix: validate all transitions first, or abort the already-abandoned
  set (or record them so a retry reports accurately).
- `delete_zone` by id reports `Deleted` for a missing zone and can consume
  orphan memberships
  Severity: low
  `crates/thegn-core/src/db_zones.rs:45`
  Unlike `rename_zone` and `assign_workspace_zone`, deleting a nonexistent
  `zone_id` returns `Ok(ZoneDeleteOutcome::Deleted)`; if an orphan workspace
  still points at that id, `force=true` unassigns the orphan and still reports
  `Deleted`, while `force=false` reports `RefusedNonEmpty` for a zone that does
  not exist. A concurrent delete between id resolution and `delete_zone` is
  reported as success though nothing was deleted.
  Suggested fix: check the `zones` row exists first and bail "zone {id} no
  longer exists", like the rename/assign paths.

## Checked

- Read `db_workspace_forget.rs` + `db_workspace_forget_tests.rs`,
  `db_worktree_identity.rs`, `db_zones.rs`, `debug.rs`,
  `delivery_registry.rs`, plus their callers (`cmd/repo_forget.rs`,
  `cmd/zone.rs`, `zone_ui.rs`, `hydrate.rs`, `cmd/debug.rs`), the zone and
  debugger specs, `docs/help/debugging.md`, `scripts/delivery_state.py`,
  `delivery/schema.json`, and the merge-claim/pr-claim helpers in `db_aux.rs`.
  Apart from the fixed issues and findings above, found sound: transaction
  nesting for forget, PR lease boundary (`>=` live matches `clear_pr_queue`),
  abandon transition legality for non-terminal statuses, backup uniqueness
  check/read-only verification, zone rowid-reuse sweeps and immediate
  resolution, worktree identity preflight/row bounds and revision overflow
  guards, debug argv/platform/pid/probe behavior, and delivery parse/format/
  validation/sort orders against the Python gate.
- Formatting: `rustfmt --edition 2024 --check` is clean on all changed files.
- Ratchet script: the brief's awk extraction leaves `{{...}}` justfile
  variables unexpanded, so the run reports the same 716 pre-existing stale
  templated-ratchet entries before and after this diff; no ERROR line names any
  changed file (the non-templated ratchets pass).
- No OpenSpec or help-page changes: the fixes restore/strengthen behavior
  already documented in `openspec/specs/workspace/spec.md` and the delivery
  gate; no new config key, CLI verb, or help page was added.
- Unsure: the two writer-wait tests use a 50 ms sleep/release window like the
  existing `db_zones` contention tests; on an extremely starved runner the
  pre-fix failure could be masked by the writer committing first, but they are
  deterministic under normal scheduling. No build/test command was run.
