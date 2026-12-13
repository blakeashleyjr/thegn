# Tasks

## 1. Session-name template (thegn-core)

- [x] 1.1 Add `worktree::issue_branch_name(template, provider, identifier,
      title)` in thegn-core honoring `session_name_template` with tokens
      `{identifier}`/`{slug}`/`{provider}` — **unit tests**: template expands
      from issue fields, missing fields defaulted, collisions avoided (the
      worker's `human_base` + `dedupe`), invalid chars sanitized. The host's
      `naming.rs::issue_branch_tail` stays as `b`'s resolver so `b` is
      unchanged.

## 2. Issue → worktree action (thegn-host)

- [x] 2.1 Add the `s` ("start") action over a selected issue in both the Issues
      and Mine sections (existing `b`/`D` keys unchanged), with key handling in
      `crates/thegn-host/src/handlers/tracker.rs` (not `run.rs` — god-file
      ratchet): generalize `pending_issue_link` to `pending_issue_start:
Option<(u64, IssueStartCtx { issue_id, title, body, url, launch_agent })>`
      resolved at `CreateEvent::Done`; create the worktree off-loop via
      `begin_worktree_preset` with `NameSpec::Fixed`, add+focus the group
      (`session::add_group`), and record the `issue_links` binding — **render
      test**: opening the tab is a chrome repaint; gated by `auto_create_worktree`.
      As built: `pending_issue_link: Option<(u64, PendingIssueStart { issue_id,
      issue_ref, agent })>`; an already-linked worktree that is open or
      registered is focused through the sidebar activation door instead of
      creating another; the binding is account-scoped (`link_issue_ref`) when
      the row has an account. Covered by `tracker_tests` plan/link tests; the
      tab open itself is the existing preset path (no new render code).

## 3. Optional agent launch + context seeding (thegn-host)

- [x] 3.1 When `auto_launch_agent` is on, spawn the agent as a visible pane
      reusing the existing `D`-dispatch body: `THEGN_ISSUE_ID`/`TITLE`/`BODY`/
      `URL` env + initial prompt via `direnv_warm::launch_spec_synced` →
      `attach_agent_pane`. Skipped entirely when off or no agent is configured.
      As built: the preset launches the agent; `on_worktree_created` seeds the
      `Done` payload's launch env (`seed_issue_agent_env`) before the pane spawns.

## 4. Config + docs + validate

- [x] 4.1 Add `[issues.start] auto_create_worktree` / `auto_launch_agent` /
      `session_name_template` config with the AI-free defaults documented in
      `config/config.toml.example` + the work-surface doc section
      (`docs/help/panel.md`). A sub-table rather than flat `[issues]` keys:
      depth-2 keys stay out of the shrink-only env-overlay ratchet, and an
      agent-launching switch should stay a reviewed file setting.
- [ ] 4.2 Run `just ci` (fmt-check + lint + build + test + coverage ≥95% core +
      smoke + nix-build + `openspec validate --all --strict`).
