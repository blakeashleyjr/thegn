Verdict: partial

## Changed files

- `crates/thegn-core/src/lanes.rs`: Added strict serde types for review verdicts and defects, plus a pure fail-closed autoland eligibility policy.
- `openspec/changes/typed-lane-review-verdicts/proposal.md`: Recorded the verdict contract, scope, and dependency on the THE-2963 runner.
- `openspec/changes/typed-lane-review-verdicts/tasks.md`: Marked the implemented core policy and listed remaining integration work.
- `delivery/index.json`: Added the active OpenSpec change entry.
- `delivery/issues.json`: Mapped THE-2965 to the new change.

## Tests added

- `typed_verdict_round_trips_and_unknown_fields_are_rejected`: proves valid typed verdict data round-trips through JSON and unknown fields fail parsing.
- `only_ok_and_fixed_verdicts_are_autoland_eligible`: proves missing and rejected verdicts are ineligible, while `ok` and `fixed` are eligible.

Tests were not run, per the lane instruction forbidding build and test commands on this machine.

## Verification and uncertainties

- Required ratchet script completed and emitted no `ERROR` lines.
- `git diff --check` passed.
- `python3 scripts/delivery_state.py validate` reports 15 existing archive-reconciliation errors in unrelated entries; the new delivery entry is sorted and does not add a validation error.
- I could not verify compilation or test behavior because Cargo and test commands are prohibited here. Specifically, `LaneVerdict` serde derives in `crates/thegn-core/src/lanes.rs` were not compiler-checked.
- No help page was added because this partial slice exposes no CLI or user-facing command.

## Deliberately incomplete

The active THE-2963 OpenSpec tasks show that the lane runner is not implemented yet. This change therefore does not persist verdicts on lane rows, add the authenticated typed report command, run reviewer agents, resolve reviewer tiers or backend fallback, commit sandboxed agent work, or connect verdicts to autoland. Those parts are required for the remaining THE-2965 acceptance criteria and depend on the runner/report channel.
