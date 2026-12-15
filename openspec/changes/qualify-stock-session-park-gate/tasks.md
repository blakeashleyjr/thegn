# Tasks

- [x] Add a pure stock-session park eligibility gate with explicit blockers.
- [x] Cover positive, recovery-prerequisite, and live-veto cases.
- [x] Pin Claude's assigned-ID argument and one-shot print resume command
      shapes in core tests; cover Stop-hook work, drafts, approvals, background
      tools, and disabled persistence as park vetoes.
- [ ] Add a disposable host-launcher process fixture proving assigned-ID args
      reach the launched process and launch-time capture matches native state.
- [x] Add the agent behavior delta.
- [ ] Wire pinned Claude and Codex adapters to native state and a final
      post-admission recheck; the current pure command builders are not wired
      into interactive launch or native ID capture.
- [ ] Attach pinned Codex qualification evidence separately for TUI, headless
      exec, and app-server. Record CLI version, OS, pane, cwd, permission
      profile, exact thread and turn IDs, observations, and unsupported-mode
      blockers. For app-server, record terminal turn status and outstanding
      request IDs, reconnect and initialize, resume and read the exact thread,
      and admit input only after the last turn is verified. Use the pinned
      [resume](https://raw.githubusercontent.com/openai/codex/rust-v0.174.0/codex-rs/app-server-protocol/schema/json/v2/ThreadResumeParams.json),
      [thread read](https://raw.githubusercontent.com/openai/codex/rust-v0.174.0/codex-rs/app-server-protocol/schema/json/v2/ThreadReadParams.json),
      [turn completion](https://raw.githubusercontent.com/openai/codex/rust-v0.174.0/codex-rs/app-server-protocol/schema/json/v2/TurnCompletedNotification.json),
      and [request resolution](https://raw.githubusercontent.com/openai/codex/rust-v0.174.0/codex-rs/app-server-protocol/schema/json/v2/ServerRequestResolvedNotification.json)
      schemas. For every passing mode, prove one unique next turn after disk
      restart and continued usability of the other same-cwd thread and shared
      server. Current record: all three modes blocked/unrun because this lane
      environment has no TTY/pane, pinned Codex permission profile, controlled
      sessions, or observed thread/turn IDs; app-server status and outstanding
      requests are unavailable.
- [ ] Exercise PID reuse, ambiguous matching, input arriving during drain,
      active approvals, independently owned work, interrupted and failed turns,
      and a lost result acknowledgement with no automatic resubmission. Add
      regression fixtures for any safety logic introduced. Current evidence:
      blocked/unrun; no Codex safety logic or transport fixture was introduced.
- [ ] Publish local-client memory and shared-daemon allocation as separate
      measurements. Current evidence: unavailable because no controlled Codex
      process tree or app-server was running.
- [ ] Implement encrypted portable manifest publication and generation-fenced
      single-owner wake with delivery reconciliation.
- [ ] Run the live disposable Claude fixture with an authorized test identity:
      two same-cwd interactive sessions, captured IDs, allowlisted profile,
      workspace/terminal identity, last completed turn, and one unique next
      input; record pinned CLI/OS, baseline RSS, old-process state, and same-pane
      wake timing. Verify the resumed input appears in the original conversation.
- [ ] Exercise missing transcript, uncertain identity, stale permissions,
      competing wake requests, capture failure recovery, and one-shot checkpoint
      handoff at process exit; prove one wake owner and preserve recoverable state.
- [ ] Qualify native same-tab restart per CLI, OS, adapter and launch mode,
      including persistence disabled and live Stop-hook, draft, approval, and
      background-tool cases.
- [ ] Compare whole-VM restore on supported dedicated guests and publish the
      1-minute, 1-hour and 48-hour measurements.
- [ ] Run `just ci` after the qualification work lands.
