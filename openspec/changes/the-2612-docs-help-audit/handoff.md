# THE-2612 handoff

## Finding

Base `tg/b310-polish` is the worktree's current HEAD at
`c4ef66fac8e251fabb1219033f8900b664a38c0c`. The remote environment pages
already cover Sprites, Vercel, SSH/mosh, their lifecycle commands, and agent
integration. The config-reference and keybindings help pages are generated
from the shipped config example and effective keymap. The CLI page described
agent inventory and backend selection, but did not document the current
`agent run` and `agent result` forms or their flags.

## Change

- Added headless `agent run` and `agent result` command examples and documented
  the prompt/brief-file requirements, variable bindings, environment and
  backend selection, tracking, wait timeout, pull, keep-running, JSON and
  result status behavior in `docs/help/cli.md`.
- No runtime behavior changed; no code crate was changed.

## Verification

- `git diff --check` passed.
- Targeted help registry test was attempted through the required Mac bridge:
  `cargo nextest run -p thegn-host registry_builds_cleanly_from_the_shipped_pages`.
  It did not reach the Mac build host; `macrun` reported it could not ship base
  `c4ef66fac8e251fabb1219033f8900b664a38c0c` because SSH could not access the
  repository. No local Cargo, just, or Nix command was run.
- Linear issue lookup was unavailable because the local thegn daemon was not
  reachable. AgentMemory is not exposed in this session.

## Remaining

This is the launch-relevant CLI documentation slice, not a completed audit of
every `docs/help/` page. The remaining work is a systematic comparison of all
authored help pages against the current CLI, bindings and config definitions,
including auditing the full environments, Vercel and agent-integration pages
for option-level drift. Run the targeted help test through `macrun` after its
SSH repository access is restored.
