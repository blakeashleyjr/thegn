//! Migration notes: how the TUI moves onto this model with **no behaviour
//! change**, what the reducer reproduces, and what it leaves for later cuts.
//!
//! Documentation only. Every host reference is `crates/thegn-host/src/…:line`
//! as of the review (2026-11-18); each expected value in
//! `session/tests/fidelity.rs` and `tests/effects.rs` quotes its line.
//!
//! # 1. Host path to op
//!
//! | Host path | Op (client resolves ids first) | Notes |
//! | --- | --- | --- |
//! | `close.rs:36-48` close-pane | [`ClosePane`](super::SessionOp::ClosePane) | focus to first leaf iff the focused pane went; `CenterTree::remove` is now atomic |
//! | `close.rs` close-tab / `Session::close_active_tab` `session.rs:1135-1148` | [`CloseTab`](super::SessionOp::CloseTab) `Interactive` | renumber digit titles |
//! | `pty_drain.rs:1770-1777`, `workspace_pool.rs:262-266` exited tab | `CloseTab` `Exited` | clamp only; no decrement, no renumber |
//! | `close_smart` | client: [`ClientView::close_focused`](super::ClientView::close_focused) | resolved to `ClosePane`/`CloseTab` |
//! | next-tab / prev-tab | client: [`Navigate::CycleTab`](super::Navigate) | resolved to `SelectTab` |
//! | new-pane `run.rs:27161-27201` | [`SplitPane`](super::SessionOp::SplitPane) | `resolve_smart_split`; limit 16 |
//! | new tab `run.rs:28052-28075` | [`AddTab`](super::SessionOp::AddTab) | tool tab = slot with `tool` |
//! | keyboard focus `run.rs:27585`, `pane_zoom.rs:281-291` | [`ActivateStackMember`](super::SessionOp::ActivateStackMember) | **not** `FocusPane` |
//! | click in content, lift that never moved `run.rs:17525-17535` | [`FocusPane`](super::SessionOp::FocusPane) | |
//! | keyboard resize `pane_geometry.rs:17-31` | [`ResizePane`](super::SessionOp::ResizePane) `drag: false` | |
//! | border drag `run.rs:17495-17514` | `ResizePane` `drag: true` per step | one write on release |
//! | keyboard swap `pane_geometry.rs:54-66` | [`SwapPanes`](super::SessionOp::SwapPanes) | neighbour via `resolve_swap_neighbor` |
//! | drag swap / anchor `run.rs:17542-17556` | `SwapPanes` / [`AnchorPane`](super::SessionOp::AnchorPane) | focus untouched |
//! | worktree/tab switch `switch.rs`, `sidebar_activate.rs` | [`ActivateGroup`](super::SessionOp::ActivateGroup) / [`SelectTab`](super::SessionOp::SelectTab) | |
//! | background worktree creation `creating.rs:81-86` | [`AddGroup`](super::SessionOp::AddGroup) `activate: false`, `creating: true` | then [`SetGroupCreating`](super::SessionOp::SetGroupCreating) |
//! | warm adoption `session.rs:965-979` | [`SessionModel::adopt_group_op`](super::SessionModel::adopt_group_op) with `activate: false` | |
//! | apply/import layout `run.rs:6389-6420` | [`ApplyLayout`](super::SessionOp::ApplyLayout) with all-new ids and `startup_input` | old panes released (killed) |
//! | move-tab-left / -right `run.rs:28396-28402`, `Session::move_active_tab` `session.rs:1275`; tab-strip drag `Session::move_tab_to` | [`MoveTab`](super::SessionOp::MoveTab) | client resolves "before which tab" by id (no wrap; `None` = last), so a stale op still means the same thing; the active tab keeps its identity wherever it lands |
//! | break-pane-to-tab `run.rs:28403-28414`, `Session::break_pane_to_tab` `session.rs:1337` | [`BreakPaneToTab`](super::SessionOp::BreakPaneToTab) | new tab placeholder; sole pane refused (`LastPane`); at `MAX_TABS_PER_GROUP` refused (`TabLimit`; the host has no tab cap); host's `grow = Tiled` resets are the client's own zoom |
//! | move-pane-to-prev/next-tab `run.rs:28415-28426`, `Session::move_pane_to_adjacent_tab` `session.rs:1365` | [`MovePaneToTab`](super::SessionOp::MovePaneToTab) | client resolves the adjacent tab id (no wrap); beside the target's focused pane; the model also enforces `MAX_PANES_PER_TAB`, which the host does not on this path (a target tab at 16 panes is `PaneLimit`) |
//! | promote to pin `run.rs:28439-28470` | [`PromotePaneToPin`](super::SessionOp::PromotePaneToPin) | moves pane identity and slot into shared pin membership |
//! | unpin | [`UnpinPane`](super::SessionOp::UnpinPane) | one process release |
//! | pin strip visibility / sizing | `TogglePinStrip`, `GrowPinStrip`, `ShrinkPinStrip` | shared snapshot and delta state |
//! | sole pane died `pty_drain.rs:1609-1655`, `panes.rs:1660-1673` | [`RespawnPane`](super::SessionOp::RespawnPane) | the id is kept |
//! | park a workspace `workspace_pool.rs` | [`CloseGroup`](super::SessionOp::CloseGroup) `Detach` | |
//! | worktree rename `worktree_rename.rs:304-305`, `creating.rs:194-204` | [`RenameGroup`](super::SessionOp::RenameGroup) | |
//! | sidebar reorder `sidebar_reorder.rs:265-281` | [`ReorderGroups`](super::SessionOp::ReorderGroups) | |
//! | materialize result `panes.rs:1490-1497` | [`SetPaneSession`](super::SessionOp::SetPaneSession) | replaces the host's leaf-id remap |
//!
//! Deliberate behaviour differences, each recorded where the host would
//! otherwise be copied:
//!
//! * `CenterTree::remove` of a stack member **before** the expanded one keeps
//!   the same pane expanded (the host silently expanded its neighbour).
//! * `CenterTree::remove` of the sole member of a nested stack now removes the
//!   branch (the host left an empty stack: a blank hole and an orphaned PTY).
//! * Closing a tab *before* the active one by id, interactively, keeps the same
//!   tab active; no host path does this.
//! * A restored tree is repaired rather than discarded or kept broken.
//! * `MoveTab` never changes *which tab is active* (the host's drag
//!   `move_tab_to` also activates the dropped tab; a keyboard move moves the
//!   active tab, so it stays active). `BreakPaneToTab` and `MovePaneToTab` do
//!   change the group's shared active tab, as `AddTab` and the host do, which
//!   moves the shared focus of any *following* client; there is no general
//!   "cannot yank another client" property.
//! * The model enforces limits the host does not on these paths:
//!   `MAX_TABS_PER_GROUP` on `BreakPaneToTab` (`TabLimit`) and
//!   `MAX_PANES_PER_TAB` on `MovePaneToTab` (`PaneLimit`; the host can exceed
//!   16 panes through `move_pane_to_adjacent_tab`).
//! * A pane that moves between tabs is not spawned again if it was already
//!   eligible (the plan is diffed by pane id); the authority must in any case
//!   never respawn a pane it already holds a runtime for.
//! * After `BreakPaneToTab` / `MovePaneToTab` the source tab's focus, when the
//!   moved pane held it, goes to the first pane in tree order (as for
//!   `ClosePane`); the host picks the most recently focused survivor from its
//!   focus history, which the model does not keep.
//! * Two members of one stack can be swapped (they trade places); the tree used
//!   to panic.
//!
//! **TODO (slice 16, F4 of review R12): op vocabulary versioning.** The three
//! rearranging ops are variants an older peer cannot decode. Before
//! `session.apply` carries them: (a) advertise a `Hello.features` string (for
//! example `session.ops.rearrange.v1`) that a client checks before sending
//! them, and (b) make a follower that cannot decode a delta request a snapshot
//! (`Replica::resync`) instead of dropping the stream. Tracked in
//! `openspec/changes/add-native-client/tasks.md` (4.3).
//!
//! # 2. Persist cadence
//!
//! `PersistLayout(Now)` is the host's synchronous `persist_session_layout`;
//! `Debounced` is a coalesced write for ops where the host writes nothing at
//! that moment (the change reaches the database with its next full persist) or
//! that arrive as a stream. The authority debounces; a follower never persists.
//!
//! | Op | Effect | Host |
//! | --- | --- | --- |
//! | `FocusPane`, `ActivateStackMember` | none | `run.rs:27525-27597`, `pane_zoom.rs:281-291` persist nothing |
//! | `SelectTab`, `ActivateGroup` | `PersistActive` | `persist_active_focus`, `run.rs:6791` |
//! | `MoveTab`, `BreakPaneToTab`, `MovePaneToTab` | `Now` | `persist_session_layout` after each, `run.rs:28396-28426` |
//! | `SplitPane`, `AddTab`, `AddGroup`, `RenamePane`, `SetGroupCreating`, `SetPaneSession`, `RespawnPane` | `Debounced` | no synchronous persist |
//! | `ResizePane { drag: true }` | `Debounced` | one persist on release, `run.rs:17513` |
//! | `ResizePane`, `SwapPanes`, `AnchorPane` | `Now` | `pane_geometry.rs:28,66`, `run.rs:17555` |
//! | `ClosePane`, `DetachPane`, `CloseTab`, `CloseGroup`, `RenameTab`, `RenameGroup`, `ReorderGroups`, `ApplyLayout` | `Now` | `close.rs:36-48`; the rest are the conservative choice (the host's callers persist) |
//!
//! `persist_session_layout` runs `capture_pane_state` (`/proc` reads plus a
//! scrollback copy per pane). The authority performs it, from live panes, into
//! [`Captures`](super::Captures) — it is not an op and never reaches a client.
//!
//! # 3. The differential test (to be added inside `thegn-host`)
//!
//! `thegn-host` is a binary crate, so this crate cannot link it; the parity
//! tests here are table-driven with the host line each value came from. The
//! migration lane adds the comparison that actually gates "no behaviour change",
//! in `crates/thegn-host/src/`, as a `#[cfg(test)]` module:
//!
//! 1. **Fixture.** A `Session` (the loop's own type) and a [`SessionModel`](super::SessionModel)
//!    built from the same description: groups, tabs, trees with nested splits
//!    and stacks, focus, active pointers. Use `Tab::from_persisted` on rows the
//!    host's `Session::to_row` produced, so the persistence encoding is covered.
//! 2. **Op generator.** The `gen_op` of `session/tests/prop.rs`, copied or
//!    exposed behind a test feature, producing ops that carry real ids.
//! 3. **Two executors per op.**
//!    * Host side: call the loop's *current mutators* —
//!      `close::close_pane`/`close_tab` (with a stub `Panes`),
//!      `pane_geometry::resize`/`swap`, `pane_zoom::activate_stack_member`,
//!      `Session::{close_active_tab, close_active_group, add_group,
//!      switch_to_tab}`, `pty_drain::detach_exited_terminal`,
//!      `workspace_pool`'s pane-exit arm, `replace_single_dead_center_pane`, and
//!      the split / new-tab / pane-lift arms extracted from `run.rs` into
//!      functions first (the `Action::NewPane` arm, the border-drag arm, the
//!      pane-lift commit).
//!    * Reducer side: `SessionModel::apply`.
//!      The mapping from op to host call is the table in section 1.
//! 4. **Projection.** After each op, project both sides to
//!    `(groups: name, kind, path; tabs: title, tree, focused pane; the active
//!    group and tab index; the set of panes that exist)` and `assert_eq!`. Pane
//!    ids differ by construction, so compare trees after renaming leaves to
//!    their order of first appearance. Compare the *set of live panes* too, so
//!    an orphaned PTY (`panes.table` entry with no leaf) is a failure.
//! 5. **Persist cadence.** Record the host's persist calls (a counter behind
//!    `persist_session_layout{,_cached}` / `persist_active_focus` under
//!    `cfg(test)`) and compare with the op's
//!    [`PersistWhen`](super::PersistWhen) class from the table in section 2.
//! 6. **Spawn cadence.** Compare the host's `prewarm_requests` + active-tab
//!    materialize set after each op with
//!    [`SessionModel::materialize_plan`](super::SessionModel::materialize_plan).
//! 7. **Expected, recorded divergences** are the bullets in section 1; the test
//!    carries them as an explicit allow-list so a *new* divergence fails.
//!
//! # 4. Left for the lane that moves the drawer and pin runtimes
//!
//! Not modelled here, deliberately; each is state the TUI keeps today and must
//! keep until its runtime moves:
//!
//! * **Drawer runtime** (`DrawerRuntime`, `drawer::toggle_files`, the
//!   `drawer_state` file): occupant per worktree and its pane.
//! * **Pin process supervisor and corner** (`PinSupervisor`, `pins.rs`):
//!   restart policy, placements, summon and persistence integration. Shared
//!   pane membership plus strip visibility and ratio are represented by
//!   [`SessionModel`](super::SessionModel); GUI/TUI routing and runtime handoff
//!   remain in the client integration lane.
//! * **Plugin app tabs** (`AppTabDescriptor`, `handlers/plugins.rs:277`): tabs
//!   that are not PTYs.
//! * **Workspace sessions and the resident pool** (`workspace_pool`,
//!   `resident_pool_limit` eviction). Per-workspace active memory *is* modelled
//!   ([`SessionModel::workspace_active`](super::SessionModel)).
//! * **Group replace/prune** (`merge_lifecycle.rs:1702-1709`,
//!   `hydrate.rs:774-819`): a batch `CloseGroups`/`ReplaceGroup`. `CloseGroup`
//!   with `Detach` covers the prune; replacement is close + add.
//! * **Materialization bookkeeping** keyed by `(group, tab)` — `loading_state`,
//!   `materialize_inflight/failed`, `prewarm_inflight/failed`, `halt_dismissed`,
//!   `respawn_crash_count`, `shell_watchdog_*`, `center_dormant`: runtime, to be
//!   re-keyed by [`TabId`](super::TabId); that is the point of stable ids.
//! * **Spawn intent per leaf** beyond `startup_input`: `missing_leaves`, the
//!   attach plan and surplus grafts (`worktree_attach.rs`).
//! * **Pane-keyed runtime in `Panes`**: `editor_files`, `dispatch_panes`,
//!   `spawn_times`, `pending_relaunch`.
//! * **`sync_panes`**, **zone/zone-zoom** (`focus.zone`, `effective_zoom`),
//!   **mouse gesture state** (`pane_border_grab`, `pane_lift`): local to a view.
//! * **Terminal registry snapshot** (`sidebar_db_terminals`), which decides
//!   close-versus-keep for terminal groups.
//! * **Session-end hooks** (`worktree_lifecycle::session_end_once`, fired from
//!   close-tab `close.rs:110-126`): an authority effect (`TabClosed { path }`)
//!   is still missing.
//! * **PTY sizing** with several attached views (one PTY, N candidate sizes):
//!   the daemon needs a policy (smallest attached view, or last active, as
//!   tmux does). [`ViewEffect::LayoutChanged`](super::ViewEffect) is the hook.
//!
//! # 5. What the host must change to adopt this
//!
//! * Key `Panes.table` by model [`PaneId`](crate::center::PaneId) and delete
//!   `reserve_ids` and the materialize remap (`panes.rs:1490-1497`,
//!   `session.rs:852-879`): materialize becomes `SetPaneSession`. This is the
//!   largest structural cost.
//! * Seed no group with the shared `Leaf(0)`: mint model ids
//!   (`WorktreeGroup::new`, `Tab::new`, and the sites in `creating.rs`,
//!   `review_handoff.rs`, `lifecycle.rs`).
//! * Have apply-layout stop spawning leaves into a nested non-leaf inside a
//!   stack and keeping only the first (`layout_spec.rs:128-132`).
//! * Store per-view zoom in the view; the host's `tab.grow` becomes
//!   `ClientView::grow`.
//! * Add `pane_tools` / `pane_titles` columns, or accept losing them on restart
//!   exactly as today.
