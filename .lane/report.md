Verdict: done

## Fixed

- `crates/thegn-host/src/cmd/dispatch_gate.rs` (`trusted_gate_for`): a gate attestation whose outcome is not `passed` is refused on the outcome alone, yet the worktree was observed first (seven Git subprocesses, including `status --porcelain` and a full `ls-files --stage`), per row, on every pass of the periodic reaper, `dispatch verify` and the done gate. The observation is now skipped. Test: `trusted_gate_skips_worktree_observation_when_the_gate_did_not_pass` (a panicking observer is never called).
- `crates/thegn-host/src/cmd/dispatch_gate.rs` (`observe_attestation_context`): the status walk and full index listing ran even when the evidence had no log or was bound to another commit or tree, cases refused before cleanliness is consulted. Both scans are now skipped there and the unscanned tree is reported dirty (fail closed). Side effect: a stale commit with an unreadable index now reports `StaleCommit` rather than `Unobservable`, which is recorded in the `merge-queue` spec scenario `Known-invalid evidence is refused without observing cleanliness`. Tests: `trusted_gate_for_skips_the_cleanliness_scan_for_a_stale_commit` (failed before the fix with `Unobservable`), `trusted_gate_for_still_scans_cleanliness_when_bound_to_head`.
- `crates/thegn-host/src/cmd/dispatch_commit.rs` (`commit_in_with_policy`): the scrubbed message was written to a scratch file only to be read back and copied to a second scratch file. The text is now passed straight through; an empty message is reported against the operator's file instead of the scratch path. Test: `dispatch_commit_scrubbed_message_is_committed_without_a_scratch_copy` (also configures a synthetic privacy replacement and proves the committed body is scrubbed and carries its trailer).

## Findings

### Gitlink check lists the whole index into memory on every trusted-gate evaluation
- Severity: medium
- Location: `crates/thegn-host/src/cmd/dispatch_gate.rs:332` (`has_gitlinks`)
- How it goes wrong: `git ls-files --stage -z` output is captured whole (up to the 64 MiB read cap) and scanned for mode `160000`. On a repository with several hundred thousand tracked files this is tens of megabytes per call, repeated for every satisfied row on each reaper pass (every 300 s), each `dispatch verify`, each merge admission and each land. Past 64 MiB the read fails and the worktree can never be gated.
- Suggested fix: cache the answer keyed by the HEAD tree OID (a clean tree has the same gitlinks as HEAD), or ask Git for modes only (`ls-files --format='%(objectmode)'`) so the output is seven bytes per entry.

### Merge admission canonicalizes every retained pipeline worktree path, once per candidate
- Severity: medium
- Location: `crates/thegn-host/src/cmd/dispatch_gate.rs:21` (`pipeline_spellings`), called from `pipeline_merge_admission` and `trusted_land_gate_id`
- How it goes wrong: each admission runs a `SELECT DISTINCT worktree_path` over pipeline `agent_dispatches` rows (`pipeline_worktree_paths`, `crates/thegn-core/src/db_notification.rs:1485`) and a `canonicalize` on every retained path. `Db::maintain` prunes eligible terminal dispatches after 90 days, including their gate attestations (`crates/thegn-core/src/db_vacuum.rs:226-301`, invoked at lines 463-465), so the scan scales with the distinct pipeline paths currently retained rather than all history. Retention still keeps non-terminal rows, rows younger than 90 days, rows whose worktree is registered in `worktrees`, rows supervised by an active `autopilot_runs` entry, and parent chains with a retained child (`dispatch_retention_keeps_referenced_rows` and `pruned_dispatch_takes_gate_attestations` cover the retained and pruned cases). Add-all and multi-worktree merges repeat the scan per candidate branch (`handlers/merge_queue.rs` `add_all`, `cmd/merge.rs`), giving candidates x retained-paths filesystem resolutions. A path on an unresponsive mount stalls every admission.
- Suggested fix: store the canonical worktree path in its own column at insert time and query by it, or build the alias map once per add-all pass and pass it in.

### Reaper re-observes the same worktree for every row that shares it
- Severity: low
- Location: `crates/thegn-host/src/cmd/dispatch.rs:2977` (`reap_plan_rows` calling `gate::trusted_gate_for`)
- How it goes wrong: several pipeline rows (one per stage) usually share one worktree, and each qualifying row spawns its own seven Git subprocesses to read the same root, branch, HEAD, tree, common dir, status and index. With N running rows on one worktree a reaper pass does 7N spawns where 7 would do.
- Suggested fix: memoize the observed worktree facts per canonical worktree path for the duration of one plan, and fill in only the per-attestation log check per row.

### Attestation context spends four `rev-parse` spawns on facts one call can return
- Severity: low
- Location: `crates/thegn-host/src/cmd/dispatch_gate.rs:249` (`observe_attestation_context`) and `:468` (`gate_row`)
- How it goes wrong: `--show-toplevel`, `HEAD^{commit}`, `HEAD^{tree}` and `--git-common-dir` are four separate process spawns per evaluation; this is the fixed cost of every gate check and multiplies with the reaper finding above. Needs measurement before changing, because the per-read refusal messages depend on which read failed.
- Suggested fix: issue one `git rev-parse --show-toplevel --path-format=absolute --git-common-dir HEAD^{commit} HEAD^{tree}` and split the four lines, falling back to the separate reads only to name a failure.

## Checked

`dispatch_commit.rs` (staging, hook-rewrite retry, deadlines, `run`) and `dispatch_gate.rs` (`pipeline_merge_admission`, `trusted_land_gate_id`, `gate_row`, branch-ref classification, log writing) with callers in `cmd/dispatch.rs`, `merge_ops.rs`, `handlers/merge_queue.rs`, `cmd/land.rs`, `daemon/pipeline_reaper.rs`, plus `thegn-core` `pipeline_gate_attest.rs`, `git_run.rs` and the `db_notification.rs` pipeline queries: all of it runs on CLI or worker/daemon threads, not the host event loop; no lock is held across Git work (the reaper snapshots first); buffers are capped by `GitPolicy::read`.
