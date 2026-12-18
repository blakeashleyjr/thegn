# THE-390-S1-S3 fix-pass handoff

Base implementation commit: `2ff99d9fad` (`fix(panel): route provider Git enrichment through acknowledged bridge`). This fix pass remains uncommitted as required by the lane.

## Changes

- Replaced host tests that called the deleted `read_submodule_scan` helper with service-level scan cancellation coverage before dispatch, between reads, and during the final index read.
- Terminal hunk outcomes now bank unavailable results and repaint, preventing the selected row from immediately requeueing the same failed read.
- Provider panel reads remain unavailable because `BridgeClient` currently verifies only initial process-group cleanup. Local read argv now includes `core.fsmonitor=false`. Bridge reads accept caller deadline and stdout-cap limits, and transport/cleanup uncertainty is represented as `SupervisionFailure`; host consumers retain capacity for that result.
- Scan results preserve typed pointer-diff and state results independently. `.gitmodules` absence is established through index metadata; a present but unreadable file/blob is a state failure.
- The panel hunk operation now retries an unborn `HEAD` against the object-format empty tree through the cancellable runner.
- Hunk, scan, and nested preview workers use `GitLoc::for_worktree_checked`, refusing location DB failures before Git dispatch.
- Updated `openspec/specs/git-backend/spec.md` with authority, containment, failure, and partial-scan behavior.

## Regression evidence added or revised

- `panel_submodule_scan_cancellation_before_dispatch_runs_no_command`
- `panel_submodule_scan_stops_when_cancelled_between_commands`
- `panel_submodule_scan_cancellation_during_last_command_discards_result`
- `panel_submodule_scan_keeps_pointer_diff_when_state_read_fails`
- `panel_submodule_scan_distinguishes_absent_and_unreadable_gitmodules`
- `submodule_scan_unconfirmed_cleanup_keeps_capacity_across_reset`
- `panel_hunks_fall_back_to_object_format_empty_tree_on_unborn_head`
- `acknowledged_completed_provider_response_is_discarded_after_owner_cancel`
- `cancellable_bridge_read_applies_caller_deadline_and_capture_limit_after_cleanup`
- Existing selected-preview test now checks terminal hunk failure is banked and not selected for another fetch.

No build or tests were run, as required. `rustfmt` completed, `git diff --check` passed, and the required ratchet script printed no `ERROR` lines and ended with `ratchets-done`.

## Remaining work / limitations

- Provider panel Git is deliberately unavailable until the bridge can prove whole-process-tree cleanup, including descendants that leave the initial process group.
- The controllable fake provider fixture requested by review is not implemented. In particular, link loss after dispatch and withheld reap acknowledgement are not exercised through panel entry points; neither are provider authority/cwd binding for all three operations.
- The checked-location failure and event-loop hunk-render/requeue paths are not exercised with injected host fixtures. Service-level regressions and the existing PanelUi banking test cover the underlying paths, but central compilation and tests remain necessary.
- The configured per-worktree handoff path under `/home/blake/.local/state/thegn/worktrees/.../pipeline/THE-390/` could not be created because that state filesystem is read-only. This checked-in handoff is the fallback.
- No AgentMemory write tool or save command is exposed in this session. After the primary commits the fix-up, record that final commit and the changed source paths under `project=thegn`.
