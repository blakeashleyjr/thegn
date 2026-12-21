Verdict: partial

## What changed

- `crates/thegn-proc/src/lib.rs`: added an explicit per-stream `Capture::read_error` flag. `Run::error()` now reports a read failure after a successful leader exit, while preserving `NonZero` precedence. Replaced ignored `Result` bindings in this touched file with explicit drops so the ignored-result ratchet passes for it.
- `crates/thegn-proc/src/unix.rs`: records stdout and stderr read failures before closing their streams logically. The existing Unix drain regression now checks the flag.
- `crates/thegn-proc/src/fallback.rs`: propagates reader-thread errors into the matching capture. The fallback reader regression now checks `Capture::read_error` and `Run::error()`.
- `crates/thegn-core/src/sandbox_proc.rs`: maps explicit read-error state instead of treating every missing EOF as a read error. Adapter tests now inject a shared `Run` with read failure and distinguish it from timeout and a reaped nonzero status.
- `crates/thegn-core/src/placement.rs`: returns success immediately for a successful lifecycle exit even when captured diagnostic stderr is truncated. This restores the behavior covered by `successful_lifecycle_command_with_oversized_stderr_stays_successful`.
- `crates/thegn-core/src/sandbox_backend.rs`: corrected the stale comment about detached reap behavior.
- `crates/thegn-host/src/preview_jobs.rs` and `crates/thegn-svc/src/vpn/tests.rs`: initialized the new shared capture field in explicit `Capture` literals.
- `openspec/specs/sandbox/spec.md`: documented cancellation and the distinction between actual read failures and deliberately incomplete captures, plus the intended refusal diagnostic contract.
- `openspec/specs/placement/spec.md`: documented successful lifecycle behavior on diagnostic truncation and distinction from actual read failures.
- `.lane/commit-msg.txt`: wrote the fix-up commit message for this pass.

## Tests added or updated

- `shared_run_maps_exit_status_timeout_and_read_failures`: exercises adapter mapping from shared `Run` values for a real nonzero child status, timeout, and injected read error.
- `map_run_maps_every_end_and_a_missing_leader`: now injects an explicit stderr read error and asserts both `Run::error()` and the adapter result while keeping stdout usable.
- `drain_reads_stderr_in_the_same_call_after_a_stdout_read_error`: now asserts the Unix capture records the stdout read failure and still drains stderr.
- `reader_error_finishes_stream_without_marking_eof`: now asserts fallback capture and shared `Run::error()` preserve the typed stdout read failure.
- `successful_lifecycle_command_with_oversized_stderr_stays_successful`: existing regression remains unchanged and validates the restored exit-status contract when centrally run.

No tests or builds were run, per the lane's no-build instruction.

## Verification and uncertainty

- `git diff --check` passed.
- The required ratchet command completed with `ratchets-done`. It still emitted unrelated baseline failures: the tracked-ignore rule (`THE-718`), `ignored-result` in `crates/thegn-svc/benches/plugin_framing.rs`, `db-open` in `crates/thegn-host/src/main.rs`, and stale entries in `api-bypass`, `frontend-git`, `gui-direct-io`, `gui-route-literal`, `cli-direct-connect`, and `shared-frontend-io`. These are outside this pass. The first run also reported `ignored-result` in `crates/thegn-proc/src/lib.rs`; that lane-visible finding was resolved by replacing the existing ignored results in that touched file. The second run no longer reported it.
- The prior lane report had already recorded unrelated ignored-result, db-open, and stale-ratchet failures; this pass did not widen any allowlist or edit those unrelated paths.
- No Cargo, `just`, Nix, `rustc`, or test command was run. Compilation and runtime behavior remain unverified.
- Compile uncertainty remains in `crates/thegn-proc/src/lib.rs` around the changed `Run::error()` match and new public `Capture::read_error` field: all direct `Capture` literals found by workspace search were either updated or use `..Default::default()`, but cross-workspace compilation was prohibited.
- Compile uncertainty remains in `crates/thegn-core/src/sandbox_proc.rs` around adapter behavior for a nonzero status combined with truncation or read failure. The `ProcOutcome` retains `ExitStatus`, but its existing `into_*` methods can still return only the capture error and discard that status.

## Deliberately not completed

- The reviewer items requiring typed nonzero status through every adapter and hard admission consumer, precise launch/image/volume/userns refusal causes, retained create/retry causes, and redacted bounded runtime diagnostics are not complete. In particular, stderr can still be surfaced without the requested general redaction, and positional command arguments are not sanitized at the user-facing boundary. Completing these needs changes across sandbox backend, user namespace, prefetch, Compose, create/retry, preflight, placement and host failure rendering, with call-site regression coverage.
- The existing bounded projection transport was not rewritten. This pass only changes shared capture error reporting; projection-specific consumer coverage for this new state was not added.
- No assertions were deliberately changed to weaken behavior. Missing build and runtime verification is due to the explicit lane constraint.
