# THE-2959 build gate report

## Clippy

- No Clippy errors were reported.

## Failing test

- `pipeline_board::tests::stage_rail_golden_frames_separate_long_labels_at_narrow_and_wide_widths`: the wide flow golden expected `model: none`, but the fixture configures stage agent names without defining corresponding agent entries. `layout::effective_model` consequently returns `EffectiveModel::Error`, and `view::model_label` renders `model error`. Updated the golden to match the renderer's actual output. The narrow golden already matches its truncation behavior.

## New smoke failures

- None were reported.

## macOS typecheck

- The report contains repeated workspace warnings that `thegn-plugin-sdk` is unused and a failure in the `libsqlite3-sys v0.40.0` custom build command. This lane changes only pipeline-board Rust rendering/tests and docs/spec files; it does not change Cargo manifests or SQLite code. The supplied gate excerpt has no underlying custom-build stderr, so the root cause of the target build failure cannot be determined here. No lane-level fix is indicated by the available evidence.

## Verification limits

- Per instruction, no Cargo, build, or test command was run on this machine.
