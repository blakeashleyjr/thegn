# Handoff to THE-2525

Base `c3a28ee06c429aba1b5cad20e238c5794cd356c4`, worktree `/home/blake/.superzej/worktrees/thegn/b334-the-2570`. The base had the typed map, CLI, and MCP support, but no palette or Symbols UI. The UI action is registered as `open-repo-map`, searchable by `map`, `thegn map`, `semantic.map`, and the CLI's `--worktree`, `--budget`, `--file`, and `--json` terms; it loads the active worktree off-loop, scopes the typed map before budget, reports index state, and copies the JSON envelope explicitly. Files: `crates/thegn-host/src/run.rs`, `crates/thegn-host/src/panel/sections/symbols.rs`, `crates/thegn-host/src/keymap_specs.rs`, `crates/thegn-core/src/repo_map.rs`.

Synthetic tests: `repo_map_is_discoverable_by_cli_spellings_and_dispatches_as_an_action`; `repo_map_scope_and_json_use_the_typed_ranked_map` (includes a rendered scoped view).

`rustfmt --edition 2024` and `git diff --check` pass. Mac bridge check attempts for `thegn-core` and `thegn-host` stopped before compilation because SSH could not resolve `ws-mac-1`. Required clippy and targeted nextest remain pending. The per-worktree state path printed by `just agent-context` was not writable, and no Linear/AgentMemory tool is connected, so this file is the local handoff. No commit was created.
