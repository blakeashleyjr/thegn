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
