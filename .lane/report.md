Verdict: partial

## Changes

- `crates/thegn-core/src/lanes.rs`: Added `validate_lane_verdict`, applying the dispatch report character limit and terminal-safe text encoding to the summary, defect paths and text, and added tests for over-limit single fields, aggregate reports, and decoded escaped control/format characters. The serde test now asserts the literal lowercase `fixed` wire value.
- `openspec/changes/typed-lane-review-verdicts/specs/lanes/spec.md`: Added strict OpenSpec requirements and scenarios for typed verdict persistence, reviewer-only reporting, fail-closed eligibility, coder-start review ranges, sandboxed commits, and bounded infrastructure fallback.
- `openspec/changes/typed-lane-review-verdicts/tasks.md`: Recorded the validation and spec work as complete; runner-dependent tasks remain open.
- `.lane/commit-msg.txt`: Added the fix-pass Conventional Commit message.

## Tests added

- `typed_verdict_uses_lowercase_wire_values_and_rejects_unknown_fields`: asserts the serialized decision is literally `fixed` and that unknown fields are rejected.
- `verdict_validation_rejects_oversized_fields_and_aggregate_reports`: checks the shared cap on each text field and on the combined report.
- `verdict_validation_encodes_nested_control_and_format_characters`: decodes escaped hostile characters through serde and proves validation encodes them as U+FFFD in every nested text field.

Tests were not run, as required by the lane brief. The prescribed ratchet script printed no `ERROR` lines, and `git diff --check` passed.

## Uncertainties

- `crates/thegn-core/src/lanes.rs`: compilation and test behavior are unverified because build and test commands are prohibited. The validator calls `pipeline_report::report_text` and its public `REPORT_MAX_CHARS`; those definitions were inspected and are public with matching signatures.
- `openspec/changes/typed-lane-review-verdicts/specs/lanes/spec.md`: strict OpenSpec validation was not run, so schema acceptance is unverified.

## Deliberately incomplete

- The THE-2963 lane worker/runner is absent in this branch: the lane API persists queue rows, but no runner claims rows or creates the coder and reviewer dispatch/run identities. Therefore this pass does not add the run-fenced schema and CLI/MCP writes, reviewer-only capability binding, lane JSON/pipeline-board persistence, or the two-pass runner and its regressions. A typed write without those identities could not enforce the requested reviewer authorization.
- The same missing runner prevents wiring start-SHA capture, pending sandboxed commits, zero-commit review skipping, and typed infrastructure outcomes into fallback attempts. `AgentRunOutcome` currently has no quota/backend-unavailable variants. The corresponding config resolution, config-reference ratchets, user help/CLI documentation, and fake-agent end-to-end tests are left for the runner integration; documenting a command that does not exist would misstate the current UX.
- No delivery entries were changed: this OpenSpec change already has active delivery entries, as the reviewer noted.
