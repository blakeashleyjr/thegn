Verdict: partial

## Changes

- `crates/thegn-svc/src/bridge/mod.rs`: Restored `batch_deadline` and the three-argument `exec_batch_response`, passing the deadline captured at frame receipt into each batch command. Added `do_exec_until` for batch commands with an absolute deadline. Removed the obsolete extra arguments from the three stderr-redaction tests. Corrected the private cancellation-state documentation. Duplicate in-flight cancellable request IDs now receive an error instead of replacing a live registration; registration removal happens after the terminal response, and `serve` waits up to the teardown bound for cancellable workers after EOF.
- `openspec/specs/git-backend/spec.md`: Described confirmed descendant and relay settlement and the unavailable outcome where process-tree cleanup cannot be confirmed.
- `.lane/commit-msg.txt`: Replaced the deleted artifact with a fix-up Conventional Commit message.
- `.lane/handoff.md`: Recorded this pass's source path, verification, and remaining questions. The configured per-worktree handoff directory was not discoverable without running the prohibited `just agent-context` command.

## Tests added

- None in this fix pass. Existing batch deadline tests at `exec_batch_stops_at_its_total_deadline`, `queued_exec_batch_does_not_launch_after_its_deadline`, `exec_batch_within_its_deadline_returns_every_result`, `exec_batch_reply_preserves_display_stdout_when_the_full_frame_fits`, and `exec_batch_rejects_more_than_the_frame_safe_command_count` now match the restored handler contract. They were not run.

## Verification and uncertainty

- Did not run builds, tests, `cargo`, `just`, `nix`, or `rustc`, as required.
- Ran the requested ratchet command. It printed `ERROR: tracked files match committed ignore rules (THE-718 claim is unavailable):` followed by `.lane/commit-msg.txt` and `.lane/report.md`, then `ratchets-done`. These are existing tracked lane artifacts matched by ignore rules; I did not change an ignore allowlist.
- Reviewed all `exec_batch_response` and `do_exec` call sites in `crates/thegn-svc/src/bridge/mod.rs`; the prior arity mismatches are repaired. Compilation and formatting remain unverified.
- Process-tree ownership is still not proven for descendants that leave the process group after closing captured streams. The execution loop still has the reviewed stop-cause, leader-status race, reaped-group signaling, and unbounded `child.wait()` concerns. Therefore the cleanup acknowledgement acceptance is not complete.
- The existing cancellation tests still do not cover cancellation over the wire while queued, duplicate IDs over the wire, EOF teardown through a retained TCP socket, or the out-of-group descendant with closed streams. The older-peer test still does not exercise legacy `exec` on the same scripted connection.
- The ratchet failure prevents reporting a clean lint-ratchet pass. No fix commit exists because this lane explicitly forbids committing; `adf0fd3bc5` is the reviewed base commit for this pass.

## Deliberately not completed

- Did not claim whole-process-tree cleanup or add an unsafe process-group substitute. The existing process seam does not expose an ownership primitive sufficient to prove the required cleanup for escaped descendants.
- Did not add broad new fixtures without being able to run or verify them in this no-build lane. The uncovered regressions remain outstanding and block implementation-ready status.
- Did not implement parent THE-390 enrichment consumers, queues, or GitLoc behavior; those remain out of scope for this lane.
