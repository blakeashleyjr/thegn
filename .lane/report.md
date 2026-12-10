# THE-2370 gate follow-up

## Reviewer findings

1. **Post-baseline inbox fact qualification — fixed in `99dc6bbd52`.** The
   scenario now says a later item is submitted for evaluation against matching
   inbox rules, routing may omit its stored row, a replay with an existing row
   suppresses the duplicate fact, policy can skip a match (including budget or
   pause), and admitted runs are capped at `review`. This matches
   `crates/thegn-host/src/daemon/producers/inbox.rs` and
   `crates/thegn-host/src/automation_runtime.rs` on `tg/lanes-trial`.
2. **Inbox fixture walkthrough — already resolved in `d22ede7ac4`.**
   `docs/help/inbox.md` provides a named `inbox_item` rule with the fixture's
   matching account, kind and label selectors; says to run the fixture from the
   source checkout root or use an absolute path; and separates the existing-row
   listing check from fixture rule evaluation.
3. **Autopilot budget retry promise — already resolved in `d22ede7ac4`.**
   `openspec/changes/fold-autopilot-into-rules/proposal.md` and
   `delivery/index.json` limit retry-on-refresh to admission-time budget
   refusal and explain that execution-time recheck failures are recorded as
   failed without restoring the once-per-key ledger.
4. **Coordinator acceptance evidence — still open.** No evidence or command
   output for a post-baseline intake and a synthesized autopilot run at `review`
   within budget is present in this worktree. The fixture dry run demonstrates
   rule evaluation only. `delivery/index.json` continues to mark live
   verification open; THE-2370 should not be closed until the coordinator
   records that evidence, the command used, and link validation on the landed
   revision.
5. **Selector names nit — already resolved in `d22ede7ac4`.** The inbox
   proposal spells out `inbox_account`, `inbox_kind` and `inbox_label`.

## Gate and uncertainty

- The reported gate contained review findings but no build or test failures.
  No Rust or manifest code changed in this follow-up.
- Per instruction, no `cargo`, `just`, `nix`, `rustc`, build, test or live
  verification command was run. The central Clippy and nextest gate remains the
  coordinator's responsibility.
- I am unsure whether the coordinator has since performed live acceptance
  checks outside this worktree. No such evidence was available here, so I have
  not claimed those checks passed.
