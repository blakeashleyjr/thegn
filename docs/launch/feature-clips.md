---
title: Feature clip capture brief
type: feat
status: active
---

# Feature clip capture brief

The launch kit needs one short, captioned clip for each headline feature. The
machine-readable shot contract is [`test/demo/feature-clips.tsv`](../../test/demo/feature-clips.tsv);
this page explains how to turn it into media without making unsupported claims.

## Capture contract

- Record each shot for 5–10 seconds at 1280×720 (16:9), with the application
  at least 80 columns wide.
- Burn in the caption from the TSV row as a lower-third for the whole shot.
  Keep the visible UI unobscured; do not rely on audio or narration.
- Start and end on a stable frame. Use a disposable fixture repository and
  fake agent/provider data where the feature permits it. Never record tokens,
  home-directory contents, private repository names, or live customer data.
- Save untracked outputs as `demo-out/feature-clips/<slug>.mp4`. The repository
  stores the shot contract and review evidence, not heavyweight recordings.

## Shot list

| Clip              | Visible beat                                              | Caption                                | Evidence                                                          |
| ----------------- | --------------------------------------------------------- | -------------------------------------- | ----------------------------------------------------------------- |
| `worktrees-tabs`  | Create a worktree and show its tab in the project sidebar | Each worktree is a tab                 | [`workspaces-and-worktrees`](../help/workspaces-and-worktrees.md) |
| `panes-layouts`   | Split a terminal, move focus, and show both live panes    | Split panes, keep the layout           | [`terminal-and-panes`](../help/terminal-and-panes.md)             |
| `command-palette` | Query the palette and land on the matching action         | Every action, one palette              | [`command-palette`](../help/command-palette.md)                   |
| `themes`          | Switch a theme while the workspace recolours              | Preview themes live                    | [`theming`](../help/theming.md)                                   |
| `sandbox-doctor`  | Show a profile and its doctor readiness result            | See the sandbox tier before launch     | [`sandbox-profiles`](../help/sandbox-profiles.md)                 |
| `agents-sandbox`  | Launch a configured agent in a sandboxed pane             | Agents run inside the worktree sandbox | [`sandboxing`](../help/sandboxing.md)                             |
| `merge-review`    | Show the review decision and queue the branch             | Review, then merge from the queue      | [`merge-queue`](../help/merge-queue.md)                           |
| `search`          | Enter a symbol and show bounded matches                   | Find code across the worktree          | [`search`](../help/search.md)                                     |
| `memory-badge`    | Hold on the pane until its memory badge is readable       | Memory pressure stays visible          | [`run.rs`](../../crates/thegn-host/src/run.rs)                    |
| `onboarding`      | Advance from the workspace-model screen                   | Start with a guided tour               | [`onboarding`](../help/onboarding.md)                             |
| `remote-offload`  | Show the remote placement preview without provisioning    | Offload a worktree — preview           | [`environments`](../help/environments.md)                         |

## Review gate

Run `just demo-script-check` before handing the shot list to the capture
operator. It checks that every required feature has exactly one caption, that
the duration stays in range, and that every evidence path still exists. After
capture, review each output against the visible beat and remove any shot that
shows real credentials or an unverified provider result.

The actual recordings, platform-specific fixtures, caption rendering, and
publishing/upload destination remain launch-operator follow-ups; this brief is
deliberately not a claim that those binary artifacts already exist.
