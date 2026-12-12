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

| Clip              | Visible beat                                                       | Caption                               | Evidence                                                                                                                      |
| ----------------- | ------------------------------------------------------------------ | ------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------- |
| `worktrees-tabs`  | Create a worktree and show its tab in the project sidebar          | Worktrees, grouped by project         | [`center_tabs_show_worktree_label_and_chips`](../../crates/thegn-host/src/chrome_tests.rs)                                    |
| `panes-layouts`   | Split a terminal, move focus, and show both live panes             | Split panes and move focus            | [`split_wraps_the_target_leaf`](../../crates/thegn-ui-core/src/center.rs)                                                        |
| `command-palette` | Query the palette and land on the matching action                  | Find an action in the palette         | [`command_palette_surfaces_every_registered_keybind`](../../crates/thegn-host/src/palette.rs)                                 |
| `themes`          | Switch a theme while the workspace recolours                       | Theme changes update the workspace    | [`theme_change_is_delivered_once_per_generation_and_invalidates_cache`](../../crates/thegn-host/src/apps/mod.rs)              |
| `sandbox-doctor`  | Show a profile and its doctor readiness result                     | Check sandbox readiness before launch | [`doctor_separates_authority_inputs_and_contained_state`](../../crates/thegn-host/src/build_cache.rs)                         |
| `agents-sandbox`  | Launch a configured agent in a sandboxed pane                      | Configured agents launch in a sandbox | [`autonomous_agent_bwrap_sandbox_commits_in_its_worktree_and_cannot_write_outside`](../../crates/thegn-host/src/agent_run.rs) |
| `merge-review`    | Show the review decision and queue the branch                      | Review a branch, then queue it        | [`merge_queue_row_scores_when_parseable`](../../crates/thegn-host/src/attention_status.rs)                                    |
| `search`          | Search pane history for a symbol and show the match                | Find a match in pane history          | [`search_walk_steps_forward_and_back_with_wrap`](../../crates/thegn-host/src/search.rs)                                       |
| `memory-badge`    | Open the memory details view and show its available/free breakdown | Inspect memory details                | [`memory_popup_breakdown_has_available_then_optional_free`](../../crates/thegn-host/src/detail_tests.rs)                      |
| `onboarding`      | Advance through workspace setup and show the path fields           | Set up workspace paths                | [`paths_write_only_changed_values`](../../crates/thegn-host/src/onboarding.rs)                                                |
| `remote-offload`  | Show the remote placement preview without provisioning             | Preview remote placement              | [`remote_placement_creates_no_placeholder`](../../crates/thegn-host/src/agent_exec_config.rs)                                 |

## Review gate

Run `just demo-script-check` before handing the shot list to the capture
operator. It checks that every required feature has exactly one caption, that
the duration stays in range, and that every evidence path still exists. After
capture, review each output against the visible beat and remove any shot that
shows real credentials or an unverified provider result.

The actual recordings, platform-specific fixtures, caption rendering, and
publishing/upload destination remain launch-operator follow-ups; this brief is
deliberately not a claim that those binary artifacts already exist.
