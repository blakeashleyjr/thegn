# Tasks

- [x] 1. Confinement: `agents.run` is allowed on conditions, checked by `check_agent_run`
- [x] 2. Control route, request and reply types, daemon admission, budget and start
- [x] 3. MCP: list `agents_run` for the Lead and forward it to the daemon
- [x] 4. Unit tests: confinement table, budget cap, refused fields, registered worktrees, forwarding
- [x] 5. Help pages, Lead skill, generated route table and schema
- [x] 6. Test the launch for an issue with no worktree: admission, a real worktree, the roster row and
      the confined open, with a stub in place of the tracker, the sandbox floor and the spawn
- [x] 7. Review fixes: no create hooks, an optional Lead prompt, and refusals before anything is
      created for an unknown agent and for an issue autopilot is working on
- [ ] 8. File the follow-up issue for a Lead-chosen `base` and `placement`
