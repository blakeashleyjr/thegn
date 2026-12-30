Line references in this inventory refer to parity ref `cf3435a3d2`.

# Action route audit

Task 1.13 of `add-native-client`. Every id in `ACTION_SPECS`
(`crates/thegn-host/src/keymap_specs.rs`) is classified by what its dispatch
arm in `crates/thegn-host/src/run.rs` actually does, read arm by arm together
with the helper or picker commit it calls. The machine-readable twin is
`test/action-routes.tsv`.

> **Update after the session-reducer review (2026-11-18).** The reducer in
> `thegn-ui-core::session` changed three mappings in the tables below; the
> machine-readable `test/action-routes.tsv` is current. Keyboard focus and
> navigation (`focus-*`, `nav-*`) emit `ActivateStackMember`, because the TUI
> also expands the stack member it lands on; `FocusPane` is the click path.
> `next-tab` and `prev-tab` are resolved by the client to a `SelectTab` with an
> explicit target, and `close` to an explicit `ClosePane` or `CloseTab`:
> `CycleTab` and `CloseFocused` are no longer wire operations.

## Summary

| Route            | Actions |
| ---------------- | ------- |
| `Local`          | 60      |
| `Session`        | 51      |
| `Catalog`        | 31      |
| `CatalogMissing` | 13      |
| `HostOnly`       | 16      |
| **Total**        | **171** |

`ACTION_SPECS` has 171 ids, not ~300 (150 at the audit base; main added
`move-tab-left`, `move-tab-right`, `move-pane-to-prev-tab`,
`move-pane-to-next-tab`, `break-pane-to-tab`, `jump-lead`, `open-info` and
`retry-pullbacks` after the native branch point, and the audit now lists them):
the summon families
(`summon-worktree-N`, `summon-project-N`, `summon-pin-N`) and `[[actions]]`
composites are dispatched without a spec (section d). `switch-font` gained a
spec after the first audit pass and is `Local`: it opens a client-side font
picker and changes only per-client presentation.

### Native HostOnly equivalents

`redraw` remains `HostOnly`: it acts on the host GUI window without a daemon
verb. The native GUI registers the shared action id and marks full render
damage; the normal frame loop then rebuilds the scene and requests a window
redraw. `switch-profile` opens a native profile picker and starts a separate
client window with profile-scoped settings and state. The browser reports that
switching requires the desktop client when the action itself is activated.
Local profile endpoints are checked against the selected state root; an
explicit forwarded Unix socket remains usable as a remote transport. Profile
isolation and runtime evidence remain coordinator acceptance work.
`toggle-corner` retains explicit limitation feedback only and is excluded from
behavioral coverage until a native equivalent exists; `toggle-recorder` records
the composed GUI view natively (its audited route stays `HostOnly`).

### Native equivalents and partial implementations of the last Local, Session and Catalog rows

The GUI implements 136 of the 171 ids. The eight that closed the Local, Session
and Catalog routes needed no new daemon verb and no new `SessionOp`, and every
route stands as audited. The count is stated in three parts, because "implemented"
covers three different things:

| Route            | Implemented | Total   |
| ---------------- | ----------- | ------- |
| `Local`          | 51          | 60      |
| `Session`        | 49          | 51      |
| `Catalog`        | 27          | 31      |
| `CatalogMissing` | 1           | 13      |
| `HostOnly`       | 8           | 16      |
| **Total**        | **136**     | **171** |

| Kind                       | Count | Ids                                                                                                                                 |
| -------------------------- | ----- | ----------------------------------------------------------------------------------------------------------------------------------- |
| Implemented                | 136   | every id in the table above                                                                                                         |
| of which native equivalent | 7     | `toggle-recorder`, `setup-wizard`, `enter-replay`, `export-cast`, `apply-layout`, `import-layout`, `export-layout`                  |
| of which partial           | 8     | `search-global`, `files-drawer`, `yazi`, `drawer-cycle`, `drawer-pick`, `open-info`, `new-worktree-from-template`, `toggle-sidebar` |
| The TUI's own, in full     | 121   | the rest                                                                                                                            |

- `sandbox-profile` (`Catalog`, `worktrees.sandbox_profile_set`; **implemented**):
  the pin is read first (`worktrees.sandbox_profile`, read scope) and the picker
  opens on the current value, offering "clear override" only when a pin exists, as
  the TUI does. A read that fails opens it on "no change" with the current value
  said to be unknown. A change that lowers isolation (sealed to standard, clearing
  a sealed pin, or either when the pin is unknown) needs a second, explicit
  confirmation, which the TUI does not ask for.
- `search-global` (`Local`; **partial**): the palette in a search mode over the
  retained text (scrollback and screen, or just the screen when there is no history
  yet or a full-screen program runs) of the panes this window has shown. The text is
  read once when the search opens (and when the scope changes, and at most every
  500 ms after output); typing arms one 60 ms debounce deadline, and only the best
  200 hits are kept. Limits: the daemon has no scrollback search verb
  (`sessions.snapshot` is the current screen only), so a pane this window never
  showed contributes nothing (the caption says "N of M panes searched"); the TUI's
  workspace and profile scopes do not exist; only the smart-case literal match,
  not fuzzy, regex, whole-word or exact-case.
- `enter-replay` and `export-cast` (`Local`; **native pane-history equivalent**):
  both capture the selected pane's retained PTY output at invocation, including
  scrollback and its current screen. They do not read the composed GUI recording,
  so another pane's output is never included. Replay is a modal, read-only view;
  its existing pause, seek, speed and close controls remain, with no deadline
  while paused or while the window is hidden. Export first asks for explicit
  confirmation, with Cancel focused by default, then writes a readable asciicast
  v2 file containing only that captured pane through the sanctioned owner-only
  writer. `export-cast` from an open replay exports that same captured cast, and
  fails without writing if that replay changed or closed before confirmation. An
  empty pane history is reported without interrupting the live pane. Both remain
  desktop-only: the browser build has no cast export path.
- `files-drawer`, `yazi`, `drawer-cycle`, `drawer-pick` (`Session`, `SetDrawer`;
  **partial**): a pane docked across the bottom band, with selection and daemon
  pane-session identity stored in this window's local `SessionHost` model. This
  is not yet the shared authority required by the native-client contract; the TUI
  still uses its separate in-process `DrawerRuntime`. The GUI opens a daemon PTY
  with a per-launch token and rejects stale launch replies. Hiding detaches this
  client and leaves the recorded process available for reopen. A reducer release
  with `Kill` ends the process, while `Detach` preserves it. Focus belongs to this
  GUI client. Limits: a fixed pair of occupants (the file manager running `yazi`
  and lazygit), with no configured `[[tools]]` catalog; no shared daemon pane
  identity or concurrent cross-client launch guard; no authority-side effective
  isolation check (the GUI only reads its own profile view, although an occupant
  with a `[[tools]]` entry is launched through `launch.open`); no private
  file-manager config or systemd memory containment; a missing program shows an
  error in the pane rather than the TUI's shell fallback; and `files-drawer` has
  only its leader form because `Ctrl+Alt+F` is GUI file search.
- `apply-layout`, `import-layout` (`Session`, `ApplyLayout`) and `export-layout`
  (`Local`; **native equivalent**): apply offers the GUI's built-in presets
  (`LAYOUT_PRESETS`), never a saved layout. Export copies the focused tab's split
  tree (`CenterTree` JSON) to the clipboard, and import applies such JSON from the
  clipboard. The TUI's saved layouts (DB, `queue_apply_layout`) and its
  `LayoutSpec` files, which carry each pane's command, are neither read nor
  written. The real fix is THE-2513 (layout verbs on top of `session.apply`).
- `new-worktree-from-template` (`Catalog`, `worktrees.create`; **partial**): the
  picker lists the configured templates and passes `template` on
  `worktrees.create`. The daemon takes only the template's `base` from it. Its
  branch prefix, sandbox and agent, and the TUI's post-create step (the layout,
  commands or preset, and the pins), are not applied.
- `new-tab`, splits, `lazygit`, `editor` (`Session`): a pane opened in a worktree
  goes through `launch.open` (`shell`, `tool:<name>`), so the daemon applies the
  worktree's sandbox, placement and identity. It needs the `exec` scope; without
  it the pane shows a refusal and nothing opens. Only when the daemon answers
  `not_found` for a tool does the GUI run it as raw argv on the host, and it first
  reads the isolation profile and refuses when that is sealed or unreadable.
  Limits: the read sees a pinned profile, not one inherited from configuration,
  and a pane with no worktree (the terminals group, a pin) is still raw argv.
- `toggle-sidebar` (`Local`; **partial**): show or hide only (in a narrow window, a
  focus toggle). There is no rail mode, and the state belongs to this window: it is
  not persisted as `sidebar_mode`. The fix is tracked as GP-06.

#### Owner decisions on the drawer (not code)

- **Sealed worktrees (D4).** The daemon runs a raw-argv session on the host,
  outside the worktree's sandbox. Conservative default until decided: the GUI reads
  the isolation profile before a launch and refuses the drawer when the worktree is
  sealed or the read fails ("Drawers run on the host; not available in a sealed
  worktree"). **The TUI has the same gap**: its drawer spawns the manager locally,
  unsandboxed, in a sealed worktree. The proper fix is daemon-side (refuse raw
  opens of a sealed worktree, or a daemon-resolved drawer program kind that applies
  the profile). The GUI's worktree shells and tool tabs no longer have this gap
  for anything the launch catalog holds; the drawer keeps the refusal for both
  occupants, because the file manager usually has no catalog entry.
- **Effective isolation owner decision.** The GUI's profile read does not
  establish the effective inherited worktree policy at the shared launch
  authority. A parity-lead decision and daemon-side enforcement are still needed
  before GUI and TUI drawer launches can share this route safely.
- **Containment and the file-manager seam (D5).** A daemon drawer program kind that
  runs the TUI's `resolve_launch` and `contain_drawer_argv`.
- **Warm or killed on hide (D8).** Kill on hide is closest to the TUI (its pool
  dies with the UI); keep-warm needs a reaper. Today a hidden drawer's program keeps
  running.

Catalog coverage is what bounds GUI parity: 21 actions
need a catalog row that does not exist yet, against
24 that map onto an existing row (15 moved over when lane K added the
rows listed as landed in section b, and rollback moved when `git.discard`
landed in CR1).

### Route rules used

- **Local**: the arm changes only per-client presentation state (focus zone,
  overlays, panel section, chrome geometry, theme, emulator viewport, input
  mode). Opening a panel section or overlay is `Local` even though it kicks
  hydration: under the design, the data arrives in the daemon-published view
  model.
- **Session**: the arm mutates `Session` (groups, tabs, `CenterTree`, focused
  pane, pins in the session's pin state, the active workspace). The target is
  the proposed `SessionOp` variant.
- **Catalog**: the arm's host effect matches an existing `CATALOG` row. A
  picker or prompt that ends in that effect is classified by the effect.
- **CatalogMissing**: a host-side operation (git, DB, config, forge, process
  spawn outside the pane tree) with no row yet; the target is a proposed id.
- **HostOnly**: the effect only means something to the terminal host process
  (outer terminal, the TUI's own frame, the host desktop's media and
  microphone, the UI-process plugin runtime). A native client implements its
  own equivalent rather than routing these to the daemon.

Line numbers are `crates/thegn-host/src/run.rs` at the audit base unless a
file is named. An arrow (`→`) points from the dispatch arm to the picker or
prompt commit that performs the effect.

### Least certain rows

35 rows are judgement calls; each is marked _(low)_ in the tables.
The reasons:

- `files-drawer`, `yazi`, `drawer-cycle`, `drawer-pick`: the drawer spawns a
  PTY but its runtime (`drawer_runtime`) lives in the loop, not in `Session`.
  `SetDrawer` assumes R1 moves the drawer into the session model; if it does
  not, these become `sessions.open` plus local placement.
- `voice-*` (2): voice drives microphone capture. All fifteen media actions
  are seat-local in the native GUI and never route through the daemon.
- `plugin-app-drafts`, `plugin-app-requests`: plugin app tabs are hosted by
  the UI process today. They stay `HostOnly` until plugin hosting has a
  client story.
- `notify-dnd-toggle`, `notify-mode-cycle`: `NotifyState` is the delivering
  process's own routing (desktop toast, terminal bell, sound, push); the
  daemon records without routing. Decided in lane V1: `HostOnly`, not a daemon
  verb (see "Landed (lane V1)" under (b)).
- `move-item-up`, `move-item-down`: sidebar order is DB positions, shared by
  every client, so it is a catalog write rather than a `SessionOp`; the
  worktree branch of the arm also re-files across folders.
- `show-diff`: the default path is the native diff modal (needs `git.diff`);
  with structural diff off and a `[[tools]] diff`, it is `OpenToolTab`.
- `new-worktree-from-template`: `worktrees.create` has no `template`, `base`,
  `sandbox` or `agent` field, and the post-create layout and pins apply is a
  second step (`ApplyLayout`, `SummonPin`).
- `export-layout`, `enter-replay`, `export-cast`: `Local` assumes the client
  holds the tab's pane commands/cwds and its own replay buffer of the
  attached stream, as the TUI does. If not, they need `layouts.export` and
  `sessions.record`.
- `search-global`: needs scrollback of every pane in the worktree, including
  panes the client has not attached. The native client searches what it holds
  (see the native equivalents section); the daemon has no verb for the rest.
- `grow-strip`, `shrink-strip`: the strip ratio is not persisted by the arm,
  but `PinSupervisor::to_json` may carry it into the next pin-state persist.

## Local

| Action id              | Label                                              | Target | Evidence                                                                                                                              |
| ---------------------- | -------------------------------------------------- | ------ | ------------------------------------------------------------------------------------------------------------------------------------- |
| `enter-replay`         | Replay pane history                                | -      | 28500: `ReplayOverlay` over the pane's in-process `recording()` _(low)_                                                               |
| `export-cast`          | Export pane replay as cast                         | -      | 28524 → `cast_export::export_pane_cast`: writes the in-process recording to `[recording] dir` _(low)_                                 |
| `sync-panes`           | Toggle sync-panes (broadcast input)                | -      | 27262: toggles loop `sync_panes`, which fans typed input to every pane of the tab                                                     |
| `export-layout`        | Export layout to file…                             | -      | 27319 → commit 20221: serialises `active_tab_layout_spec(&session,&panes)` and `fs::write`s a typed path _(low)_                      |
| `cycle-theme`          | Cycle theme                                        | -      | 27210: `chrome::set_palette` on the next catalog theme                                                                                |
| `theme-builder-open`   | Open theme builder                                 | -      | 27222: opens the theme builder overlay; its save path writes `theme_store`                                                            |
| `toggle-sidebar`       | Cycle sidebar: full / rail / hidden                | -      | 26144: cycles `sb.mode`, recomputes chrome; `sb.persist("sidebar_mode")` is a per-profile UI pref                                     |
| `sidebar-narrower`     | Sidebar: narrower                                  | -      | 26161: `sb.adjust_width(±2)`, recomputes chrome                                                                                       |
| `sidebar-wider`        | Sidebar: wider                                     | -      | 26161: `sb.adjust_width(±2)`, recomputes chrome                                                                                       |
| `toggle-panel`         | Toggle diff / PR panel                             | -      | 26204: `want_panel`/`panel_forced`, recomputes chrome                                                                                 |
| `focus-sidebar`        | Focus workspace sidebar                            | -      | 26224: promotes `sb.mode`, sets `focus.zone = Sidebar`, rebuilds sidebar rows                                                         |
| `focus-panel`          | Focus diff / PR panel                              | -      | 26265: reveals panel, `focus.zone = Panel`                                                                                            |
| `toggle-notifications` | Toggle Notifications panel                         | -      | 26277: opens/closes `bar_detail`; `probe_sessions` reads the daemon session list (already `sessions.list`)                            |
| `open-ci`              | Open CI/CD runs panel                              | -      | 26332: panel → Work ▸ CI via `open_panel_section` (data comes from hydration)                                                         |
| `open-usage`           | AI account usage                                   | -      | 26593: opens the usage overlay from `model.usage`, and asks the `usage` topic for a fresh build (`ViewFeed::refresh`, a re-subscribe) |
| `open-monitor`         | System monitor                                     | -      | 26505: toggles `MonitorOverlay` built from the model; flips the local process sampler on/off                                          |
| `open-pipeline-board`  | Pipeline board                                     | -      | 26550 → `open_pipeline_board!` (run.rs:8711): overlay over `model.dispatches`                                                         |
| `open-calendar`        | Calendar & world clocks                            | -      | 26553: toggles the calendar `bar_detail` built from the model                                                                         |
| `open-merge-queue`     | Merge queue                                        | -      | 26355: panel → Work ▸ Merge queue via `open_panel_section`                                                                            |
| `open-pr-queue`        | PR queue                                           | -      | 26378: config gate, then panel → Work ▸ PR queue via `open_panel_section`                                                             |
| `open-shares`          | Open shares panel                                  | -      | 26616: panel → System ▸ Share via `open_panel_section`                                                                                |
| `switch-font`          | Switch font                                        | -      | client-side font picker; changes only per-client presentation (no daemon state)                                                       |
| `palette`              | Command palette                                    | -      | 25823: opens `PaletteSession`; rows seeded from session + config, refined by a DB read off-loop (`build_palette`)                     |
| `help`                 | Help — built-in docs                               | -      | 25815: `help::open` over the embedded help registry                                                                                   |
| `launch-menu`          | Launch menu — presets, agents, tools, shell        | -      | 25864: opens a client palette; the selected preset is a separate follow-up intent                                                     |
| `scroll-up`            | Scroll pane up                                     | -      | 28194: `scroll_up/down` on the focused pane's emulator viewport                                                                       |
| `scroll-down`          | Scroll pane down                                   | -      | 28194: `scroll_up/down` on the focused pane's emulator viewport                                                                       |
| `copy-pane`            | Copy whole pane contents                           | -      | 28204: extracts the configured screen or bounded scrollback, OSC 52 + system clipboard, stores the default register                   |
| `copy-selection`       | Copy selected text                                 | -      | 28204: extracts the frozen or live selection; reports “nothing selected” when absent                                                  |
| `search-pane`          | Search pane history                                | -      | 28240: `SearchOverlay` scoped to the focused pane's history                                                                           |
| `search-global`        | Search across all panes (worktree scope)           | -      | 28250: `SearchOverlay` scoped to every pane of the active worktree (scrollback the client must hold) _(low)_                          |
| `search-replace-open`  | Search & Replace — workspace-wide find and replace | -      | 28260: opens `SearchReplaceOverlay`; the UI owns its search state and apply confirmation                                              |
| `toggle-key-lock`      | Lock/unlock keybinds (pass through)                | -      | 25480: sets `focus.locked`                                                                                                            |
| `mode-normal`          | Switch to Normal mode                              | -      | 25475: sets loop `mode`, resets the chord matcher                                                                                     |
| `mode-vim-normal`      | Switch to Vim-normal mode                          | -      | 25475: sets loop `mode`, resets the chord matcher                                                                                     |
| `mode-vim-insert`      | Switch to Vim-insert mode                          | -      | 25475: sets loop `mode`, resets the chord matcher                                                                                     |
| `mode-emacs`           | Switch to Emacs mode                               | -      | 25475: sets loop `mode`, resets the chord matcher                                                                                     |
| `toggle-strip`         | Toggle pin strip                                   | -      | 28424: `supervisor.toggle_strip()` flips `strip_visible`; no persist call                                                             |
| `grow-strip`           | Grow pin strip                                     | -      | 28429: `supervisor.adjust_ratio(±0.05)`; no persist call _(low)_                                                                      |
| `shrink-strip`         | Shrink pin strip                                   | -      | 28429: `supervisor.adjust_ratio(±0.05)`; no persist call _(low)_                                                                      |
| `quit`                 | Quit thegn                                         | -      | 25770: shuts shares, persists layout, marks daemon panes detached, returns from the loop                                              |
| `detach`               | Detach — quit, keep panes running                  | -      | 25770: shuts shares, persists layout, marks daemon panes detached, returns from the loop                                              |
| `media-play-pause`     | Media: Play/Pause                                  | -      | Native GUI calls the seat-local `thegn-media` backend; no daemon route                                                                |
| `media-next`           | Media: Next track                                  | -      | Native GUI calls the seat-local `thegn-media` backend; gated by `can_go_next`                                                         |
| `media-previous`       | Media: Previous track                              | -      | Native GUI calls the seat-local `thegn-media` backend; gated by `can_go_previous`                                                     |
| `media-shuffle-toggle` | Media: Toggle shuffle                              | -      | Native GUI uses backend shuffle capability and known current state                                                                    |
| `media-loop-cycle`     | Media: Cycle repeat                                | -      | Native GUI uses backend repeat capability and known current state                                                                     |
| `media-volume-up`      | Media: Volume up                                   | -      | Native GUI uses backend volume capability                                                                                             |
| `media-volume-down`    | Media: Volume down                                 | -      | Native GUI uses backend volume capability                                                                                             |
| `media-seek-forward`   | Media: Skip forward                                | -      | Native GUI uses backend seek capability and current track state                                                                       |
| `media-seek-back`      | Media: Skip back                                   | -      | Native GUI uses backend seek capability and current track state                                                                       |
| `media-open-panel`     | Media: Now-Playing panel…                          | -      | Native GUI opens a seat-local now-playing surface; snapshot reads use the local `thegn-media` backend                                 |

## Session

| Action id               | Label                         | Target             | Evidence                                                                                                                                                                                 |
| ----------------------- | ----------------------------- | ------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `new-tab`               | New tab — same worktree       | `AddTab`           | 28052: `group.add_tab()`, reserves a leaf, `tab.center = Leaf(new)`                                                                                                                      |
| `new-terminal`          | New terminal                  | `AddTerminalGroup` | 27701 → submit 19811: `terminal::persist` (DB registry) + `terminal::push_terminal_group(&mut session, …)`                                                                               |
| `new-pane`              | New pane — smart split        | `SplitPane`        | 27161: smart dir from the focused rect, `tab.center.split(focused, dir, new)`                                                                                                            |
| `split-down`            | Split pane down               | `SplitPane`        | 27439: `tab.center.split(focused, Col\|Row, new)`, placeholder leaf materialised off-loop                                                                                                |
| `split-right`           | Split pane right              | `SplitPane`        | 27439: `tab.center.split(focused, Col\|Row, new)`, placeholder leaf materialised off-loop                                                                                                |
| `close-pane`            | Close pane                    | `ClosePane`        | 28076: `handlers::close::close_pane(CloseCtx)`                                                                                                                                           |
| `zoom`                  | Toggle zoom                   | `SetGrow`          | 27231: cycles `tab.grow` on the active `Session` tab (Tiled → maximise → fullscreen); sidebar/panel zone zoom is local                                                                   |
| `apply-layout`          | Apply saved layout…           | `ApplyLayout`      | 27279 → commit 20205: `queue_apply_layout` loads the named spec from the DB and applies it to the active tab                                                                             |
| `import-layout`         | Import layout from file…      | `ApplyLayout`      | 27327 → commit 20242: `fs::read_to_string(path)` → `apply_layout_to_active_tab(&spec, &mut session, …)`                                                                                  |
| `close`                 | Close (pane or tab)           | `CloseFocused`     | 28121: `handlers::close::close_smart` — pane if the tab is split, else the tab                                                                                                           |
| `close-tab`             | Close tab                     | `CloseTab`         | 28090: `handlers::close::close_tab(CloseCtx, TabScopedState)`                                                                                                                            |
| `switch-project`        | Switch project                | `SwitchWorkspace`  | 27914: palette of workspaces from `build_workspace_switch_palette(db)`; selection switches the session                                                                                   |
| `prev-tab`              | Previous tab                  | `CycleTab`         | 26677: `handlers::switch::cycle_tab(&mut session, …)`                                                                                                                                    |
| `next-tab`              | Next tab                      | `CycleTab`         | 26677: `handlers::switch::cycle_tab(&mut session, …)`                                                                                                                                    |
| `prev-worktree`         | Previous worktree             | `ActivateGroup`    | 26697 (terminal region: next terminal by name via `activate_row!`) and 26746: `switch::cycle_worktree(&mut session, …)`                                                                  |
| `next-worktree`         | Next worktree                 | `ActivateGroup`    | 26697 (terminal region: next terminal by name via `activate_row!`) and 26746: `switch::cycle_worktree(&mut session, …)`                                                                  |
| `prev-project`          | Previous project              | `SwitchWorkspace`  | 26785: ring over sidebar rows + terminal hosts; `switch_workspace_from_region!` or `session.switch_to`                                                                                   |
| `next-project`          | Next project                  | `SwitchWorkspace`  | 26785: ring over sidebar rows + terminal hosts; `switch_workspace_from_region!` or `session.switch_to`                                                                                   |
| `toggle-region`         | Toggle workspaces / terminals | `ActivateGroup`    | 26972: `leave_terminal_region!` or `activate_row!(terminal_target(name))`                                                                                                                |
| `focus-left`            | Focus left                    | `FocusPane`        | 27525: `focus::route` — `CenterPane(n)` sets `tab.focused_pane`; `Enter`/`WithinZone` move chrome focus                                                                                  |
| `focus-right`           | Focus right                   | `FocusPane`        | 27525: `focus::route` — `CenterPane(n)` sets `tab.focused_pane`; `Enter`/`WithinZone` move chrome focus                                                                                  |
| `focus-up`              | Focus up                      | `FocusPane`        | 27525: `focus::route` — `CenterPane(n)` sets `tab.focused_pane`; `Enter`/`WithinZone` move chrome focus                                                                                  |
| `focus-down`            | Focus down                    | `FocusPane`        | 27525: `focus::route` — `CenterPane(n)` sets `tab.focused_pane`; `Enter`/`WithinZone` move chrome focus                                                                                  |
| `resize-left`           | Resize pane left              | `ResizePane`       | 27478: `pane_geometry::resize(&mut session, …)` — `CenterTree` weight shift                                                                                                              |
| `resize-right`          | Resize pane right             | `ResizePane`       | 27478: `pane_geometry::resize(&mut session, …)` — `CenterTree` weight shift                                                                                                              |
| `resize-up`             | Resize pane up                | `ResizePane`       | 27478: `pane_geometry::resize(&mut session, …)` — `CenterTree` weight shift                                                                                                              |
| `resize-down`           | Resize pane down              | `ResizePane`       | 27478: `pane_geometry::resize(&mut session, …)` — `CenterTree` weight shift                                                                                                              |
| `swap-pane-left`        | Swap pane left                | `SwapPanes`        | 27499: `pane_geometry::swap(&mut session, …)`                                                                                                                                            |
| `swap-pane-right`       | Swap pane right               | `SwapPanes`        | 27499: `pane_geometry::swap(&mut session, …)`                                                                                                                                            |
| `swap-pane-up`          | Swap pane up                  | `SwapPanes`        | 27499: `pane_geometry::swap(&mut session, …)`                                                                                                                                            |
| `swap-pane-down`        | Swap pane down                | `SwapPanes`        | 27499: `pane_geometry::swap(&mut session, …)`                                                                                                                                            |
| `nav-left`              | Navigate left                 | `FocusPane`        | 25407 rewrites to `Focus*`/`Prev\|NextTab`/`Prev\|NextWorktree` via `focus::resolve_nav`; arm 27519 is `debug_assert!(false)`                                                            |
| `nav-right`             | Navigate right                | `FocusPane`        | 25407 rewrites to `Focus*`/`Prev\|NextTab`/`Prev\|NextWorktree` via `focus::resolve_nav`; arm 27519 is `debug_assert!(false)`                                                            |
| `nav-up`                | Previous worktree             | `FocusPane`        | 25407 rewrites to `Focus*`/`Prev\|NextTab`/`Prev\|NextWorktree` via `focus::resolve_nav`; arm 27519 is `debug_assert!(false)`                                                            |
| `nav-down`              | Next worktree                 | `FocusPane`        | 25407 rewrites to `Focus*`/`Prev\|NextTab`/`Prev\|NextWorktree` via `focus::resolve_nav`; arm 27519 is `debug_assert!(false)`                                                            |
| `files-drawer`          | Toggle files drawer           | `SetDrawer`        | 26016 → `toggle_files_drawer!` (run.rs:9368): `drawer::toggle_files` spawns/kills the drawer pane; occupant persisted by `drawer_state` _(low)_                                          |
| `drawer-cycle`          | Cycle drawer occupant         | `SetDrawer`        | 26019: `drawer::cycle(&mut drawer_runtime, …, &mut panes)` _(low)_                                                                                                                       |
| `drawer-pick`           | Pick drawer occupant          | `SetDrawer`        | 26048: opens the drawer picker; the pick sets the occupant _(low)_                                                                                                                       |
| `lazygit`               | Open lazygit                  | `OpenToolTab`      | 28276: `open_command_tab(&mut session, &mut panes, tool_command(name), …)`                                                                                                               |
| `yazi`                  | Open yazi drawer              | `SetDrawer`        | 26016 → `toggle_files_drawer!` (run.rs:9368): `drawer::toggle_files` spawns/kills the drawer pane; occupant persisted by `drawer_state` _(low)_                                          |
| `editor`                | Open editor                   | `OpenToolTab`      | 28276: `open_command_tab(&mut session, &mut panes, tool_command(name), …)`                                                                                                               |
| `promote-pin`           | Promote pane to pin strip     | `PromotePin`       | 28439: `tab.center.remove(focused)` + `supervisor.promote`; `persist_pin_state`                                                                                                          |
| `unpin`                 | Unpin focused/first pin       | `Unpin`            | 28472: `supervisor.unpin(name)`, drops the pane; `persist_pin_state`                                                                                                                     |
| `attention-next`        | Jump to next attention        | `ActivateGroup`    | 28637: `attention::next_target(&model,&session)` → `activate_row!`                                                                                                                       |
| `move-tab-left`         | Move tab left                 | `MoveTab`          | 28396: `session.move_active_tab(false)` swaps the active tab with its left neighbour (no wrap), renumbers ordinal titles; `persist_session_layout`                                       |
| `move-tab-right`        | Move tab right                | `MoveTab`          | 28396: `session.move_active_tab(true)`, as `move-tab-left` toward the right                                                                                                              |
| `break-pane-to-tab`     | Break pane to its own tab     | `BreakPaneToTab`   | 28403: `session.break_pane_to_tab(focused)` moves the leaf into a new tab after the active one and focuses it; the pane keeps its id, so no PTY is touched; a tab's only pane is refused |
| `move-pane-to-prev-tab` | Move pane to previous tab     | `MovePaneToTab`    | 28415: `session.move_pane_to_adjacent_tab(focused, false)` adopts the leaf beside the neighbour tab's focused pane (no wrap); the pane keeps its id; a tab's only pane is refused        |
| `move-pane-to-next-tab` | Move pane to next tab         | `MovePaneToTab`    | 28415: `session.move_pane_to_adjacent_tab(focused, true)`, as `move-pane-to-prev-tab` toward the right                                                                                   |

## Catalog

| Action id                    | Label                                | Target                          | Evidence                                                                                                                                                                       |
| ---------------------------- | ------------------------------------ | ------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `new-worktree`               | New worktree                         | `worktrees.create`              | 27964: `begin_worktree_wizard` → create off-loop; 27948 guard opens the terminal wizard instead in the terminals region                                                        |
| `sandbox-profile`            | Isolation profile for this worktree… | `worktrees.sandbox_profile_set` | 25989: `menu::sandbox_profile_menu`; pick pins the worktree profile                                                                                                            |
| `fork-session`               | Fork live session                    | `sessions.fork`                 | 27202: `handlers::session_fork::request` → daemon `fork(ForkSpec)`                                                                                                             |
| `paste-register`             | Paste from register                  | `sessions.input`                | 28535: arms `pending_paste_register`; the next key pastes a register into the focused pane                                                                                     |
| `new-worktree-from-template` | New worktree from template…          | `worktrees.create`              | 27338 → commit 20275: `begin_worktree_wizard(.., Some(&tmpl))`; layout + pins applied on `Done` _(low)_                                                                        |
| `move-worktree-to-folder`    | Move worktree to folder…             | `folders.assign`                | 25704: move-to-folder palette; pick → `sidebar_folder::file_worktree_path`                                                                                                     |
| `open-in-ide`                | Open focused worktree in IDE         | `editor.open`                   | 28299: `ide_handoff::dispatch_active` (the same `EditorTarget` path `editor.open` queues)                                                                                      |
| `quit-kill`                  | Quit and kill sessions               | `sessions.kill`                 | 25788: persists layout, `kill_daemon_sessions_blocking` over every daemon pane, returns                                                                                        |
| `new-project`                | New project                          | `workspaces.add`                | 27813: `WorkspacePicker` + discovery; `OpenRepo` → `workspace_switch_prep::request_workspace_create`                                                                           |
| `delete-project`             | Delete project                       | `workspaces.remove`             | 27850: confirm menu or `workspace_remove::remove_workspace` + `kill_orphaned_daemon_sessions`                                                                                  |
| `close-worktree`             | Remove worktree                      | `worktrees.remove`              | 28154: `worktree_delete::request_group_delete` (confirm, dirty check, git worktree removal)                                                                                    |
| `switch-account`             | Switch agent account                 | `bindings.set`                  | 25873: account palette (DB read); pick 21753 → `run_pending_db::persist_account_binding`                                                                                       |
| `switch-bundle`              | Switch env bundle                    | `bindings.set`                  | 25904: bundle palette; pick 21770 → `run_pending_db::persist_bundle_binding`                                                                                                   |
| `switch-identity`            | Switch identity                      | `bindings.set`                  | 25942: identity palette; pick 21788 → `run_pending_db::persist_identity_binding`                                                                                               |
| `move-item-up`               | Move up (workspace/worktree)         | `sidebar.reorder`               | 27118: `sb.move_*` (handlers/sidebar*reorder.rs) rewrite persisted DB positions for workspaces/folders/worktrees/terminals *(low)\_                                            |
| `move-item-down`             | Move down (workspace/worktree)       | `sidebar.reorder`               | 27118: `sb.move_*` (handlers/sidebar*reorder.rs) rewrite persisted DB positions for workspaces/folders/worktrees/terminals *(low)\_                                            |
| `warm-pool-increment`        | Warm pool: add a spare               | `pool.target_adjust`            | 26188: `provision::pool_target_adjust` → `adjust_pool_target(db, …)` writes `set_pool_target`                                                                                  |
| `warm-pool-decrement`        | Warm pool: remove a spare            | `pool.target_adjust`            | 26188: `provision::pool_target_adjust` → `adjust_pool_target(db, …)` writes `set_pool_target`                                                                                  |
| `show-diff`                  | Open git diff                        | `git.diff`                      | 28317: native `actions::open_diff_view` (git read off-loop), or a `[[tools]] diff` command tab when structural diff is off _(low)_                                             |
| `git-push`                   | Git push (current branch)            | `git.sync`                      | 28360: `enqueue_git_op(GitOp::Push\|Pull\|Fetch)` → `gitmut::execute_for_worktree` off-loop                                                                                    |
| `git-pull`                   | Git pull (current branch)            | `git.sync`                      | 28360: `enqueue_git_op(GitOp::Push\|Pull\|Fetch)` → `gitmut::execute_for_worktree` off-loop                                                                                    |
| `git-fetch`                  | Git fetch (all remotes, prune)       | `git.sync`                      | 28360: `enqueue_git_op(GitOp::Push\|Pull\|Fetch)` → `gitmut::execute_for_worktree` off-loop                                                                                    |
| `mark-all-read`              | Notifications: Mark all as read      | `notify.mark_all_read`          | 28666: `attention::mark_all_read` — DB marks read + attention acks off-loop                                                                                                    |
| `rollback`                   | Rollback / discard changes…          | `git.discard`                   | `RollbackModal` selection routed through `git.discard`; daemon re-hashes every reviewed file before mutation                                                                   |
| `open-info`                  | Info screen                          | `info.get`                      | 27460: `detail::info::target_for` + `detail::info::spawn` → `cmd::info::gather`, now also the daemon's `info.get` (same `InfoReport`; redacted for a caller that is not admin) |
| `pr-queue-add`               | PR queue: watch this PR              | `pr_queue.add`                  | 26413: `pr_queue::spawn_add` → `queue_pr` (also the daemon's `pr_queue.add`)                                                                                                   |
| `pr-queue-refresh`           | PR queue: refresh now                | `pr_queue.refresh`              | 26426: `pr_queue::spawn_drive`; the daemon's `pr_queue.refresh` starts the producer's own headless pass                                                                        |
| `share-worktree-port`        | Share worktree port                  | `shares.start`                  | 26491: `share_panel::begin_share_port` prompt; the daemon's `shares.start` starts the tunnel on the service's own `ShareSupervisor`, so the share outlives every client        |
| `stop-worktree-share`        | Stop worktree shares                 | `shares.stop`                   | 26498: `host::stop_worktree_share`; the daemon's `shares.stop` stops the shares the service supervises and deletes their rows                                                  |
| `zone-assign`                | Assign workspace to zone…            | `zones.assign`                  | 25998: `zone_ui::open_picker`; pick → `zone_ui::apply`; `actions.invoke` dispatches to the daemon's `zones.assign` (`native_actions::invoke`)                                  |
| `merge-drain`                | Merge queue: drain (agent autopilot) | `merge.drain`                   | 26663: `merge_queue::dispatch_drain`; `actions.invoke` dispatches to the daemon's `merge.drain` (`lead_caps::merge_drain`)                                                     |

## CatalogMissing

| Action id               | Label                                                | Target                    | Evidence                                                                                                                                                                                                                                                                    |
| ----------------------- | ---------------------------------------------------- | ------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `connect-root`          | Connect to root — jump to this pane's worktree       | `workspaces.resolve_root` | 27708: `request_connect_root(pane cwd)` → `resolve_connect_root` + `read_connect_registry` off-loop, then switch or offer add                                                                                                                                               |
| `clone-open`            | Clone and open — paste a git URL                     | `workspaces.clone`        | 27728: picker in manual mode; a URL → `workspace_create::spawn_workspace_clone`                                                                                                                                                                                             |
| `new-environment`       | New environment… (cloud / ssh / local)               | `environments.create`     | 27763: `EnvWizard`; submit → `create_env` (config_write + secret backend)                                                                                                                                                                                                   |
| `toolchain-install`     | Install worktree toolchain                           | `toolchain.install`       | 27769: `spawn_blocking(mise_provider::install(cfg, worktree, repo_root))`                                                                                                                                                                                                   |
| `setup-wizard`          | Setup wizard… (forge / hosts / sandbox / appearance) | `config.set`              | 27809: `OnboardingWizard`; writes through `handlers::onboarding` (`config_write::set_key/upsert_*`)                                                                                                                                                                         |
| `paste-image`           | Paste image                                          | `files.paste_image`       | 28544: `spawn_paste_image` reads the clipboard image, drops a PNG (local or over ssh), pastes the path                                                                                                                                                                      |
| `integrate`             | Integrate (fold-actor)                               | `merge.integrate`         | 26639: `merge_queue::dispatch_integrate` → fold-actor off-loop                                                                                                                                                                                                              |
| `sweep-merged`          | Merge queue: sweep merged worktrees                  | `merge.sweep`             | 26650: `merge_queue::dispatch_sweep_merged` → `merge_sweep::spawn`                                                                                                                                                                                                          |
| `save-layout`           | Save layout as…                                      | `layouts.save`            | 27272 → commit 20160: `db.put_layout(name, spec_json)`                                                                                                                                                                                                                      |
| `pr-review-task-handle` | PR review task: handle queued                        | `pr_queue.handle_review`  | 26451: picks a queued review task; `pr_queue::spawn_handle` → `review_task_handoff::handle`                                                                                                                                                                                 |
| `jump-lead`             | Jump to the Lead                                     | `lead.open`               | 29622 → `jump_lead!` (8902): `lead::group::jump` reads `[lead]` and the setup facts (bubblewrap, daemon Lead listener, login), then opens the guided setup menu, activates the Lead terminal group, or writes the `lead` terminal registry row and pushes the group _(low)_ |
| `retry-pullbacks`       | Retry failed pull-backs                              | `env.sync_retry`          | 27045: `cmd::env_sync_retry::spawn_retry` reads the provider sync journal and pulls retained sandbox data back into worktrees off-loop; never tears a sandbox down                                                                                                          |

## HostOnly

| Action id               | Label                                 | Target | Evidence                                                                                                                       |
| ----------------------- | ------------------------------------- | ------ | ------------------------------------------------------------------------------------------------------------------------------ |
| `redraw`                | Redraw screen                         | -      | 27252: `full_repaint = true` — heals the outer terminal's diff baseline                                                        |
| `switch-profile`        | Switch profile                        | -      | 25980: profile palette; pick 21810 spawns a new terminal window running `thegn` on that profile                                |
| `toggle-corner`         | Toggle corner overlay (video)         | -      | 26057: spawns the corner pin and relays kitty graphics to the outer terminal (`writer.try_submit_oob`)                         |
| `plugin-app-drafts`     | Plugin app: draft recovery            | -      | 25451: `plugin_apps::command_active(&mut app_host, …)` — plugin app tabs run in the UI process _(low)_                         |
| `plugin-app-requests`   | Plugin app: request recovery          | -      | 25451: `plugin_apps::command_active(&mut app_host, …)` — plugin app tabs run in the UI process _(low)_                         |
| `media-chapter-next`    | Media: Next chapter (video)           | -      | `App::dispatch` sends `MediaCommand::ChapterNext`; the native media worker gates `chapter_next` on `MediaCaps::chapters`       |
| `media-chapter-prev`    | Media: Previous chapter (video)       | -      | `App::dispatch` sends `MediaCommand::ChapterPrev`; the native media worker gates `chapter_prev` on `MediaCaps::chapters`       |
| `media-fullscreen`      | Media: Toggle fullscreen (video)      | -      | `App::dispatch` sends `MediaCommand::Fullscreen`; the native media worker gates `toggle_fullscreen` on `MediaCaps::fullscreen` |
| `media-select-playlist` | Media: Select playlist…               | -      | Registered in the GUI; picker and activation implementation pending review                                                     |
| `media-select-player`   | Media: Select player…                 | -      | Registered in the GUI; picker and retained selection implementation pending review                                             |
| `voice-toggle`          | Voice: toggle recording               | -      | 25459: `voice::toggle` — host microphone capture, transcript pasted into the pane _(low)_                                      |
| `voice-cancel`          | Voice: cancel recording/transcription | -      | 25469: `voice::cancel` _(low)_                                                                                                 |
| `toggle-recorder`       | Toggle GUI composed-view recorder     | -      | `gui/thegn-gui/src/app.rs` dispatches locally to `shell::toggle_recorder`; native `recorder.rs` writes the composed GUI cast   |
| `notify-dnd-toggle`     | Notifications: Toggle do-not-disturb  | -      | 28621: `notify_state.toggle_dnd()` — the delivering process's routing override; no daemon producer reads it (lane V1)          |
| `notify-mode-cycle`     | Notifications: Cycle routing mode     | -      | 28629: `notify_state.cycle_mode()` — the delivering process's routing mode; no daemon producer reads it (lane V1)              |

## (a) Proposed `SessionOp`

Derived from the Session group above and the spec-less summon arms (section d).
Two rules shaped it:

- **Geometry is resolved by the client.** Spatial focus, swap and smart split
  read the tab layout against `chrome.center` (`nav_layout`,
  `smart_split_dir`), which is client geometry. So the op carries the resolved
  pane ids, not a direction. `ResizePane` keeps a direction because
  `pane_geometry::resize` works on tree weights alone.
- **Sidebar order is resolved by the client.** `next-worktree`,
  `next-project`, `toggle-region`, `attention-next` and the summon digits all
  step through `model.sidebar_rows` (view-model order, collapse state,
  attention tiers), not through `Session`. The client picks the target and
  sends `ActivateGroup` or `SwitchWorkspace`. `CycleTab` stays an op because
  tab order lives in the group.

```rust
pub enum SessionOp {
    /// new-tab: a tab in the active group, with a reserved placeholder leaf.
    AddTab { group: String },
    /// new-pane, split-down, split-right (smart direction resolved by the client).
    SplitPane { pane: u32, dir: SplitDir, new: u32 },
    /// close-pane.
    ClosePane { pane: u32 },
    /// close-tab.
    CloseTab { group: String, tab: usize },
    /// close: the pane if its tab is split, otherwise the tab.
    CloseFocused,
    /// focus-*, nav-* (center leg): set `tab.focused_pane`.
    FocusPane { pane: u32 },
    /// resize-*: a `CenterTree` weight shift toward `dir`.
    ResizePane { pane: u32, dir: Move },
    /// swap-pane-*: exchange two leaves; focus follows `a`.
    SwapPanes { a: u32, b: u32 },
    /// zoom: the active tab's tiled / maximised / fullscreen level.
    SetGrow { group: String, tab: usize, grow: Grow },
    /// next-tab, prev-tab, and the nav-left/right edge fallthrough.
    CycleTab { forward: bool },
    /// next/prev-worktree, toggle-region, attention-next, summon-worktree-N.
    ActivateGroup { group: String },
    /// next/prev-project, switch-project, summon-project-N.
    SwitchWorkspace { repo: String, group: Option<String> },
    /// new-terminal (and new-worktree in the terminals region).
    AddTerminalGroup { choice: TerminalChoice },
    /// lazygit, editor (and show-diff with a `[[tools]] diff`): a tab running a
    /// configured tool; the daemon resolves the command from its config.
    OpenToolTab { tool: String, cwd: Option<String> },
    /// files-drawer, yazi, drawer-cycle, drawer-pick.
    SetDrawer { worktree: String, occupant: Option<String> },
    /// summon-pin-N.
    SummonPin { index: u8 },
    /// promote-pin.
    PromotePin { pane: u32 },
    /// unpin.
    Unpin { name: String },
    /// apply-layout, import-layout (the client resolves a name through
    /// `layouts.get`, or reads the import file itself).
    ApplyLayout { group: String, spec: LayoutSpec },
}
```

`SplitDir` is `Row | Col`; `Move`, `Grow`, `TerminalChoice` and `LayoutSpec`
are the existing host types, which R1 moves into `thegn-ui-core`. Every
pane-creating op (`AddTab`, `SplitPane`, `AddTerminalGroup`, `OpenToolTab`,
`SetDrawer`, `SummonPin`, `ApplyLayout`) needs the daemon to spawn the PTY, so
`apply` on the daemon side owns the spawn. The client may only reserve ids.

**Landed in `thegn-ui-core` (tab and pane rearranging).** `move-tab-left` and
`move-tab-right` are `MoveTab { tab, before }` (`before` is the id of the tab
it must end up in front of, `None` for last, so a stale op still means the same
thing; the client resolves the neighbour; no wrap), `break-pane-to-tab` is `BreakPaneToTab { pane, tab }` (`tab` a
new id, a placeholder from a client), and `move-pane-to-prev-tab` and
`move-pane-to-next-tab` are `MovePaneToTab { pane, tab }` (the client resolves
the adjacent tab id). None of them touches a process: the pane keeps its id and
its slot. The reducer, not the `Session` methods in `thegn-host/src/session.rs`,
is what the GUI runs; the TUI still calls its own `Session` methods until the
host adopts the reducer (`session/migration.rs`, section 5), and
`session/tests/rearrange.rs` ports the host's tests for all three.

## (b) Missing catalog rows

Ordered by how many actions each unblocks. "Backing" is the existing function
that does the work today. Almost all of it lives in `thegn-host`, which is
also the `thegn daemon` binary, so `daemon/service.rs` can implement each row
by calling it. Scope uses the existing `control::Scope` levels.

| Proposed id                                          | Scope           | Backing today                                                                                                                                                               | Unblocks                                                |
| ---------------------------------------------------- | --------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------- |
| `git.sync` (`op`: push, pull or fetch)               | git             | `run.rs:3158 enqueue_git_op` → `gitmut::execute_for_worktree` with `GitOp::Push`, `GitOp::Pull` or `GitOp::Fetch`                                                           | 3: `git-push`, `git-pull`, `git-fetch`                  |
| `bindings.set` (`kind`: account, bundle or identity) | write           | `run/run_pending_db.rs` `persist_account_binding` (619), `persist_bundle_binding` (658), `persist_identity_binding` (678)                                                   | 3: `switch-account`, `switch-bundle`, `switch-identity` |
| `bindings.list`                                      | read            | `palette::build_account_palette`, `build_bundle_palette`, `build_identity_palette` (the picker rows)                                                                        | 3 (the same pickers)                                    |
| `git.diff`                                           | read            | `actions::open_diff_view`, `run.rs spawn_hunk_fetch`                                                                                                                        | 2: `show-diff`, `rollback` (preview)                    |
| `workspaces.list`                                    | read            | `palette::build_workspace_switch_palette`, `workspace_picker::picker_seed`                                                                                                  | 2: `switch-project`, `new-project` (pickers)            |
| `pool.target_adjust`                                 | write           | `handlers/provision.rs` `adjust_pool_target` (via `queue_pool_target_adjust`)                                                                                               | 2: `warm-pool-increment`, `warm-pool-decrement`         |
| `sidebar.reorder`                                    | write           | `handlers/sidebar_reorder.rs` `move_cursor_worktree`, `move_selected_workspace`, `move_folder_id`, `move_cursor_terminal`                                                   | 2: `move-item-up`, `move-item-down`                     |
| `notify.route_set` (`dnd`, `mode`) — NOT ADDED (V1)  | write           | `notify.rs` `NotifyState::toggle_dnd` (361), `cycle_mode` (382)                                                                                                             | 2: `notify-dnd-toggle`, `notify-mode-cycle`             |
| `git.discard`                                        | git             | `gitmut::execute_for_worktree(GitOp::DiscardFiles)` (run.rs:20418)                                                                                                          | 1: `rollback`                                           |
| `layouts.save`                                       | write           | `db.put_layout` (run.rs:20160)                                                                                                                                              | 1: `save-layout`                                        |
| `layouts.get` (and a list form)                      | read            | `db.list_layouts`, the loader in `run_pending_db::queue_apply_layout` (438)                                                                                                 | 1: `apply-layout`                                       |
| `workspaces.add`                                     | write           | `workspace_switch_prep::request_workspace_create` (150)                                                                                                                     | 1: `new-project`                                        |
| `workspaces.clone`                                   | write           | `workspace_create::spawn_workspace_clone` (1413)                                                                                                                            | 1: `clone-open`                                         |
| `workspaces.remove`                                  | git             | `handlers/workspace_remove.rs` `remove_workspace` (105) plus `daemon_lifecycle::kill_orphaned_daemon_sessions`                                                              | 1: `delete-project`                                     |
| `workspaces.resolve_root`                            | read            | `workspace_switch_prep::resolve_connect_root` (434), `read_connect_registry` (439)                                                                                          | 1: `connect-root`                                       |
| `worktrees.remove`                                   | git             | `handlers/worktree_delete.rs` `request_group_delete` (323) → `confirm_delete_worktrees` (385)                                                                               | 1: `close-worktree`                                     |
| `merge.integrate`                                    | git             | `handlers::merge_queue::dispatch_integrate` (fold-actor)                                                                                                                    | 1: `integrate`                                          |
| `merge.sweep`                                        | git             | `merge_sweep::spawn` (via `dispatch_sweep_merged`)                                                                                                                          | 1: `sweep-merged`                                       |
| `merge.drain`                                        | merge_add + git | `handlers::merge_queue::dispatch_drain` (runs the agent handoff)                                                                                                            | 1: `merge-drain`                                        |
| `pr_queue.add`                                       | write           | `handlers::pr_queue::spawn_add`                                                                                                                                             | 1: `pr-queue-add`                                       |
| `pr_queue.refresh`                                   | write           | `handlers::pr_queue::spawn_drive`                                                                                                                                           | 1: `pr-queue-refresh`                                   |
| `pr_queue.handle_review`                             | exec            | `handlers::pr_queue::spawn_handle` → `review_task_handoff::handle`                                                                                                          | 1: `pr-review-task-handle`                              |
| `shares.start`                                       | admin           | `daemon::share_service` (`DaemonService::native_shares_start`): the service's own `share::ShareSupervisor`; exposes a port publicly                                         | 1: `share-worktree-port`                                |
| `shares.stop`                                        | write           | `daemon::share_service` (`DaemonService::native_shares_stop`); the terminal UI's own shares still stop through `handlers::host::stop_worktree_share`                        | 1: `stop-worktree-share`                                |
| `environments.create`                                | admin           | `cmd/env.rs` `create_env` (280): config write + secret backend                                                                                                              | 1: `new-environment`                                    |
| `config.set`                                         | admin           | `thegn_core::config_write::{set_key, set_string_array, upsert_host, upsert_forge, upsert_issue_account}` via `handlers::onboarding`                                         | 1: `setup-wizard`                                       |
| `toolchain.install`                                  | exec            | `mise_provider::install`                                                                                                                                                    | 1: `toolchain-install`                                  |
| `zones.assign`                                       | git             | `zone_ui::apply` (233), CLI `thegn zone assign` (`cmd/zone.rs`)                                                                                                             | 1: `zone-assign`                                        |
| `notify.mark_all_read`                               | write           | `handlers::attention::mark_all_read` (255), the DB half                                                                                                                     | 1: `mark-all-read`                                      |
| `files.paste_image`                                  | write           | `handlers::paste_image` (local drop dir or the worktree's ssh channel)                                                                                                      | 1: `paste-image`                                        |
| `lead.open`                                          | exec            | `lead::group::jump` and `lead::setup` (the setup probe, the `lead` terminal registry row, the group push); refused to a Lead-confined caller, as every Lead-opening verb is | 1: `jump-lead`                                          |
| `info.get`                                           | read            | `detail::info::target_for` and `cmd::info` (`thegn_core::info_model::InfoReport`, schema 1, the same report `thegn info --json` prints)                                     | 1: `open-info`                                          |
| `env.sync_retry`                                     | exec            | `cmd::env_sync_retry::retry_failed` (reads `thegn_svc::sync_journal`, pulls back, never destroys a sandbox)                                                                 | 1: `retry-pullbacks`                                    |

**Landed (THE-3715).** `shares.start`, `shares.stop`, `forwards.add` and
`forwards.remove` are catalog rows on HTTP and CLI, backed by supervisors the
service owns (`daemon::share_service`). A share or forward started through them
stays up after every client has gone, and a daemon holding one does not
idle-exit. That moved `share-worktree-port` and `stop-worktree-share` from
`CatalogMissing` to `Catalog`. The terminal UI still starts its own shares on
its own supervisor; a row it owns is refused by `shares.start` (`conflict`) and
left alone by `shares.stop`, and the service's rows carry the service process
as owner so the terminal UI's startup restore leaves them alone. Forwards have
no native action (the terminal UI's detector adds them), so `forwards.*` has no
action row.

**Landed (THE-3243).** `merge.drain` and `zones.assign` were already catalog
rows on HTTP and CLI; the `merge-drain` and `zone-assign` actions now dispatch
to them, which moved both from `CatalogMissing` to `Catalog`. Through
`actions.invoke`, `merge-drain` needs `write`, `merge_add` and `git` (or
`admin`) and refuses a route-to-host token, exactly as `POST /v1/merge/drain`
does through `may_route_merge`; `zone-assign` needs `write` and `git` and is
checked for an explicit `zone` or `clear: true` before the daemon is asked. The
13 remaining `CatalogMissing` rows name 13 distinct verbs, pinned by
`native_actions`' `the_invokable_count_never_shrinks_and_missing_verbs_are_pinned`.

**Landed (lane K, batch 1).** `git.sync`, `git.diff`, `bindings.list`,
`bindings.set`, `workspaces.list`, `workspaces.add`, `workspaces.remove`,
`worktrees.remove`, `worktrees.rename`, `sidebar.reorder`,
`pool.target_adjust`, `notify.mark_read` and `notify.mark_all_read` are catalog
rows on HTTP and CLI, each reusing the host function named in its Backing
column (see `docs/superpowers/specs/control-api.md`, "Rows behind the TUI's own
actions"). That moved 15 actions from `CatalogMissing` to `Catalog` and left 19.
Two rows proposed elsewhere were deliberately **not** added:

- `sidebar.pin`: pins are a per-seat client preference (`SidebarPrefs` in
  `client-prefs.json`, see `handlers/sidebar_persist.rs`), not workspace state.
  A daemon-side pin store would be a second source of truth for a TUI that was
  just moved off one.
- `notify.route_set`: the DND override and routing mode live in the UI process's
  `NotifyState` (built with a `TerminalWaker`, consulted by the producers that run
  there); the daemon's `notify.push` records without routing. A row that sets
  daemon state nothing reads would be inert; it needs the routing decision to
  move into the service first (`notify-dnd-toggle`, `notify-mode-cycle` stay
  `CatalogMissing`).

**Landed (lane V1).** `info.get` (read, `GET /v1/info`), `pr_queue.add` and
`pr_queue.refresh` (both `git`, `POST /v1/pr_queue/add|refresh`) are catalog
rows on HTTP and CLI, each reusing the host function the TUI runs for the same
action (see `docs/superpowers/specs/control-api.md`, "Rows behind the TUI's own
actions"). That moved `open-info`, `pr-queue-add` and `pr-queue-refresh` from
`CatalogMissing` to `Catalog`. The two proposals marked `write` above went in at
`git`: queueing a pull request and refreshing the queue talk to the forge and
can end in an auto-merge request, so the scope is the one of `git.sync`, never
`write` and never the worktree-bound `merge_add`. `info.get` is `read` with a
redaction decision, below. Not added, and why:

- `notify.route_set`: `notify-dnd-toggle` and `notify-mode-cycle` act on the
  delivering process's own routing (`NotifyState`: desktop toast, terminal bell,
  sound command, push publisher). The daemon records notifications without
  routing them, so a verb that set daemon state would be read by nothing. They
  are re-routed `HostOnly`: a native client keeps its own do-not-disturb with
  its own delivery. Routing moving into the service is the other design; it is an
  owner decision, not part of this lane.
- `layouts.save`: `save-layout` stores `active_tab_layout_spec(&session, &panes)`
  built from the TUI's in-process `Session`. The daemon does not own the session
  (`session.apply` is unimplemented), so there is nothing for it to store; the
  action stays `CatalogMissing`.

`info.get` redaction. The report's whole text (effective settings, backend
candidates, overrides, notes, the origin URL, the worktree location, the last
agent) goes to the local admin and to a pairing holding `admin` only. Every other
caller gets an allowlist of facts a `read` token already reaches through another
verb (`workspaces.list`, `worktrees.list`, `sessions.list`, `git.status`,
`pr.status`, `ci.runs`, `merge.list`, `worktrees.sandbox_profile`), a read failure
inside a kept field is reported as `unavailable` without its cause, and the reply
names every withheld key in `redacted`. A key nobody vetted is withheld, so a
field added later is redacted until someone decides. A Lead is refused. Through
`actions.invoke` the report is always the redacted one: the dispatcher has no
caller identity.

**Review R14 follow-ups (lane V1, round 2).** Applied with the conservative
default on every open question:

- `pr_queue.refresh` honours the gates of the daemon's own producer tick, in the
  tick's order: the global and repository `[pr_queue] enabled`, the automation
  pause (fail-closed; a remote refresh never overrides it and is refused with a
  non-retryable `failed_precondition`), and the PR queue producer lease (when
  this daemon does not hold it the reply says `driven_by_ui` and nothing starts,
  so a terminal UI pass and a daemon pass never drive the same rows). A manual
  request within 30 s of the last pass answers `retry_after_ms`. With the
  daemon's headless producers off (the default) the verb therefore answers
  `driven_by_ui`.
- `info.get`: an envelope the push inbox admitted is never "full"; at most two
  run at once (a third is `429`); the redaction destructures the report
  exhaustively and drops the `source` of a kept field unless its layer is
  vetted; a remote caller is never told the cause of an internal failure.
- `pr_queue.add`: an explicit `pr` needs the worktree at the pull request's head
  COMMIT as well as its head branch; under `own_prs_only` (default on) the forge
  account must have authored the pull request and the repository must be the
  worktree's own; the worktree path is stored canonical; a forge that is not
  installed, configured or authenticated is `failed_precondition`, a rate
  limited one is `429`. The audit record names `<worktree>#<pr>`. Behaviour
  change in the TUI: its own add (same function) now also refuses a pull
  request whose URL does not name a repository, as the CLI always did.

Owner decisions, with the default applied (the owner has not ruled):

1. Scope of `pr_queue.add` and `pr_queue.refresh`: `git` (the proposal said
   `write`).
2. A remote refresh never overrides the automation pause. An override, if
   wanted, would be `admin` only.
3. A remote caller may queue only a pull request its forge account authored
   (`own_prs_only`, default on), and only from a worktree at its head commit.
4. `info.get` is whole only for the local admin and an `admin` pairing; a
   per-pairing `--allow-topic info` is the alternative. In-process admitted
   dispatch (the push inbox) is never "local" for this entitlement. The same
   class exists for every `is_local()`-keyed entitlement, including
   `allows_user_topic`; making the admitted bit part of `is_local` is a wider
   change, not made here.
5. Do-not-disturb stays `HostOnly`. Design note for a follow-up (not
   implemented): daemon-owned routing state. A persisted do-not-disturb
   override with an expiry in the state database, read by every notification
   router on each routing decision (a database read on an event, not a poller:
   each terminal UI's `NotifyState`, and a future daemon-hosted push publisher
   for GUI-only sessions), written by a `notify.dnd_set {until|off}` verb at
   `write`. Until then a GUI-only setup (no terminal UI) has no routing at all.
6. `save-layout` stays `CatalogMissing` until the daemon owns the session
   (`session.apply`).

Scope cautions for the three rows proposed with the eight actions added after
the branch point (review R12, F8 and F9):

- `info.get` is proposed as `read`, which is the broadest grant (paired thin
  clients, MCP read). `InfoReport` carries identity, per-worktree overrides,
  the effective sandbox settings and the backend that would launch. Either
  commit to a redacted report shape for `read`, or require `write`. Decide when
  the verb is implemented.
- `env.sync_retry` is at least `exec`, never plain `write`: it pulls files
  produced inside an untrusted sandbox into host worktrees, which is
  code-execution-adjacent (`.envrc`, hooks, build scripts). Path confinement
  is part of the verb's contract: it never writes under `.git/`.
- `lead.open` is `exec` and must be in the Lead-confinement deny list: a
  Lead-confined caller is refused.

Changes to existing rows, also needed before M4:

- `worktrees.create` needs `base`, `sandbox`, `agent` and `template` fields.
  Without them it covers `new-worktree` only partly (the wizard collects all
  four) and `new-worktree-from-template` not at all.
- `launch.preset` covers only the preset leg of the launch palette. The agent,
  tool and shell choices (`launch::spawn_resolve`, run.rs:21708) need
  `tools.run` for tools and a new `launch.choice` (exec) for agents and the
  shell.
- `folders.assign` resolves an existing folder by name. The move-to-folder
  picker's "new folder…" leg creates one first (`FileWorktreeNewFolder`,
  run.rs:20312), which needs a create flag or a `folders.create` row.
- `worktrees.sandbox_profile_set` is admin scope, so `sandbox-profile` needs
  an admin-scoped GUI token. That is a deliberate policy question, not a gap.
- `actions.list` and `actions.invoke` (task 6.4) are not counted here.

## (c) Arms that mix concerns

Each row names the split a later reducer change should make.

| Action                                                        | What is mixed                                                                                                                                                                  | Split                                                                                            |
| ------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------ |
| `focus-*`                                                     | Center leg sets `tab.focused_pane`; chrome legs move `focus.zone`, step the sidebar cursor, bar selection or panel accordion; a panel step persists and rehydrates the section | Client resolves the route; center leg → `FocusPane`, everything else `Local`                     |
| `nav-*`                                                       | Rewritten before dispatch to `Focus*` or tab/worktree switches                                                                                                                 | Same as `focus-*`; edge fallthrough → `CycleTab` / `ActivateGroup`                               |
| `zoom`                                                        | `tab.grow` on the session plus the per-zone zoom of sidebar and panel                                                                                                          | `SetGrow` for the center, `Local` for zone zoom                                                  |
| `toggle-sidebar`, `focus-sidebar`, `next-project`             | Local chrome change plus `sb.persist(...)` DB writes (sidebar mode, collapse keys)                                                                                             | Keep as client-local preferences; do not route                                                   |
| `open-usage`                                                  | Local overlay plus a refresh request: a re-subscribe to the `usage` topic (`ViewFeed::refresh`)                                                                                | `Local` open; refresh is a re-subscribe to the `usage` topic (no `usage.refresh` verb is needed) |
| `open-monitor`, `open-pipeline-board`                         | Local overlay plus enabling the host process sampler (`process_control.set_enabled`)                                                                                           | `Local` open; sampler enablement becomes a view-subscription parameter                           |
| `open-ci`, `open-merge-queue`, `open-pr-queue`, `open-shares` | Local section change plus `open_panel_section` kicking hydration                                                                                                               | `Local`; hydration scope becomes a subscription parameter                                        |
| `toggle-notifications`                                        | Local overlay plus a daemon `sessions.list` probe                                                                                                                              | `Local` plus existing `sessions.list`                                                            |
| `new-worktree`                                                | Context guard (27948): in the terminals region it opens the terminal wizard                                                                                                    | Client resolves the context: `worktrees.create` or `AddTerminalGroup`                            |
| `new-terminal`                                                | `Session` group push plus the DB terminal registry write                                                                                                                       | `AddTerminalGroup`'s daemon `apply` persists the registry                                        |
| `quit`, `detach`                                              | Shuts shares, persists the layout, marks panes detached                                                                                                                        | GUI: close the client only; layout persistence and shares belong to the daemon                   |
| `quit-kill`                                                   | Same as quit, plus kills every daemon session                                                                                                                                  | `sessions.kill` per session (or a bulk form) after a local close                                 |
| `paste-register`                                              | Local register store plus pane input; the `"+` register falls back to image paste                                                                                              | Registers stay `Local`; the paste is `sessions.input` (or `files.paste_image`)                   |
| `paste-image`                                                 | Clipboard read plus host-side file drop plus pane input                                                                                                                        | Client reads its own clipboard → `files.paste_image` → `sessions.input` of the path              |
| `copy-pane`                                                   | Emulator text extraction plus OSC 52 to the outer terminal plus the register store                                                                                             | All `Local`; the GUI uses its own clipboard API instead of OSC 52                                |
| `rollback`                                                    | Local modal plus a diff fetch plus the discard                                                                                                                                 | `Local` modal, `git.diff`, `git.discard`                                                         |
| `show-diff`                                                   | Tool tab or native modal, chosen from `[git] structural_diff`                                                                                                                  | `OpenToolTab` or `Local` modal over `git.diff`                                                   |
| `apply-layout`                                                | DB name list plus the session apply plus `prewarm_sandbox_chain`                                                                                                               | `layouts.get` → `ApplyLayout`; prewarm moves into the daemon apply                               |
| `import-layout`                                               | Host file read plus the session apply                                                                                                                                          | Client reads its file → `ApplyLayout`                                                            |
| `export-layout`                                               | Session tree plus per-pane argv/cwd from the pane table plus a host file write                                                                                                 | `Local` if the view model carries pane commands; otherwise `layouts.export`                      |
| `launch-menu`                                                 | Local palette plus three launch paths                                                                                                                                          | `launch.preset`, `tools.run`, `launch.choice`                                                    |
| `lazygit`, `editor`                                           | Session tab plus the tool command from the host config                                                                                                                         | `OpenToolTab { tool }`; the daemon resolves the command                                          |
| `switch-account`, `switch-bundle`, `switch-identity`          | Palette rows read from the DB plus a binding write                                                                                                                             | `bindings.list` plus `bindings.set`                                                              |
| `switch-project`                                              | Palette rows read from the DB plus the session switch                                                                                                                          | `workspaces.list` plus `SwitchWorkspace`                                                         |
| `move-worktree-to-folder`                                     | Folder list from the DB, optional folder creation, then the assignment                                                                                                         | `folders.assign` (plus a create leg)                                                             |
| `delete-project`                                              | Confirm modal, workspace removal, orphaned session kill                                                                                                                        | `Local` modal → `workspaces.remove` (which kills orphans itself)                                 |
| `close-worktree`                                              | Confirm modal, dirty check (git read), removal and session teardown                                                                                                            | `Local` modal → `worktrees.remove`                                                               |
| `files-drawer`, `yazi`, `drawer-cycle`, `drawer-pick`         | Drawer occupant persisted to a file, PTY spawn, focus change                                                                                                                   | `SetDrawer` plus `Local` focus                                                                   |
| `toggle-corner`                                               | Pin PTY spawn plus kitty graphics relayed to the outer terminal                                                                                                                | Stays `HostOnly`; a GUI corner pin is `SummonPin` plus native video                              |
| `theme-builder-open`                                          | Local overlay plus a `theme_store` write on save                                                                                                                               | `Local`; add `themes.save` only if themes become shared                                          |
| `attention-next`                                              | Target from attention tiers plus `kick_model_hydration!`                                                                                                                       | Client picks the target → `ActivateGroup`                                                        |
| `jump-lead`                                                   | Config-driven plan, the guided setup menu, a DB terminal registry write and a `Session` group push                                                                             | The plan and the creation become `lead.open`; the setup menu stays a client surface              |

## (d) Spec and arm mismatches

**Dispatched without an `ACTION_SPECS` entry** (from `Action::key()`):

| Key                             | Arm                                                                                                                                                                            | Proposed route                                                                                        |
| ------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ----------------------------------------------------------------------------------------------------- |
| `switch-font`                   | run.rs:25801, `font_discovery` over fontconfig, then patches the live alacritty profile                                                                                        | `HostOnly`                                                                                            |
| `summon-pin-N` (1–9)            | run.rs:28408, `summon_pin` spawns into the strip, `persist_pin_state`                                                                                                          | `Session` `SummonPin`                                                                                 |
| `summon-project-N` (1–9)        | run.rs:27027, `summon_workspace_target` → `switch_workspace_from_region!`                                                                                                      | `Session` `SwitchWorkspace`                                                                           |
| `summon-worktree-N` (1–9)       | run.rs:27079, slot N of `sidebar_worktree_order` → `session.switch_to`                                                                                                         | `Session` `ActivateGroup`                                                                             |
| `custom-action` (`[[actions]]`) | run.rs:25484: `Shell` spawns a detached host process; composites `NewWorktree` → `begin_worktree_preset`, `NewPane` → split and spawn, `FileWorktree` → `file_active_worktree` | Per composite: `worktrees.create`, `SplitPane`, `folders.assign`; `Shell` → `tools.run` or `HostOnly` |

The summon families are documented in `keymap.rs` (`summon_default_chord`) as
loop-bound rather than declared. `switch-font` is the only plain action with an
arm and no spec, so it is missing from the palette and the help ratchet.

**Specs with no live arm:**

- `nav-left`, `nav-right`, `nav-up`, `nav-down`: the arm (run.rs:27519) is
  `debug_assert!(false)`. They are rewritten at run.rs:25407 before dispatch.
- `plugin-app-drafts`, `plugin-app-requests`: the arm exists (run.rs:25451)
  but they are app-scoped (`is_app_scoped`), so they bind through
  `dispatch_app` and only act when a plugin app tab is focused.

**Spec and behaviour drift:** `yazi` ("Open yazi drawer") shares the
`files-drawer` arm (run.rs:26016), which toggles the drawer with its last
occupant, which may be a configured tool rather than yazi.

Every other one of the original 158 ids has exactly one live arm, and every id parses
through `Action::from_key`.

### Rows added when the stack was rebased onto main (alpha.180)

Main added 11 action specs after the audit base. Each now has a row in
`test/action-routes.tsv` (171 rows in all); the per-route counts in the summary and in the
implemented table above include them, while the per-id tables below still describe the
original 158. All 11 are judgement calls, not yet audited arm by arm:

- `branch-from-issue`: CatalogMissing, proposed `worktrees.create_from_issue` (the
  issue link has no catalog row; `worktrees.create` alone would drop it).
- `rotate-split-cw`, `rotate-split-ccw`: Session, proposed `RotateSplit` (they
  rewrite the `CenterTree`; no `SessionOp` variant exists yet).
- `mark-unread`, `open-keys`, `open-logs`, `open-repo-map`, `palette-content`,
  `palette-files`, `placement-explain`, `placement-plan`: Local (overlays,
  pickers and per-client sidebar presentation).

THE-4070 later added `lead-approvals`: Local (it widens this client's System
scope and focuses its Notifications panel). The GUI does not implement it yet.
