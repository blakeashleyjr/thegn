Verdict: partial

## What changed

- `crates/thegn-core/src/sandbox_proc.rs`: made the `into_stdout*` and `into_stderr` adapters return `Result` with `thegn_proc::ProcError`, and added a distinct `ProcOutcome::Cancelled` variant. `map_run` now preserves cancellation rather than folding it into wait. Added `outcome_adapters_keep_output_limit_wait_and_nonzero_distinct` to check output-limit, reap and nonzero results remain distinct.
- `crates/thegn-core/src/sandbox.rs`: changed sandbox subprocess wrappers to return typed results, updated consumers to match errors or explicitly use soft fallback conversions, and retained typed errors from stdin-fed create commands in the final diagnostic. Replaced private intra-doc links with code text.
- `crates/thegn-core/src/sandbox_compose.rs`: updated Compose outcome matches to handle typed results and cancellation explicitly while preserving fail-closed handling. Added `ComposeError::Cancelled` so cancellation remains distinct through Compose startup and verification.
- `crates/thegn-core/src/placement.rs`: changed bounded transport handling to match typed outcomes and report capture/read failures instead of accepting a successful exit with unreadable stderr.
- `crates/thegn-core/src/sandbox_backend.rs`, `sandbox_prefetch.rs`, and `sandbox_userns.rs`: updated probe consumers for the typed wrapper results while retaining their existing soft fallback behavior.
- `crates/thegn-core/src/bundle.rs`: explicitly maps the soft secret resolver fallback and updated its timeout assertion for typed errors.
- `crates/thegn-core/src/sandbox_tests.rs`: updated flood and stdin timeout assertions to check typed output-limit and timeout errors.

## Tests added or updated

- Added `outcome_adapters_keep_output_limit_wait_and_nonzero_distinct`: checks output cap and reap failures remain typed, while a nonzero process remains a captured exit result with `success == false`.
- Updated `output_with_timeout_flood_is_bounded` and `stderr_with_timeout_flood_is_bounded`: each checks the matching stream's `ProcError::OutputLimit`.
- Updated `stderr_with_timeout_stdin_kills_and_reaps_on_timeout`: checks `ProcError::TimedOut`.
- Updated existing adapter and timeout assertions for `Result` return values.
- No tests were run, per lane instruction.

## Verification and uncertainty

- `git diff --check` passed.
- The required ratchet command completed and printed `ratchets-done`, but it also printed many `ERROR` lines in unrelated files, including stale ratchet entries across `crates/thegn-host`, `gui`, and `test/`, plus `ignored-result` and `db-open` findings. I did not widen allowlists or alter unrelated files. The requested no-`ERROR` condition is therefore not met.
- Cargo, `just`, Nix, `rustc`, and tests were not run. Compilation and runtime behavior remain unverified, including Windows behavior.
- Compile uncertainty is concentrated at the changed typed wrapper signatures in `crates/thegn-core/src/sandbox.rs:62-125` and their fallback conversions in `crates/thegn-core/src/sandbox_backend.rs:641`, `sandbox_userns.rs:254`, `bundle.rs:428`, and the same-file probe callers. These use existing `Option` fallback semantics via `.ok()`; a compile could not be performed to confirm every inferred result type.
- `crates/thegn-core/src/sandbox_compose.rs:2489-2530` now maps cancellation to a dedicated `ComposeError::Cancelled`; runtime cancellation is not directly exercised by these Compose wrappers because they currently use a non-cancelled bounded runner.
- `crates/thegn-core/src/placement.rs:1035-1063` now returns capture failures as visible errors. This fail-closed behavior was reasoned from the previous logic but not runtime-tested.

## Deliberately not done

- Did not edit OpenSpec: this change updates internal error propagation and does not intentionally change user-visible subprocess behavior.
- Did not change projection transport or process-tree supervision. Inspection confirmed `crates/thegn-svc/src/projection/mod.rs:380` delegates to the shared `thegn_proc::run` facility, with regression tests including `bounded_transport_returns_by_deadline_when_a_descendant_holds_the_pipe`, `bounded_with_cancel_leaves_no_descendant`, and `transport_error_repeated_timeouts_leave_no_descendants` already present.
- Did not fix repository-wide ratchet errors because they span unrelated files and the lane instructions prohibit widening allowlists or unrelated changes.
