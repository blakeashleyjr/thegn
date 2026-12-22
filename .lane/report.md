Verdict: done

## Fixed
- `crates/thegn-host/src/cmd/session.rs`: updated both staged snapshot cleanup calls from the removed `RootedDir::remove_file` API to `remove_child_tree`; `dropping_prepared_issue_snapshot_removes_staged_file` proves staged cleanup still happens when publication is abandoned.
- `crates/thegn-host/src/daemon/pipeline_retry.rs`: converted `StagePromptError` from `render_stage` into `anyhow::Error` so `cold_stage_prompt` matches its declared result type; this is an error-type adaptation with no behavior change.

## Findings
None. The supplied gate output contains no test failures. The reported unused `thegn-sandbox-proto` dependency warning is in `thegn-core` and is unrelated to this lane's session changes.

## Checked
Read `AGENTS.md`, the Thegn skill, lane changes in `session.rs` and `stage_prompt.rs`, the current `tg/lanes-trial` `RootedDir` API, `pipeline_retry.rs` callers, and the matching daemon/session help and CLI spec; confirmed the new cleanup API is directory-relative and the typed prompt error implements `std::error::Error`. No build or tests were run as instructed.
