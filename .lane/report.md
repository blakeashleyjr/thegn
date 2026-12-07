# THE-2964 lane feeder

Verdict: partial

## Changes

- `crates/thegn-core/src/lane_feeder.rs`: Added pure issue candidate selection with status, blocker, prefix, label, hold, attempt, existing branch, and active dispatch filters. Candidates are ordered by launch label, priority, and update time. Added bounded issue-body sanitization that removes terminal controls while retaining tabs and newlines.
- `crates/thegn-core/src/lib.rs`: Exported the new `lane_feeder` core module.
- `openspec/changes/lane-feeder/`: Added the active change proposal, lane requirements, and staged task list.
- `delivery/index.json` and `delivery/issues.json`: Registered the active THE-2964 change.

## Tests added

- `candidates_sort_launch_then_priority_then_newest`: Proves the configured launch-label, priority, and recency ordering.
- `held_attempted_branched_blocked_and_dispatched_issues_are_skipped`: Proves those candidates are excluded, including issues with blockers.
- `candidate_filters_apply_prefix_labels_status_and_limit`: Proves prefix and label filtering and the candidate cap.
- `issue_body_strips_terminal_controls_and_caps_characters`: Proves controls are stripped, newline/tab content survives, and the body is capped at 12,000 characters.

Tests were added but not run. Builds and tests were prohibited by the lane instructions. `rustfmt` was run on the new Rust module, `git diff --check` passed, and the required ratchet script completed with no `ERROR` lines. `python3 scripts/delivery_state.py validate` still reports existing archive-window errors for unrelated changes; its delivery-index sort error was corrected.

## Compile and correctness uncertainty

- `crates/thegn-core/src/lane_feeder.rs:32-84`: The selector and comparator have not been compiled or executed. They use existing `Issue` fields and `IssueStatus::is_active`; `Option::is_none_or` already appears in core code, but compile and test confirmation remains necessary.
- `crates/thegn-core/src/lane_feeder.rs:89-94`: The character cap and terminal-control filtering have not been executed in the new unit test.
- `crates/thegn-core/src/lane_feeder.rs:145-224`: All four regression tests were added but have not been compiled or run.
- `crates/thegn-core/src/lib.rs:313`: The new public module export has not been checked by a build.
- Candidate identity sets are matched exactly against issue IDs or numbers. Callers must pass normalized identities; provider-specific alias normalization is not implemented here.

## Deliberately not implemented

- The durable lane hold and feeder attempt tables, real branch detection, and the `fleet lanes hold|release|holds` commands remain for the next slice. The existing lane table is THE-2963's attempt queue, but does not provide feeder holds or multi-pass ledger semantics.
- Brief template rendering and `fleet lanes feed --dry-run` remain for the next slice. The current change provides only the pure candidate and body-sanitization foundation.
- Real queue feeding, dependency bases, rejected-lane findings, follow-up passes, automatic refill, control API, and MCP tools remain unimplemented. The existing branch has the lane queue CLI but not the lane runner needed for automatic refill.
- The help page and `docs/cli.md` update are deferred because no user-facing feed or hold command was added in this partial slice.
- No behavior was changed in the tracker service. Its current code already contains provider pagination and issue `blocked_by` data, so the stale issue notes about those bugs were not used to introduce overlapping tracker changes.
