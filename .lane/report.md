Verdict: partial

## Changes

- `crates/thegn-svc/src/bridge/mod.rs`: Added the opt-in `exec.read.cancellable` RPC, request-bound client cancellation handle, cancellation RPC, server-side cancellation registry, queued cancellation acknowledgement, typed outcomes, and a strict process-group cleanup path. Added loopback tests for running and queued cancellation, unrelated requests, pipe-holding descendants, timeout/truncation, old peers, and transport loss.
- `openspec/specs/git-backend/spec.md`: Documented compatibility, typed final outcomes, cleanup acknowledgement, and transport-loss behavior.
- `.lane/commit-msg.txt`: Added the requested Conventional Commit message.

## Tests added

- `cancellable_bridge_read_cleans_up_its_tree_and_allows_other_requests`: checks cancellation cleanup for a descendant and that unrelated RPC traffic continues.
- `cancellable_bridge_read_reports_timeout_and_truncation`: checks typed timeout and output exhaustion results.
- `cancellable_bridge_read_is_unavailable_on_an_old_agent`: checks old-peer compatibility.
- `cancellable_bridge_read_fails_if_transport_drops_during_cleanup`: checks transport loss cannot produce a successful acknowledgement and cleanup continues server-side.
- `bridge_admission_acknowledges_cancellation_while_request_is_queued`: checks queued cancellation is acknowledged before worker capacity becomes free.

## Verification and uncertainty

- Did not run builds or tests, as required by the lane instructions.
- The required lint ratchet command completed and printed `ratchets-done` with no `ERROR` lines.
- `git diff --check` completed without findings before the OpenSpec edit.
- Compilation remains unverified. `crates/thegn-svc/src/bridge/mod.rs` was adapted from commit `3290d0dfcd` against the newer deadline-based runner, and the process cleanup branch is platform-specific. No cargo or rustc command was run.
- The typed timeout outcome still uses elapsed time after `do_exec_with_timeout` returns (`cancellable_exec_response`), so time spent waiting for cleanup may be mistaken for an execution timeout. This does not satisfy the retry note to record the actual stop cause; the output runner needs to return that cause explicitly.
- The previous verifier failure reported exit status `-1` instead of `7` at the bridge test around line 4858 of the earlier attempt. The current change does not yet fully establish preservation of an exit status racing with cancellation. This needs focused review and correction before the lane is implementation-ready.

## Deliberately not done

- Did not implement Git service or `GitLoc` consumers, enrichment queues, or ownership changes from parent THE-390; these belong to other lanes.
- Did not change legacy `exec` or `exec.batch` protocol behavior.
- Did not run tests or builds because the lane explicitly forbids them.
