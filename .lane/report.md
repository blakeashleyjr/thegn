Verdict: implementation-ready

## Fixed

- `crates/thegn-host/src/mem_watch.rs`: clear a pane's cached memory badge when a sampled PID is gone while preserving a replacement target with the same leaf ID; `stale_gone_sample_does_not_remove_replacement_pid` covers the existing badge, gone old PID, live replacement PID, and the replacement watch's initially unbadged state.
- `crates/thegn-host/src/mem_watch.rs`: pin normal matching-PID removal and harmless absent-ID cleanup; `gone_target_cleanup_removes_matching_pid_and_ignores_absent_id` covers both.

## Findings

### Sampled process results can contaminate a replacement pane

Severity: medium. `crates/thegn-host/src/mem_watch.rs:451` (agent, badge, and OOM result application at lines 451–472). A sampling round can collect agent, badge, or OOM results for PID A, then `on_pane_exit` can consume the pane ID's caches, the same leaf can be materialized with PID B, and `publish` can install B before that round acquires the shared lock. The sampler still applies A's process-specific results by leaf ID, so B can inherit an OOM mark and A's cached agent; a later abnormal exit within the OOM window can be misclassified and can queue A's continue command. Associate process-specific results with their sampled PID or an incarnation and reject stale updates, while retaining the slot-scoped restart cooldown and relaunch handoff.

## Checked

- Read `mem_watch.rs`, its tests, the replacement publication path in `panes.rs`, and `docs/help/sandbox-resources.md`; the new cleanup preserves the replacement target while clearing its old badge, including when the replacement watch remains unbadged.
- The committed plain-code documentation references in `media_watch.rs` and `mem_watch.rs` are ancillary comment cleanup. The claim that `doc-check` fails on those links was not verified; this report does not treat it as a proven bug fix.
- Ran the required ratchet script. It emitted 716 `ERROR` lines overall, including independent repository-wide reports for ignored results in `thegn-proc/src/lib.rs` and `thegn-svc/benches/plugin_framing.rs`, a `db-open` report in `thegn-host/src/main.rs`, and numerous stale entries across ratchet inventories. It also labels `mem_watch.rs` stale under `api-bypass` and `frontend-db`, but exact `git grep` checks find the non-comment `thegn_core::db::Db::open()` at line 537 in the worktree and at line 532 in `HEAD`; both existing allowlist entries remain present. The lane adds no ratchet violation, and no allowlist was changed.
- No build or test command was run, as instructed. No functions, struct fields, enum variants, or public signatures changed.
- Compile uncertainty: the call to `remove_gone_targets` mutably borrows `guard.targets` and `guard.badge` as separate fields in one call; Rust normally accepts disjoint field borrows, but this could not be compiler-verified under the no-build constraint.

## Deliberately not done

- The sampled-result race remains a finding because fixing it safely requires tagging every process-specific sampled result and reviewing application ordering; this pass leaves the slot-scoped restart cooldown and relaunch handoff untouched.
- No ratchet allowlist entries were removed or widened. The two target-file stale reports contradict direct pattern checks, while the other reported repository-wide failures are outside this lane.
