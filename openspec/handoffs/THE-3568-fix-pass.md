# THE-3568 fix-pass handoff

## Reviewed implementation

Reviewed commit: `59310c11f842ecd5fbef4c8113198a61cabba531`.

Source paths:

- `crates/thegn-host/src/theme_rename.rs`
- `crates/thegn-host/src/cmd/theme.rs`
- `crates/thegn-host/src/theme_builder.rs`
- `openspec/specs/theming/spec.md`
- `docs/help/theming.md`

## Decisions and changes

- The rename implementation distinguishes old-file removal as `Removed`, `Changed`, or `Failed(String)`; the CLI reports the filesystem error for `Failed`. Existing `rename_preserves_the_old_file_and_reports_removal_errors` coverage checks the injected permission error and both files on disk.
- Fixed stale calls in `rename_leaves_a_changed_old_file_in_place`: restored the helper import, supplied the remover argument, and asserted `Removed` for an unchanged file and `Changed` for modified and missing files. Disk-preservation checks remain.
- Input-open mouse suppression in `ThemeBuilder::handle_mouse` is already covered by `mouse_clicks_are_ignored_while_save_or_import_input_is_open`, which checks catalog and Apply clicks in Save-as and Import modes.
- Removed the redundant `self.input.is_none()` from the outside-dismiss condition. The earlier input guard already returns.

## Verification

- Builds and tests were not run, as required by this lane. Source-level signature review and diff checks only.
- `just agent-context THE-3568` printed the per-worktree state path, but its parent is read-only and creating the requested issue directory failed. This repository handoff is the fallback.
- AgentMemory citation verification remains unavailable. The installed CLI reports a connected service with unhealthy/noop provider; no memory search/write tool is exposed here. A read-only `/openapi.json` request returned HTTP 404. Do not claim this commit/source citation is verified in AgentMemory.
- Open questions: none beyond central compilation/test execution and AgentMemory citation verification.
