# Handoff to THE-2525

Base `c3a28ee06c429aba1b5cad20e238c5794cd356c4`, worktree `~/.superzej/worktrees/thegn/b334-the-2570`. The base had the typed map, CLI, and MCP support, but no palette or Symbols UI. The UI action is registered as `open-repo-map`, searchable by `map`, `thegn map`, `semantic.map`, and the CLI's `--worktree`, `--budget`, `--file`, and `--json` terms; it loads the active worktree off-loop, scopes the typed map before budget, reports index state, and copies the JSON envelope explicitly. Files: `crates/thegn-host/src/run.rs`, `crates/thegn-host/src/panel/sections/symbols.rs`, `crates/thegn-host/src/keymap_specs.rs`, `crates/thegn-core/src/repo_map.rs`.

Synthetic tests: `repo_map_is_discoverable_by_cli_spellings_and_dispatches_as_an_action`; `repo_map_scope_and_json_use_the_typed_ranked_map` (includes a rendered scoped view); `repo_map_loading_view_does_not_advertise_copy_before_data_arrives` (loading hint); the scoped selection helper is covered by `repo_map_scope_and_json_use_the_typed_ranked_map`.

Review fixed Symbols Enter so it opens the selected map entity from the map's recorded worktree rather than indexing the unrelated LSP outline. The loading view no longer advertises copy before JSON is available. The panel help documents Enter behavior.

`rustfmt --edition 2024` and `git diff --check` pass. Required `cargo check` and `cargo clippy --all-targets -- -D warnings` attempts for `thegn-core` and `thegn-host`, plus `cargo nextest run -p thegn-host repo_map_`, all stopped before compilation because the Mac bridge could not resolve `the Mac build host`. Review commit: `review: correct repo map row actions`.
