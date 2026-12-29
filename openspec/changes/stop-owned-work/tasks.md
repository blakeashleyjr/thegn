# Tasks

- [x] Define pure ownership-based stop plan types and exact worktree matching.
- [x] Select project records through registered project-to-worktree membership.
- [x] Refuse a candidate group when any visible member is the caller, an
      ancestor, or PID 1.
- [x] Retain a recorded owned scope when its leader is absent.
- [x] Add a `thegn stop --project|--worktree --dry-run` owner-labelled report
      for existing dispatch and lane rows; unverifiable legacy identities refuse.
- [x] Add the stop help page and document the current dry-run CLI surface.
- [ ] Persist process PID, process group, start time, boot identity, and scope
      on the pane, dispatch, and lane launch records; refuse legacy rows safely.
- [ ] Add process-table and ownership integration to the CLI, including live
      identity capture and project membership lookup for all owner record types.
- [ ] Implement revalidated TERM, bounded grace (one to sixty seconds, default
      five), KILL, scope stop, outcome summary, and survivor exit status using
      existing bounded process supervision.
- [ ] Add regressions for dry-run process survival, argv decoys, PID reuse,
      caller invocation, protected group members, departed leaders, escaped
      descendants, TERM-ignoring children, and survivor status.
- [ ] Implement `--lanes`, bounded remote job cancellation, and sandbox
      teardown through their providers; test successful and unreachable providers.
- [ ] Implement advisory untracked discovery and require both
      `--include-untracked` and `--yes-untracked` to authorize it.
- [ ] Add lead-confined `stop.plan` and `stop.apply`; exclude apply from worker
      MCP and add an authorization regression.
- [ ] Add a code-level guard against process-name lookup or signalling.
