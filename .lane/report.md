Verdict: partial

## Changed

- `crates/thegn-core/src/stop.rs`: added pure stop-plan data types and a planner. It selects records by worktree/project boundary, verifies pid start time and process group, and refuses pid 1, group 0, the caller group, and caller or ancestor pids. The process snapshot has no cwd or argv field, so neither can establish ownership.
- `crates/thegn-core/src/lib.rs`: exported the new `stop` module.
- `openspec/changes/stop-owned-work/`: specified the planner contract, recorded the initial delivery scope, and left remaining work unchecked.
- `delivery/index.json` and `delivery/issues.json`: registered the active change and THE-2975.
- `crates/thegn-svc/tests/common/sprites_mock_support.rs`: changed an ignored mock-server flush result into an explicit error check after the required lint ratchet flagged it.

## Tests added

- `plan_includes_only_matching_recorded_processes_in_target`: proves a target plan includes only a live, matching recorded identity in the selected project, excluding a record from another project and an unrecorded process snapshot entry.
- `recycled_pid_is_refused_by_start_time`: proves a pid with a changed start time is refused.
- `caller_group_and_ancestor_pids_are_refused`: proves the caller group and an ancestor pid do not become plan entries.
- `pid_one_is_refused_even_when_a_record_matches`: proves pid 1 remains refused despite a matching ownership record and process snapshot.

Tests were not run. The lane brief prohibits all build and test commands on this machine.

## Verification and uncertainty

- The required lint ratchets completed with no `ERROR` lines after fixing the ignored flush in `sprites_mock_support.rs`.
- `git diff --check` passed.
- `python3 scripts/delivery_state.py validate` still reports 15 existing archive reconciliation failures: `add-network-allowlist-fail-closed`, `agent-account-failover`, `agent-integrations-out-of-box`, `harden-nix-copy-proxy-lifecycle`, `ignore-thegn-metadata-when-pruning`, `lead-in-app-setup`, `poll-open-pr-feed-once-per-repo-ttl`, `preserve-last-good-usage`, `quiet-agent-readonly-sandbox-noise`, `recover-sprites-across-instances`, `redact-tailnet-identity-in-doctor`, `share-issue-feed-across-repo-worktrees`, `sidebar-finished-pipelines-age-out`, `strengthen-hibernation-generation-identity`, and `worktree-delete-stops-programs`.
- Compilation is unverified because compilation was forbidden. At `crates/thegn-core/src/stop.rs:117-139`, the guarded match arms and returned `StopEntry` were reviewed manually but not type-checked. At `crates/thegn-core/src/stop.rs:205-208` and `:240-243`, the `Vec<StopRefusal>` versus one-element array comparisons were not compiler-checked.

## Deliberately not implemented

- The CLI command, project slug discovery, help page, and `docs/cli.md` entry are not implemented. Existing `AgentDispatch` rows have worktree paths but no pid/start time, and `LaneRow` has a pgid but no pid/start time. Pane ownership records and a source for collecting all required process records were not present in the inspected checkout. Without those inputs, a real CLI plan cannot be built from recorded ownership safely.
- Applying plans, TERM/grace/KILL behavior, scope shutdown, remote provider cancellation, untracked process listing, and control API methods remain out of scope for this partial slice. The active OpenSpec tasks list these follow-ups.
- The code-level test forbidding `pkill` or `pgrep` references is not added because there is not yet a CLI stop execution path to guard.
