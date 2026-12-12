# Thegn

- Work in the issue’s worktree. Linear owns scope and status. `just agent-context THE-123` finds specs and handoffs; write new issue handoff notes to the per-worktree state directory it prints. Update OpenSpec when behavior changes.
- Idle client expiry deadlines belong in the event loop's shared earliest-deadline calculation; avoid detached sleepers for replaceable UI state.
- Trace callers with CodeGraph in the current worktree or `just graph-find <symbol>`. Use `rg` for literals.
- Check the [extension recipe](docs/extending/README.md) before changing a surface. Keep core substrate-free and blocking I/O off the event loop.
- Every bug fix ships with a regression test that fails without the fix and passes with it. If an existing test already caught the bug, name that test in the commit message. A test that fails because behavior deliberately changed may be updated, but say so and check the new behavior is itself covered.
- In `nix develop`, run `just quick <crate>` and `cargo nextest run -p <crate> <filter>`. Follow [merge gates](CONTRIBUTING.md#dev-loop).
- Cite the commit and source path in AgentMemory (`project=thegn`). Record decisions, test results and open questions in the issue handoff under the per-worktree state directory.
