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

- [ ] 2.1 Add the `s` ("start") action over a selected issue in both the Issues
      and Mine sections (existing `b`/`D` keys unchanged). Create the worktree
      off-loop, focus an existing linked worktree, and record the `issue_links`
      binding. Existing tests cover the pure plan and link selection. Add
      render or end-to-end coverage for both entry points, existing-tab focus,
      shell-tab creation, reopening the DB link, and creation failure before
      marking this task complete. The implementation carries a
      generation-tagged `PendingIssueStart` and uses the sidebar activation
      door for focus.

## 3. Optional agent launch + context seeding (thegn-host)

- [ ] 3.1 When `auto_launch_agent` is on, seed the agent with bounded issue
      context and spawn it as a visible pane; skip agent launch when disabled
      or unavailable. Current host-PTY completion seeds the `Done` payload
      before spawn. Add coverage for a Mine issue with a cold Issues cache and
      verify the launched agent receives context through host,
      native-provider, OCI, and Compose launch paths before marking this task
      complete.

## 4. Config + docs + validate

- [x] 4.1 Add `[issues.start] auto_create_worktree` / `auto_launch_agent` /
      `session_name_template` config with the AI-free defaults documented in
      `config/config.toml.example` + the work-surface doc section
      (`docs/help/panel.md`). A sub-table rather than flat `[issues]` keys:
      depth-2 keys stay out of the shrink-only env-overlay ratchet, and an
      agent-launching switch should stay a reviewed file setting.
- [ ] 4.2 Run `just ci` (fmt-check + lint + build + test + coverage ≥95% core +
      smoke + nix-build + `openspec validate --all --strict`).
