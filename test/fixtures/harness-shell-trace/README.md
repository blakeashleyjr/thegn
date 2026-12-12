# Stock-harness shell entry-point trace (THE-2333)

Reproducible fixture: runs a pinned stock harness in a disposable `git init` checkout, with a
`PreToolUse` hook that logs every tool call and routes `Bash` to a harmless stub delegate
(`delegate.sh`). The delegate records one receipt per `tool_use_id`, never executes the command,
runs under `env -i`, and refuses re-entry (`THEGN_DELEGATE_DEPTH`).

    OUT=/tmp/trace ./run-claude.sh builtin|absolute|pipeline|alternate|subagent|edit|login [claude flags]
    OUT=/tmp/trace ./run-claude-interactive.sh      # TUI via tmux
    HOOK_MODE=observe ...                           # log only, do not deny

Needs `claude`, `jq`, `git`, `tmux` and a logged-in harness. Verdict and observations:
`openspec/changes/add-command-authority/harness-compat.md`.

Compatibility record shape: harness, version, mode, substrate, ownership, per-entry-point result.
