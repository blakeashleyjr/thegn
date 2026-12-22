Verdict: partial

## Fixed

- `crates/thegn-host/src/merge_driver_claim.rs`: `claim_is_lost_at` previously treated a lease as live at its exact deadline, unlike the database fence; the existing test `repeated_renewal_errors_stop_the_next_attempt_at_the_confirmed_lease_deadline` now covers just-before, exact, and just-after instants.

## Findings

None. The inspected claim admission, heartbeat, and finish paths showed no additional confirmed bug within this area.

## Checked

- Read `AGENTS.md`, `merge_driver_claim.rs`, `merge_driver_claim_tests.rs`, claim callers in `merge_driver.rs`, the `MergeClaim` definition, database lease predicates in `db_aux.rs`, `docs/help/merge-queue.md`, and the merge queue lease requirements in `openspec/specs/merge-queue/spec.md`.
- The OpenSpec already specifies that a deadline at or before the current time is expired; no documentation change was needed.
- `git diff --check` passed. Build and tests were not run, as instructed.
- The required ratchet command completed but printed many `ERROR` lines for unrelated existing repository-wide conditions, including stale ratchet entries and violations in other files (for example `crates/thegn-proc/src/lib.rs`, `crates/thegn-svc/benches/plugin_framing.rs`, and `crates/thegn-host/src/main.rs`). No reported ratchet violation named either changed file. These out-of-scope ratchet failures prevent a clean ratchet result and were left untouched.

## Tests added

- Updated `repeated_renewal_errors_stop_the_next_attempt_at_the_confirmed_lease_deadline`: proves that transient renewal failures preserve validity just before lease expiry and that the claim is considered lost at and after the exact deadline. Not run locally due to the no-test constraint.

## Uncertainties

- Compilation and test execution are unverified because the lane explicitly prohibits build and test commands. The change only adjusts the existing signed integer boundary comparison and reuses the existing regression test's established helpers.

## Deliberately not done

- Did not change OpenSpec or user help because they already match the corrected behavior.
- Did not edit unrelated files named by the ratchet output; this issue is scoped to `merge_driver_claim.rs` and its tests.
