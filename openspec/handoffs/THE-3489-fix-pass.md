# THE-3489 fix-pass handoff

This pass fixes both reviewer findings in `crates/thegn-core/src/viz.rs`.

- The GHz formatter checks the rounded whole-GHz label width. At `-999_500.0` MHz it falls back to `-1.0T`; at `-1_000_000.0` MHz it falls back to `-1T`, avoiding six-cell labels.
- Negative SI formatting tries the next available prefix when the current signed output exceeds five cells. The regressions cover `-900_000.0` W as `-1MW` and `-0.0005` MHz in Auto mode as `-0.5k`.
- The suffix-width comment now accounts for the cell consumed by a negative sign. `openspec/specs/system-monitor/spec.md` now requires trying a larger prefix before clamping a negative mantissa.

The expanded `large_negative_units_keep_their_sign_within_the_gutter_budget` test and the existing `unit_fmt_stays_within_five_cells_in_every_context` test cover these cases. Tests and builds were not run because this lane explicitly prohibits them. The required lint ratchets printed `ratchets-done` without any `ERROR` lines, and `git diff --check` passed.

`just agent-context THE-3489` reported `/home/blake/.local/state/thegn/worktrees/a8657b99dd0a9096ce01615681278344a0b47c9e7ccaad4a0b9341400ca87462/pipeline/THE-3489/`. The directory could not be created because the state filesystem is read-only, so this checked-in handoff is the available record.

The base implementation commit is `768c9bdf64f8bd35ceb72e2c028a5c578443be0d`. This fix pass remains uncommitted as required by the lane. After committing, cite the resulting commit and `crates/thegn-core/src/viz.rs` in AgentMemory under `project=thegn`; no AgentMemory write tool or CLI command is available in this session.

Open items: central named test and full `thegn-core` suite execution, and the post-commit AgentMemory citation. There are no known behavioral questions.
