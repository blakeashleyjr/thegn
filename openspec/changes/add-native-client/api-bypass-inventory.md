Line references in this inventory refer to parity ref `cf3435a3d2`.

# API-bypass inventory

Task 8b.1 of `add-native-client`. This is the worklist for making the terminal
UI use the same control API as the graphical client, the web client and the CLI
(design.md, "One API for every interface"; requirement "Every interface uses the
same control API" in `specs/control-plane/spec.md`). It maps every place the
frontend side of `crates/thegn-host` reads state or acts without the control
API, says what should replace each one, orders the migration, and is paired with
a shrink-only gate, `test/api-bypass-ratchet.txt`, that stops the list growing.

## 1. What this is, in numbers

- The compositor crate `crates/thegn-host` has about 750 Rust files and 576k
  lines. The ratchet scans all of it except the service side and the documented
  exemptions (section 2).
- **230 files are pinned** (185 compositor and producer files,
  45 CLI verb files) holding 1,834 matching lines
  (1,480 in the compositor and producers, 354 in the CLI).
- In the compositor and its producers (the CLI is counted separately): 224
  direct database opens (`Db::open` and relatives) and 74 writes queued on the
  compositor's own DB-writer thread (`db_task::persist*`); 24 git reads through
  `git_handle` and 51 mentions of `CliGit`; 19 forge-handle calls and 12 issue
  routers; 49 `Command::new` spawns plus 106 `thegn_proc` lines; 59 repository
  root resolutions with `main_worktree`; 8 config writes.
- `run.rs` (96 lines, 28 of them `db_task` writes and 13 `Db::open` reads) and
  `hydrate.rs` (71 lines) are the two largest single files and the last two to
  leave the ratchet (slice 20). Together they are 167 of the 1,480 compositor
  lines, because the rest is spread over about 180 files that each own one
  feature.
- What is already clean: the panel and sidebar **renderers** (`panel/sections/*`,
  `sidebar_view.rs`, `chrome.rs` drawing apart from one preferences read, the
  statusbar and masthead builders, `detail*`) take their data from `FrameModel` and `PanelData` and match none of the ratchet's patterns. The
  bypass lives in whatever fills those structs and in the loop-side effects that
  write back. That is why the migration is a data-path change, not a rewrite of
  the drawing.
- The existing API is thin next to the need. The catalog has 100 rows. The view
  stream (in this tree, uncommitted) serves four topics: `sessions`, `worktrees`
  (path, branch, repo root, location, created-at), `panel:<worktree>` (a changed
  file list with two-letter codes, a cached PR summary, CI runs) and `status`
  (daemon identity and counters). `FrameModel` has 110 public fields and
  `PanelData` another 76, so most rows in section 4 say "extend" or "new".

How to use this document: section 4 is the table to schedule from; section 8 is
the order; appendix A is the per-file list that the ratchet pins; appendix B is
the CLI. To see progress, the ratchet reports files. For lines, run `git grep -c` with
the `api_bypass_pat` pattern and the `api_bypass_paths`
pathspecs from the justfile; that also counts comment-only lines and
`#[cfg(test)]` blocks, so it reads a little higher than the tables here.

## 2. The boundary

**Service side**: code that is, or will be, the implementation behind
`ControlApi`. It may touch the database, git, forges, the filesystem and
processes.

- `crates/thegn-host/src/daemon/**` (the daemon, `DaemonService`, the view hub in
  `daemon/views.rs`, session actors, the pane client in `daemon/client.rs`).
- `crates/thegn-svc` and `crates/thegn-core` (never frontends; not scanned).
- `crates/thegn-host/src/platform/**`: the OS leaf adapters (process custody,
  file capture, sound process). Mechanism, not policy; the platform ratchet
  governs them.
- Tests, fixtures and dev-only measurement (`*_tests.rs`, `testkit/`,
  `testenv.rs`, `perf_workloads*.rs`, `proc_workload.rs`, `profile.rs`).

**Frontend side**: everything else under `crates/thegn-host/src`, in three
groups.

1. The **compositor proper**: `run.rs`, `handlers/**`, `chrome.rs`, `panel/**`,
   `sidebar*.rs`, `session.rs`, `palette.rs`, `detail*`, overlays, pickers,
   `hydrate.rs` and the loop-side effect files (`actions.rs`, `run_*_db.rs`).
2. **Producers still hosted in the UI process.** These were written as "off the
   event loop" workers and are service-shaped (`integrate.rs`, `merge_*.rs`,
   `pr_driver.rs`, `autopilot_driver.rs`, `agent_run.rs`, `measure/`,
   `hydrate_weather.rs`, the provider reapers, and so on). They are pinned,
   because today they run in the compositor's process and are started by the
   loop. They leave the ratchet when they run behind the service, which for a
   file in the same crate is a move under `daemon/` (or into `thegn-svc`) plus
   a trigger that is a catalog row instead of a function call from `run.rs`.
3. **CLI verbs** (`cmd/**`). A verb is a control client when it calls the control
   client; it is a bypass when it opens the database or runs git itself. 45 of
   the 75 verb files are pinned (appendix B); the rest are clients, pure
   formatting, or host-only tools.

**Exempt** (explicit pathspecs in the justfile, each with the deciding rule in
section 6):

| Path                                                                                                                                      | Why it is not a bypass                                                                       |
| ----------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------- |
| `clipboard.rs`, `font.rs`, `desktop_notify.rs`, `notification_sound.rs`, `ide_handoff.rs`, `voice.rs`, `media_art.rs`, `recorder.rs`      | the user's seat: clipboard, fonts, local notification and sound delivery, local editor, mic  |
| `cmd/doctor.rs`, `doctor_pins.rs`, `batteries_doctor.rs`, `config_health.rs`, `cmd/db.rs`, `debug.rs`, `release.rs`, `voice.rs`, `mod.rs` | host-only tools that inspect or repair the machine they run on                               |
| `cmd/daemon.rs`, `sandbox_containers.rs`, `skills_doctor.rs`, `env_image.rs`, `cmd/plugin/**`                                             | local daemon supervision, local container estate, installation state, image bake, plugin dev |
| `machine0_bridge.rs`, `vps_bridge.rs`, `sprite_bridge.rs`                                                                                 | `ProxyCommand`-style ssh bridges invoked by ssh, never by the compositor                     |
| 13 files whose only matches sit inside `#[cfg(test)]` modules                                                                             | false positives a line grep cannot tell apart (listed in the justfile)                       |

Not exempt on purpose: `main.rs` (it installs the forge and git handles and the
DB writer, which is the in-process service wiring), `theme_store.rs`,
`config_startup.rs` and `onboarding.rs` (the preference-versus-config question
in section 9), and `monitor*.rs` (the local-versus-remote question in
section 5).

**How a bypass is detected.** `test/ratchet.sh api-bypass` runs one
`git grep --untracked -InE` over the frontend pathspec, drops comment-only
lines, and fails on any file that matches and is not pinned, or is pinned and no
longer matches. The pattern is in the justfile (`api_bypass_pat`) and the
rationale in the ratchet's header. It names the symbols that mean "this code
does the work itself": a `Db` handle or `Db::`, `with_db(`, `db_task::`,
`rusqlite`, `git_handle::`, `forge_handle::`, `gitmut::`, `git_worktree::`,
`thegn_core::{repo,worktree,git_run}::`, the seams `CliGit`, `GitBackend`,
`IssueRouter`, `ForgeSet`, `CiProvider`, the provider, tunnel, push, host, VPS
and calendar modules of `thegn-svc`, `Command::new(`, `thegn_proc::`,
`portable_pty::`, `read_dir(`, `WalkBuilder`, `File::create(`, a `notify`
watcher, `reqwest`, `TcpStream::connect`, `config_write::`, and the keyring and
secret-store probes. Section 9 lists what it cannot see.

## 3. Totals

| Kind of bypass                                  | Compositor and producers | CLI verbs (`cmd/`) | Total |
| ----------------------------------------------- | ------------------------ | ------------------ | ----- |
| DB                                              | 703                      | 239                | 942   |
| git                                             | 301                      | 56                 | 357   |
| forge                                           | 80                       | 26                 | 106   |
| provider                                        | 147                      | 20                 | 167   |
| process                                         | 161                      | 2                  | 163   |
| fs                                              | 66                       | 0                  | 66    |
| net                                             | 12                       | 0                  | 12    |
| cfg                                             | 8                        | 11                 | 19    |
| secret                                          | 2                        | 0                  | 2     |
| **Matching lines (a line can match two kinds)** | 1480                     | 354                | 1834  |
| **Pinned files**                                | 185                      | 45                 | 230   |

A "line" is a non-comment source line outside `#[cfg(test)]` modules that
matches the pattern. A parameter `db: &Db` counts, because a frontend that is
handed a database handle is a frontend that has one. Type-only imports of
service DTOs (`DiffCount`, `PrPanel`) are not counted; they are a separate debt
(the GUI cannot link `thegn-svc`) that moves with the DTOs into `thegn-proto`.

## 4. The map

### 4.1 By zone (file-based)

| Zone | Name                                                         | Files   | Lines    | By kind                                                                                | File LOC |
| ---- | ------------------------------------------------------------ | ------- | -------- | -------------------------------------------------------------------------------------- | -------- |
| Z01  | Event loop and hydration core                                | 8       | 258      | DB 104, git 103, forge 11, provider 30, process 2, fs 8                                | 42,421   |
| Z02  | Session model, tabs and layout persistence                   | 4       | 25       | DB 20, git 5                                                                           | 4,577    |
| Z03  | Sidebar tree and workspace registry                          | 20      | 101      | DB 57, git 25, process 16, fs 3                                                        | 23,496   |
| Z04  | Worktree lifecycle (create, rename, delete, provision)       | 18      | 133      | DB 76, git 33, provider 6, process 18                                                  | 18,844   |
| Z05  | Panel: Changes and Git (status, diff, stage, commit, rebase) | 13      | 84       | DB 32, git 21, forge 6, provider 4, process 8, fs 13                                   | 15,419   |
| Z06  | Panel: PR, checks and CI                                     | 4       | 33       | DB 13, git 6, forge 13, provider 1                                                     | 6,679    |
| Z07  | Panel: Issues and Work (tracker)                             | 5       | 39       | DB 7, git 9, forge 22, provider 1                                                      | 9,213    |
| Z08  | Panel: Tasks, tests and log                                  | 2       | 25       | DB 2, process 21, fs 2                                                                 | 4,356    |
| Z09  | Merge queue and the fold-actor                               | 14      | 163      | DB 88, git 55, process 13, fs 7                                                        | 30,401   |
| Z10  | PR queue and review handoff                                  | 6       | 48       | DB 37, git 4, forge 7                                                                  | 8,339    |
| Z11  | Pipeline, dispatch, agents and automations                   | 12      | 128      | DB 75, git 17, forge 7, provider 19, process 9, fs 1                                   | 19,718   |
| Z12  | Files, preview, search and LSP                               | 12      | 40       | DB 2, git 1, provider 14, process 7, fs 9, net 7                                       | 15,943   |
| Z13  | System panel: hosts, environments, sandbox, containers       | 22      | 110      | DB 69, git 10, provider 18, process 9, fs 2, cfg 1, secret 1                           | 24,665   |
| Z14  | Masthead and statusbar widgets                               | 11      | 67       | DB 47, git 1, forge 8, provider 1, fs 8, net 2                                         | 7,353    |
| Z15  | Overlays, palette, onboarding, settings and themes           | 6       | 42       | DB 29, forge 1, fs 4, cfg 7, secret 1                                                  | 7,933    |
| Z16  | Notifications and attention                                  | 5       | 20       | DB 14, git 1, forge 5                                                                  | 4,028    |
| Z17  | Pane runtime (the in-process pane path)                      | 6       | 23       | DB 7, git 1, provider 9, process 6                                                     | 10,511   |
| Z18  | Provider and remote machinery hosted in the UI process       | 17      | 141      | DB 24, git 9, provider 44, process 52, fs 9, net 3                                     | 19,152   |
| Z19  | CLI verbs (`cmd/`)                                           | 45      | 354      | DB 239, git 56, forge 26, provider 20, process 2, cfg 11                               | 43,148   |
|      | **Total**                                                    | **230** | **1834** | DB 942, git 357, forge 106, provider 167, process 163, fs 66, net 12, cfg 19, secret 2 | 316,196  |

Zone 19 is the CLI; zone 18 is producers that are not tied to a panel. The
other zones follow the user-visible features. Appendix A lists every file with
its zone.

### 4.2 By feature

One entry per feature, panel sections and bar widgets one by one: the summary
table first, then a block per feature. "Lines" counts whole files only; the
share of `run.rs` and `hydrate.rs` that belongs to the feature is in "Where",
because those two files serve almost every row. "Covered today" is what the
catalog and the view stream offer now. "Needs" proposes ids: `noun.verb` for catalog rows and, for view topics, the
names in design.md (`panel:<worktree>:<section>`, `status`, `pins`, `config`,
`plugins`) or a new bare noun. Scopes follow `control::Scope` (read, write, git,
exec, admin). Difficulty is S (a day or two), M (a week), L (needs a design
decision or touches the first-frame budget).

| Feature                                                                                                                                         | Lines in its own files | Covered today | Difficulty |
| ----------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------- | ------------- | ---------- |
| Sidebar: worktree rows                                                                                                                          | 18                     | partial       | M          |
| Sidebar: git glyphs (dirty, ahead/behind, stash, submodules)                                                                                    | -                      | none          | M          |
| Sidebar: workspaces, zones, folders, terminals, reorder                                                                                         | 65                     | partial       | M          |
| Workspace switch and resurrection                                                                                                               | 14                     | none          | L          |
| Session model, tabs, layout persistence                                                                                                         | 25                     | none          | L          |
| Pins strip and persisted sidebar state                                                                                                          | 4                      | none          | S          |
| Panel: Changes (status rows, inline hunks)                                                                                                      | 24                     | partial       | M          |
| Panel: Git actions (stage, unstage, discard, commit, amend, rebase, squash, fixup, reword, drop, cherry-pick, revert, reset, push, pull, fetch) | 24                     | partial       | M          |
| Panel: Git documents (branches, commits, stashes, rebase plan, commit show)                                                                     | -                      | none          | M          |
| Panel: Pull request                                                                                                                             | 16                     | partial       | M-L        |
| Panel: Checks and CI                                                                                                                            | 33                     | partial       | M          |
| Panel: Issues (tracker) and the issue/worktree link                                                                                             | 39                     | partial       | M          |
| Panel: Work (my work, across repos)                                                                                                             | -                      | none          | M          |
| Panel: Log                                                                                                                                      | -                      | none          | S          |
| Panel: Tasks and tests                                                                                                                          | 25                     | partial       | M          |
| Panel: Files, tree, preview, paste                                                                                                              | 17                     | partial       | M-L        |
| Search and replace, quick open                                                                                                                  | 6                      | rows exist    | S          |
| Panel: Symbols and entities (semantic)                                                                                                          | 20                     | partial       | S-M        |
| Diagnostics (LSP)                                                                                                                               | 13                     | none          | L          |
| Panel: Merge queue and the fold-actor                                                                                                           | 163                    | partial       | M-L        |
| Panel: PR queue and review tasks                                                                                                                | 48                     | none          | M          |
| Panel: Pipeline board                                                                                                                           | 32                     | rows exist    | M-L        |
| Agents: launch, accounts, bundles, identities, automations                                                                                      | 100                    | partial       | M-L        |
| System: hosts                                                                                                                                   | 30                     | partial       | M          |
| System: environments                                                                                                                            | 9                      | none          | M          |
| System: sandbox, containers, toolchain, warm pool                                                                                               | 91                     | partial       | M          |
| System: shares and port forwards                                                                                                                | 8                      | none          | M          |
| Notifications and attention                                                                                                                     | 23                     | partial       | S-M        |
| Masthead: daemon chip, program chip, state-DB banner                                                                                            | 1                      | partial       | S          |
| Statusbar: weather                                                                                                                              | 5                      | none          | S          |
| Statusbar: calendar clocks, events, reminders                                                                                                   | 29                     | partial       | S          |
| Statusbar: AI usage and fleet badge                                                                                                             | 4                      | none          | S          |
| Statusbar and sidebar: LOC, sizes, disk                                                                                                         | 24                     | none          | S-M        |
| Metrics scrape chips                                                                                                                            | 2                      | none          | S          |
| Command palette and pickers                                                                                                                     | 27                     | none          | M          |
| Onboarding, setup wizard, settings                                                                                                              | 10                     | none          | M          |
| Themes                                                                                                                                          | 5                      | none          | S          |
| Worktree creation (wizard, hooks, provisioning)                                                                                                 | 84                     | partial       | L          |
| Worktree rename, delete, close teardown                                                                                                         | 21                     | none          | M          |
| Pane runtime (in-process PTYs)                                                                                                                  | 23                     | partial       | M          |
| Provider and remote machinery hosted in the UI process                                                                                          | 141                    | partial       | S-M        |
| Event loop, hydration, startup wiring                                                                                                           | 257                    | none          | L          |

#### Sidebar: worktree rows

- **Where**: `sidebar.rs`, `worktree_snapshot.rs`, `handlers/switch_cache.rs`, `worktree_discovery.rs`, `warmcache.rs`; hydrate.rs: `db_worktree_list*`, `row_is_*`, `workspace_list` (~12).
- **Lines**: 18 (DB 8, git 9, fs 1).
- **Reads or does**: registry rows, branch observation, remote flag, window titles, agent binding, env, ordering.
- **Covered today**: `worktrees` topic and `worktrees.list`: path, branch, repo_root, location, created_at only.
- **Needs**: Grow `worktrees` into a `sidebar` topic: workspace, zone, folder, position, title, agent, env, sandbox profile, remote state, PR state, activity.
- **Difficulty**: M: data only; the hard part is the warm-start snapshot and optimistic carry-over.

#### Sidebar: git glyphs (dirty, ahead/behind, stash, submodules)

- **Where**: hydrate.rs: `collect_sidebar_status` (3 `git_handle` reads), glyph cache.
- **Lines**: none in whole files.
- **Reads or does**: per-worktree git reads on a throttled scan pool, a persisted last-known-good cache.
- **Covered today**: none (`git.status` is one worktree at a time).
- **Needs**: A `glyph` object per worktree inside `sidebar`; the service owns the scan pool and the persisted cache.
- **Difficulty**: M: bounded scans and last-known-good semantics must survive the move.

#### Sidebar: workspaces, zones, folders, terminals, reorder

- **Where**: `handlers/sidebar_actions.rs`, `handlers/sidebar_folder.rs`, `handlers/sidebar_keys.rs`, `handlers/sidebar_reorder.rs`, `zone_ui.rs`, `workspace_picker.rs`, `workspace_create.rs`, `workspace_identity.rs` and 3 more.
- **Lines**: 65 (DB 34, git 15, process 15, fs 1).
- **Reads or does**: register, clone, remove a workspace; assign a zone; file a worktree into a folder; create, rename, delete a terminal; persist order.
- **Covered today**: `project.*` and `program.*` CRUD, `folders.assign`.
- **Needs**: `workspaces.{list,add,clone,remove,resolve_root}`, `zones.assign`, `folders.{create,rename,rm}`, `terminals.{create,rename,rm}`, `sidebar.reorder` (all in `action-routes.md`).
- **Difficulty**: M: many small writes, each already a pure function over `Db`.

#### Workspace switch and resurrection

- **Where**: `workspace_switch_prep.rs`, `handlers/startup.rs`, `config_startup.rs`; hydrate.rs: `load_or_seed_session`, `prune_stale_worktree_groups` (~10); session.rs below.
- **Lines**: 14 (DB 11, git 1, process 1, fs 1).
- **Reads or does**: layout rows, tombstones, active workspace, flush-before-resurrect barrier, DB integrity and quarantine status.
- **Covered today**: none.
- **Needs**: `session` topic and `session.apply` (tasks 4.3), `workspaces.activate`; `status.state_db`.
- **Difficulty**: L: single-writer persistence and the `db_task::flush` ordering move with it.

#### Session model, tabs, layout persistence

- **Where**: `session.rs`, `handlers/worktree_launch.rs`, `loading/track.rs`, `handlers/mod.rs`; run.rs: `persist_session_layout*`, `persist_active_focus`, resurrected-layout write (4).
- **Lines**: 25 (DB 20, git 5).
- **Reads or does**: `Session::write_layout`, `persist`, `resurrect`, active tab; relaunch of resurrected tabs.
- **Covered today**: none (the daemon registry is flat).
- **Needs**: `SessionOp` and `session.model` (add-runtime-session-split phase 2).
- **Difficulty**: L: the loop reads the model everywhere; only mutations move.

#### Pins strip and persisted sidebar state

- **Where**: `handlers/sidebar_persist.rs`; run.rs: `persist_pin_state` (1).
- **Lines**: 4 (DB 4).
- **Reads or does**: `pin_state:<session>` in `ui_state`.
- **Covered today**: none.
- **Needs**: `pins` topic (planned) and `pins.set`.
- **Difficulty**: S: one key.

#### Panel: Changes (status rows, inline hunks)

- **Where**: `diff_watch.rs`, `git_watch.rs`, `bounded_git_probe.rs`, `git_handle.rs`, `panel_util.rs`; hydrate.rs: `build_panel` (17: status, diff, ahead/behind, merge state, stash); run.rs: `spawn_hunk_fetch`, `spawn_stage_doc_fetch`, `spawn_patch_doc_fetch` (about 8 `CliGit`).
- **Lines**: 24 (DB 4, git 3, process 4, fs 13).
- **Reads or does**: porcelain status, `diff HEAD`, hunks, ahead/behind, stash count, merge banner; a recursive fs-watcher refreshes it.
- **Covered today**: `git.status` (path and two-letter code) and `panel:<wt>` git section: file list only.
- **Needs**: `panel:<wt>:changes` (rows, staged state, per-file counts) plus `git.diff` and `git.hunks` for the lazy bodies; the watcher moves into the service and pokes the topic.
- **Difficulty**: M: the git reads already sit behind `GitBackend`; the watcher and last-known-good caches must move with them.

#### Panel: Git actions (stage, unstage, discard, commit, amend, rebase, squash, fixup, reword, drop, cherry-pick, revert, reset, push, pull, fetch)

- **Where**: `gitmut.rs`, `panel/gitui.rs`, `handlers/panel_changes.rs`; run.rs: `enqueue_git_op`, `handle_git_msg` (about 6).
- **Lines**: 24 (DB 6, git 17, provider 1).
- **Reads or does**: `GitOp` (20 variants) run by `gitmut::execute_for_worktree` off the loop; line-level staging.
- **Covered today**: `git.stage`, `git.commit` (file granularity).
- **Needs**: `git.op` as one tagged union over `GitOp` with progress and outcome, or the per-verb rows `git.sync`, `git.discard`, `git.rebase`; scope `git`.
- **Difficulty**: M: the enum is already the wire shape; line selection and rebase plans stream.

#### Panel: Git documents (branches, commits, stashes, rebase plan, commit show)

- **Where**: hydrate.rs: `branch_list_load`, `refresh_commit_cache*` (3); run.rs: `spawn_branch_log_fetch`, `spawn_stash_diff_fetch`, `spawn_rebase_*_fetch`, `spawn_commit_*_fetch`, `spawn_submodule_scan` (about 9 `CliGit`).
- **Lines**: none in whole files.
- **Reads or does**: lazy git reads that populate the git-family overlays.
- **Covered today**: none.
- **Needs**: `panel:<wt>:git` (branches, commits, stashes, rebase state) and `git.show`.
- **Difficulty**: M: lazy, paged reads.

#### Panel: Pull request

- **Where**: `actions.rs`; actions.rs: `run_pr_merge`, `run_pr_create`, `run_pr_view_action`, `spawn_pr_view_fetch`, `spawn_diff_view_fetch`, `spawn_usage` and the CI cancel and re-run are all loop-side effects that call the forge and DB directly (`open_url_with` in the same file is the exempt kind); hydrate.rs: `spawn_pr_cache_refresh*`, `scoped_open_pr_maps`, `populate_review_tasks` (about 9: forge handle, issue router, DB cache).
- **Lines**: 16 (DB 9, forge 6, process 1).
- **Reads or does**: cached PR panel, review snapshot and threads, mergeability, open-PR map, PR-to-automation edges, merged-worktree auto-clean.
- **Covered today**: `pr.status` rows; `panel:<wt>` PR section: number, title, branch, state, url, draft.
- **Needs**: Extend `PrView` (base, head oid, mergeable, merge state, reviews, threads) plus actions `pr.merge`, `pr.comment`, `pr.resolve_thread`; the auto-clean (`maybe_clean_merged_worktrees`, which deletes `target/`) becomes a service job.
- **Difficulty**: M-L: the forge seam is service-side already; the panel shape is large and the cleanup is a destructive action on the hydration thread today.

#### Panel: Checks and CI

- **Where**: `ci_refresh.rs`, `ci_autofix.rs`, `pr_head_outcome.rs`, `forge_handle.rs`; hydrate.rs: `validate_ci_id` (2); actions.rs: CI cancel and re-run through `thegn_svc::ci` (3).
- **Lines**: 33 (DB 13, git 6, forge 13, provider 1).
- **Reads or does**: run history refresh on a ttl, log fetch, re-run, cancel, CI-failure handoff to the PR-queue agent.
- **Covered today**: `ci.runs`, `ci.logs`; `panel:<wt>` CI section.
- **Needs**: `ci.rerun`, `ci.cancel`, `ci.autofix` (exec scope); `ci` section grows a ttl hint.
- **Difficulty**: M.

#### Panel: Issues (tracker) and the issue/worktree link

- **Where**: `handlers/tracker.rs`, `hydrate_tracker.rs`, `repo_issues.rs`, `plugin_providers.rs`, `handlers/plugins.rs`; hydrate.rs: `spawn_my_work_refresh` issue half (about 4).
- **Lines**: 39 (DB 7, git 9, forge 22, provider 1).
- **Reads or does**: tracker issue cache, links, partial-cache markers, create-worktree-from-issue, provider-as-plugin routing.
- **Covered today**: `issues.list`, `issues.get`, `issues.update`, `issues.comment`.
- **Needs**: `panel:<wt>:issues` topic; `issues.link` (write); `worktrees.create` gains `issue`.
- **Difficulty**: M.

#### Panel: Work (my work, across repos)

- **Where**: hydrate.rs: `spawn_my_work_refresh`, `build_across` (about 9).
- **Lines**: none in whole files.
- **Reads or does**: cross-repo PR and issue aggregation with a scope toggle.
- **Covered today**: none.
- **Needs**: `work` topic, user scoped.
- **Difficulty**: M: aggregation across repos already pure in `thegn_core::aggregate`.

#### Panel: Log

- **Where**: hydrate.rs: log tail scan (`read_log_tail_lines`, `update_log_error_total*`, 4 file reads, not matched by the pattern).
- **Lines**: none in whole files.
- **Reads or does**: tails the process log file and counts error lines for the badge.
- **Covered today**: none.
- **Needs**: Decide whose log it is: the service log is a `logs` topic; the frontend's own log stays local.
- **Difficulty**: S: but see the open question in section 9.

#### Panel: Tasks and tests

- **Where**: `task.rs`, `run_test_cache.rs`; run.rs: `persist_tests_for_worktree` (1).
- **Lines**: 25 (DB 2, process 21, fs 2).
- **Reads or does**: runs configured tasks and test commands headless with captured output, last-run cache, failure notification.
- **Covered today**: `tools.run` opens a pane; it does not capture.
- **Needs**: `tasks.{list,run,cancel}` and `panel:<wt>:tasks` (run records, output tail).
- **Difficulty**: M: output streaming and cancellation.

#### Panel: Files, tree, preview, paste

- **Where**: `preview_fetch.rs`, `preview_jobs.rs`, `preview_watch.rs`, `rasterize.rs`, `drawer_state.rs`, `handlers/paste_image.rs`.
- **Lines**: 17 (process 7, fs 3, net 7).
- **Reads or does**: file tree, bounded reads (`git show`, converters in a sandbox), URL fetch, preview port discovery, document rasterisation, clipboard image drop.
- **Covered today**: `preview.fetch` (URL only).
- **Needs**: `files.tree`, `files.read` (bounded), `preview.render` (server side image), `files.paste_image`.
- **Difficulty**: M-L: rasterisation spawns converters; render server side or in pure Rust.

#### Search and replace, quick open

- **Where**: `search_apply.rs`, `search_everywhere.rs`, `search_worker.rs`, `fff_backend.rs`.
- **Lines**: 6 (DB 1, provider 1, fs 4).
- **Reads or does**: ripgrep-style walk with `ignore`, content grep, fuzzy file rank, guarded multi-file write.
- **Covered today**: `search.query`, `search.replace`.
- **Needs**: `files.rank` for quick open; nothing else.
- **Difficulty**: S: the rows exist, the TUI does not call them.

#### Panel: Symbols and entities (semantic)

- **Where**: `repo_index.rs`, `blast_radius.rs`, `structural.rs`, `structural_diff.rs`.
- **Lines**: 20 (DB 13, git 1, provider 3, process 3).
- **Reads or does**: entity index build, blast radius, `ast-grep` and difftastic subprocesses.
- **Covered today**: `semantic.map`, `semantic.blast_radius`.
- **Needs**: `panel:<wt>:symbols`; `diff.structural` for the structural diff.
- **Difficulty**: S-M.

#### Diagnostics (LSP)

- **Where**: `lsp.rs`.
- **Lines**: 13 (provider 13).
- **Reads or does**: language servers spawned and fed by the UI process; diagnostics channel.
- **Covered today**: none.
- **Needs**: `lsp.status` and `panel:<wt>:diagnostics`; servers hosted in the service.
- **Difficulty**: L: interactive, per-file, and needs the document text the user is editing.

#### Panel: Merge queue and the fold-actor

- **Where**: `handlers/merge_queue.rs`, `integrate.rs`, `integrate_gate.rs`, `integrate_persistence.rs`, `integrate_rerere.rs`, `merge_cleanup.rs`, `merge_driver.rs`, `merge_driver_claim.rs` and 6 more; hydrate.rs: `merge_queue` and claim rows (2).
- **Lines**: 163 (DB 88, git 55, process 13, fs 7).
- **Reads or does**: queue rows and claims, fold runs, sweep of landed worktrees, agent drain, cleanup, remote ingest, notifications.
- **Covered today**: `merge.list`, `merge.add`, `merge.clear`.
- **Needs**: `merge_queue:<repo>` topic, `merge.integrate`, `merge.sweep`, `merge.drain` (exec), `merge.claims`.
- **Difficulty**: M-L: the engines are large but already CLI-reachable; the TUI only has to stop hosting them.

#### Panel: PR queue and review tasks

- **Where**: `handlers/pr_queue.rs`, `pr_driver.rs`, `pr_agent_lease.rs`, `pr_authorship.rs`, `review_handoff_headless.rs`, `review_task_handoff.rs`; hydrate.rs: `populate_review_tasks` (1).
- **Lines**: 48 (DB 37, git 4, forge 7).
- **Reads or does**: watched PRs, refresh pass, review-task handoff, agent lease.
- **Covered today**: none.
- **Needs**: `pr_queue` topic; `pr_queue.{add,refresh,handle_review}`.
- **Difficulty**: M.

#### Panel: Pipeline board

- **Where**: `pipeline_board/action.rs`, `pipeline_board/mod.rs`, `autopilot_driver.rs`.
- **Lines**: 32 (DB 13, git 12, forge 7).
- **Reads or does**: dispatch roster sampling, stage actions, issue-autopilot supervision.
- **Covered today**: `dispatches.*`, `autopilot.status`.
- **Needs**: `pipeline` topic (roster and history) and `pipeline.action`; the autopilot driver becomes a service worker.
- **Difficulty**: M-L: the roster rows exist, the supervisor does not.

#### Agents: launch, accounts, bundles, identities, automations

- **Where**: `agent.rs`, `agent_run.rs`, `agent_configs.rs`, `agent_ssh.rs`, `bridge_sup.rs`, `automation_runtime.rs`, `automation_executor.rs`, `automation_events.rs` and 2 more.
- **Lines**: 100 (DB 63, git 6, provider 19, process 9, fs 3).
- **Reads or does**: agent launch resolve, login sync into sandboxes, headless agent runs, event-rule evaluation, host placement.
- **Covered today**: `launch.preset`, `agent.list`, `agent.sessions`, `tools.run`, `automations.*`.
- **Needs**: `launch.choice`, `bindings.{list,set}`; run the automation runtime and agent runs in the service.
- **Difficulty**: M-L.

#### System: hosts

- **Where**: `host_ui.rs`, `handlers/host.rs`, `handlers/host_heal.rs`, `host_flow.rs`, `host_provision.rs`.
- **Lines**: 30 (DB 22, git 2, provider 4, fs 2).
- **Reads or does**: host rows, `ensure_ready`, reprobe, add and remove, per-worktree provisioning.
- **Covered today**: `host.discover` (discovery only).
- **Needs**: `hosts` topic; `hosts.{add,remove,ensure,reprobe}`.
- **Difficulty**: M.

#### System: environments

- **Where**: `env_ui.rs`, `env_wizard.rs`, `env_halt.rs`.
- **Lines**: 9 (DB 5, provider 2, cfg 1, secret 1).
- **Reads or does**: environment rows, create and remove (config write plus secret backend).
- **Covered today**: none.
- **Needs**: `environments` topic; `environments.{create,remove}` (admin).
- **Difficulty**: M.

#### System: sandbox, containers, toolchain, warm pool

- **Where**: `sandbox_profile_ui.rs`, `sandbox_start.rs`, `monitor.rs`, `monitor/state.rs`, `monitor_action.rs`, `toolchain_ui.rs`, `mise_provider.rs`, `lifecycle.rs` and 6 more.
- **Lines**: 91 (DB 59, git 8, provider 10, process 14).
- **Reads or does**: profile pins, runtime start, container start, stop, prune, toolchain install, warm set, hibernate, repo-overlay trust-on-first-use.
- **Covered today**: `containers.list`, `containers.control`, `containers.prune`, `worktrees.sandbox_profile(_set)`.
- **Needs**: `toolchain.install`, `pool.target_adjust`, `repo_trust.{list,approve}` (admin); `containers` topic fed by the runtime event stream.
- **Difficulty**: M.

#### System: shares and port forwards

- **Where**: `share.rs`, `forward.rs`, `revtunnel.rs`; run.rs: share and forward persistence (about 9 `db_task` writes).
- **Lines**: 8 (DB 1, provider 6, process 1).
- **Reads or does**: UI-owned `ShareSupervisor` and forward supervisor, public ingress.
- **Covered today**: `shares.start`, `shares.stop`, `forwards.add`, `forwards.remove` on supervisors the service owns (`daemon::share_service`, THE-3715), and the `shares` topic for the list (stored rows plus what the service supervises, with `state`, `provider`, `service_owned`). A service share outlives every client and holds the daemon from idle-exit.
- **Needs**: the terminal UI to start and stop its shares through those verbs when a daemon is present (it still drives its own `ShareSupervisor` and its auto-forward detector); restoring service shares when the daemon starts (today the rows that were `up` are adopted by the next terminal UI's restore).
- **Difficulty**: M: a lifetime decision, not only a move.

#### Notifications and attention

- **Where**: `notify.rs`, `attention_status.rs`, `handlers/attention.rs`, `launch_notice.rs`, `push_notify.rs`, `hydrate_feed.rs`; run.rs: `notify::record`, mark-read (3).
- **Lines**: 23 (DB 17, git 1, forge 5).
- **Reads or does**: inbox rows, unread counts, route, do-not-disturb, mode, mark read, delivery (desktop, sound, push).
- **Covered today**: `notify.push` (write only).
- **Needs**: `notifications` topic; `notify.mark_read`, `notify.mark_all_read`; delivery, do-not-disturb and the routing mode stay with the delivering process (section 6). `notify.route_set` was not added: the daemon records without routing, so nothing would read it (lane V1; `notify-dnd-toggle` and `notify-mode-cycle` are `HostOnly`).
- **Difficulty**: S-M.

#### Masthead: daemon chip, program chip, state-DB banner

- **Where**: `hydrate_refresh_ticker.rs`; run.rs startup probes (2).
- **Lines**: 1 (DB 1).
- **Reads or does**: daemon probe, pane count, DB availability.
- **Covered today**: `status` topic: version, id, session count, accepting.
- **Needs**: Extend `status` with `state_db` and counters.
- **Difficulty**: S.

#### Statusbar: weather

- **Where**: `hydrate_weather.rs`.
- **Lines**: 5 (DB 4, forge 1).
- **Reads or does**: weather fetch for the configured location.
- **Covered today**: none.
- **Needs**: `weather` topic.
- **Difficulty**: S.

#### Statusbar: calendar clocks, events, reminders

- **Where**: `hydrate_calendar.rs`, `calendar_docs.rs`, `handlers/calendar.rs`.
- **Lines**: 29 (DB 22, forge 7).
- **Reads or does**: event sync, world clocks, reminder claim in the DB, reminder to notification.
- **Covered today**: `calendar.events`, `calendar.clocks`, `calendar.ingest`.
- **Needs**: `calendar` topic; reminders become a service job.
- **Difficulty**: S.

#### Statusbar: AI usage and fleet badge

- **Where**: `handlers/usage_alert.rs`, `fleet_read.rs`.
- **Lines**: 4 (DB 3, provider 1).
- **Reads or does**: usage gather and alert evaluation; provider-sandbox cost read.
- **Covered today**: none.
- **Needs**: `usage` and `fleet` topics.
- **Difficulty**: S.

#### Statusbar and sidebar: LOC, sizes, disk

- **Where**: `measure/disk.rs`, `measure/loc.rs`, `measure/mod.rs`.
- **Lines**: 24 (DB 15, git 1, fs 8).
- **Reads or does**: background `du` walk with generation pruning of `target/`, tokei LOC.
- **Covered today**: none.
- **Needs**: `measure` topic per worktree; the scans and the pruning run in the service.
- **Difficulty**: S-M: the pruning is destructive and policy-driven.

#### Metrics scrape chips

- **Where**: `metrics.rs`.
- **Lines**: 2 (net 2).
- **Reads or does**: Prometheus endpoint scraper.
- **Covered today**: none.
- **Needs**: `metrics` topic.
- **Difficulty**: S.

#### Command palette and pickers

- **Where**: `palette.rs`, `run_palette_db.rs`, `run_pending_db.rs`.
- **Lines**: 27 (DB 26, fs 1).
- **Reads or does**: accounts, bundles, identities, layouts, workspaces, usage ranks; binding writes; pool and host adds.
- **Covered today**: none.
- **Needs**: `bindings.{list,set}`, `layouts.{list,get,save}`, `workspaces.list`; ranking is a client preference.
- **Difficulty**: M.

#### Onboarding, setup wizard, settings

- **Where**: `onboarding.rs`, `handlers/onboarding.rs`.
- **Lines**: 10 (DB 3, forge 1, cfg 5, secret 1).
- **Reads or does**: detect forge, hosts and keyring; write config keys and accounts.
- **Covered today**: none.
- **Needs**: `config.get`, `config.set` (admin) and the `config` topic; the keyring probe asks the service.
- **Difficulty**: M: needs the client-preference versus service-config split (section 9).

#### Themes

- **Where**: `theme_store.rs`.
- **Lines**: 5 (fs 3, cfg 2).
- **Reads or does**: user theme directory plus an fs-watcher.
- **Covered today**: none.
- **Needs**: Theme list in the `config` topic; see the exemption rule in section 6.
- **Difficulty**: S.

#### Worktree creation (wizard, hooks, provisioning)

- **Where**: `wizard.rs`, `handlers/wizard.rs`, `handlers/creating.rs`, `git_worktree.rs`, `worktree_lifecycle.rs`, `hook_run.rs`, `parity.rs`, `ssh_seed.rs` and 3 more.
- **Lines**: 84 (DB 50, git 20, provider 2, process 12).
- **Reads or does**: branch naming, `git worktree add`, lifecycle hooks, remote parity seed, provisioning progress.
- **Covered today**: `worktrees.create` (repo and branch only).
- **Needs**: Extend the request with `base`, `sandbox`, `agent`, `template`, `issue` and stream progress.
- **Difficulty**: L: the progress model and the failover paths.

#### Worktree rename, delete, close teardown

- **Where**: `handlers/worktree_rename.rs`, `handlers/worktree_delete.rs`, `close_teardown.rs`, `agent_teardown.rs`.
- **Lines**: 21 (DB 8, git 13).
- **Reads or does**: rename intent with crash recovery, delete with dirty check, managed-sandbox teardown.
- **Covered today**: none.
- **Needs**: `worktrees.rename`, `worktrees.remove`.
- **Difficulty**: M.

#### Pane runtime (in-process PTYs)

- **Where**: `pane.rs`, `pane_pty.rs`, `panes.rs`, `pane_recovery.rs`, `pane_source.rs`, `pty_drain.rs`.
- **Lines**: 23 (DB 7, git 1, provider 9, process 6).
- **Reads or does**: pins, drawer and corner panes are always in-process PTYs; the daemon route silently falls back to an in-process PTY; remote-provider panes use a provider exec session; the drain writes notifications and health marks.
- **Covered today**: `sessions.open`, `sessions.attach`, `sessions.input`, `sessions.resize`.
- **Needs**: Every pane is a session; ephemeral ones carry a flag; the drain's DB writes become service events.
- **Difficulty**: M.

#### Provider and remote machinery hosted in the UI process

- **Where**: `provider_factory.rs`, `provider_git.rs`, `provider_workdir.rs`, `egress_admit.rs`, `fly_reaper.rs`, `vps_reaper.rs`, `managed_ssh_rotation.rs`, `managed_tool.rs` and 9 more.
- **Lines**: 141 (DB 24, git 9, provider 44, process 52, fs 9, net 3).
- **Reads or does**: provider sessions, reapers, key rotation, tool acquisition, Nix cache, call-home, remote polling, proxy supervision.
- **Covered today**: `mcp_proxy.*`, `model_proxy.*`, `leases.list`.
- **Needs**: Relocate into the service tree (section 8, slice 18).
- **Difficulty**: S-M: mostly a move; each has a trigger in `run.rs`.

#### Event loop, hydration, startup wiring

- **Where**: `run.rs`, `hydrate.rs`, `hydrate_terminal.rs`, `main.rs`, `db_task.rs`, `db_maintain.rs`, `chrome.rs`.
- **Lines**: 257 (DB 103, git 103, forge 11, provider 30, process 2, fs 8).
- **Reads or does**: everything above, assembled: `Model` hydration, 28 `db_task` writes and 13 `Db::open` reads in `run.rs`, forge and git handle installation, the DB writer thread.
- **Covered today**: none.
- **Needs**: Each zone above deletes its share; the loop and hydration are retired last.
- **Difficulty**: L: the file-level ratchet reaches zero only here.

### 4.3 The CLI

45 pinned verb files: 19 bypass, row exists, 16 bypass, no row yet, 8 client for some verbs, DB for others, 2 host-local by nature, decide. The CLI is the same migration as the
compositor with a different caller. Most verbs already have a catalog row
(`covered`); they read or write the database instead of calling it. The `gap`
verbs are the same rows the compositor needs (`git.diff`, `merge.integrate`,
`shares.*`), so the rows are written once and serve both. Appendix B has the
table.

Two verbs are host-local by nature and are judgement calls the ratchet cannot
make: `cmd/config.rs` and `cmd/mcp.rs` edit config files on the machine they run
on. They are pinned until someone decides, by the rule in section 6, between a
`config.set` row and an exemption. `cmd/secret.rs` has rows but the call has to
reach the host that holds the credentials, which is the same remote-CLI question
for every verb.

## 5. Background producers and where they go

The compositor starts long-lived workers and spawns `spawn_blocking` jobs that
fill the model. Source: `docs/audits/worker-inventory-2026-11.md` plus a read of
the hydration entry points. Destination rule: **a producer that computes
workspace state moves behind the service and publishes a view topic; a producer
that exists to present on this seat stays.**

| Producer (file or thread)                                                                                                                   | Today                                                                    | After                                                                                                                                                                        |
| ------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Model hydration: `hydrate::spawn_model_hydration`, `build_model`, `spawn_panel_prefetch`, `spawn_pr_cache_refresh`, `spawn_my_work_refresh` | `spawn_blocking` jobs the loop kicks on a refresh channel                | view builders in `daemon/views.rs` (`ServiceBuilder::build` arms), subscriber-gated                                                                                          |
| `thegn-ticker` (`hydrate_refresh_ticker.rs`)                                                                                                | 500 ms base cadence, slots for weather, calendar, CI, fleet, stats       | a service refresh scheduler that exists only while a topic is subscribed; the client keeps only animation                                                                    |
| Diff and git fs-watchers (`diff_watch.rs`, `git_watch.rs`, `retarget_diff_watcher`)                                                         | recursive `notify` watcher per active worktree, built off-thread         | service-side watcher per subscribed worktree; it pokes the topic, never the client                                                                                           |
| `thegn-glyph` scan pool (`scan_pool.rs`), `warmcache.rs`                                                                                    | throttled git reads over every worktree, persisted last-known-good       | service-side; the persisted cache becomes the service's published snapshot                                                                                                   |
| `remote_poll.rs`, `merge_remote.rs`, `remote_sync.rs`                                                                                       | the `↓N` badge poller and cross-host branch ingest                       | service workers                                                                                                                                                              |
| Merge queue driver and sweep, fold-actor, PR queue driver, CI refresh and autofix, `thegn-mqlease`, `thegn-prlease`                         | spawned by loop glue in `handlers/merge_queue.rs`, `pr_queue.rs`         | service workers; the TUI triggers them with `merge.*`, `pr_queue.*`, `ci.*`                                                                                                  |
| `measure/` (`du`, tokei, `target/` generation pruning)                                                                                      | background scan on the disk worker                                       | service; publishes `measure`; the pruning is a policy job, not a client action                                                                                               |
| Weather, calendar, usage, fleet, metrics scraper (`thegn-metrics`)                                                                          | off-loop refreshers                                                      | service; topics `weather`, `calendar`, `usage`, `fleet`, `metrics`                                                                                                           |
| `thegn-automate`, automation executor                                                                                                       | UI-process evaluator                                                     | service (`automations.*` rows already exist)                                                                                                                                 |
| Plugin runtime (`thegn-plugins`, `thegn-plugdisp`, `handlers/plugins.rs`, `apps/plugin.rs`)                                                 | resident plugin processes owned by the UI; app tabs render in the UI     | resident processes owned by the service (`thegn-svc::plugin::session` already owns them); `plugins` topic; an app tab's `AppView` is a topic and input goes back as an event |
| `thegn-lsp-brdg`, LSP servers (`lsp.rs`)                                                                                                    | servers spawned and fed by the UI process                                | service; `panel:<wt>:diagnostics`                                                                                                                                            |
| `thegn-forward`, `ShareSupervisor` (`share.rs`, `forward.rs`)                                                                               | UI-owned tunnels and forwards                                            | service; lifetime then outlives the UI, which section 9 asks to confirm                                                                                                      |
| `thegn-mcp-up`, `thegn-proxy-sup`, `thegn-sbx-exec`, `thegn-sbx-net`, `thegn-brfswatch`                                                     | hubs, supervisor and event streams started by the UI                     | service; the container event stream feeds a `containers` topic                                                                                                               |
| `thegn-db-writer` (`db_task.rs`)                                                                                                            | the compositor's own SQLite writer thread                                | deleted; the service is the single writer                                                                                                                                    |
| `thegn-keyring` (`secret.rs`)                                                                                                               | bounded keyring job queue                                                | service holds provider tokens; the keyring probe in onboarding asks the service                                                                                              |
| `thegn-procs` (`proc_worker.rs`), `thegn-monitor` (`monitor_sampler.rs`)                                                                    | local OS sampling: process list, CPU, memory, GPU, network, disk         | see the local-versus-remote discussion below                                                                                                                                 |
| `thegn-writer`, `thegn-pty-read`, `thegn-pty-write`, `thegn-splash`, `thegn-themes`, `thegn-desk-ntfy`, sound, clipboard                    | outer-terminal frame writer, PTY pumps, splash, theme requests, delivery | stay: they present on this seat. The PTY threads become attach-stream pumps and own no PTY                                                                                   |
| `thegn-perf-thr`, `profile.rs`                                                                                                              | in-process self-profiler                                                 | stays; it measures the process it is in                                                                                                                                      |

**Local versus remote: which machine does "local CPU" mean?** The honest answer
is that today's chips conflate two questions, and a remote TUI forces them
apart.

- _Can this workspace take more work?_ CPU, memory, swap, direct-reclaim rate,
  GPU, disk free, container count, load, the process list, the `thegn.slice`
  ceiling. These describe the machine that runs builds, agents and containers:
  the service host. In local mode that is also the seat, so nothing changes. When
  the TUI is remote they must come from the service and say so (the host name
  appears on the chip when it differs from the seat). They become `monitor:<tab>`
  topics, demand-selected so the sampler runs only while a tab is open, which is
  how `monitor_sampler.rs` already behaves in-process.
- _What is the seat doing?_ Battery, the local clock and time zone, the link to
  the service (latency, reconnects), the local network path, a local media
  player, the keyring on the seat. These belong to the user's device and are
  probed by the client; a browser cannot read most of them, so the web client
  shows what it can and omits the rest.
- Never mix the two on one chip without a label. Battery next to a remote host's
  CPU reads as one machine's health.
- Connectivity is two things too. `thegn_core::connectivity` is fed passively by
  the failures and successes of the network calls the process itself makes
  (the `gh` circuit, CI and issue refresh, ssh retries). Once those calls are
  the service's, the "offline" state is the service's and belongs in `status`;
  the client adds its own link state (latency, reconnects) from the transport.
- Weather and calendar are user data, not machine data. They are service topics
  because the credentials and the location live in the service's config, but
  they are scoped to the token's user, which is a multi-user question the
  single-owner daemon has not had to answer (section 9).
- A "This device" monitor tab is possible and would be client-local by the
  seat rule; it is not on the critical path and the web client cannot have it.

## 6. What stays frontend-local, and the rule

**The rule.** Ask what the result belongs to. If it belongs to the user's
_seat_ (their display, keyboard, pointer, clipboard, speaker, microphone,
local launcher, or a preference about how they look at things) it is
frontend-local. If it belongs to the _workspace_ (repositories, worktrees,
sessions, pull requests, issues, agents, containers, credentials, the merge
queue) it goes through the control API, however convenient a direct call is. A
second test settles edge cases: _would a second client, attached to the same
workspace, need to see the result or be affected by it?_ If yes, it is workspace
state.

Frontend-local, with the reason:

- **Terminal capability probing and the outer terminal**: `termcaps`, the DA and
  XTVERSION probe, the frame writer, kitty graphics relay, the alt-screen
  contract. Only the seat's terminal knows what it can draw.
- **Clipboard** (`clipboard.rs`, OSC 52, paste-register): the seat's clipboard. A
  clipboard _image_ paste has two halves: reading the seat clipboard is local;
  putting the file into a worktree is a workspace write (`files.paste_image`).
- **Fonts and window geometry**: font family and size, cell metrics, window
  size, scale factor.
- **Opening a URL or file on the user's machine**: `open_url_with`,
  `xdg-open`. The URL may come from the workspace; opening it is the seat's act.
- **The user's local editor and IDE handoff** (`ide_handoff.rs`) for files that
  exist on the seat. For a remote workspace the file is not on the seat, so the
  handoff is the service's `editor.open` (it already exists) or a pane on the
  remote; the local launcher is exempt only for local paths.
- **Delivery of a notification**: the desktop toast and the sound. The inbox
  record, its read state and its routing are workspace state (slice 4).
- **Dictation capture** (`voice.rs`): the microphone is the seat's. The
  transcription backend is configuration, not a frontend process.
- **Media player control and cover art** (`media_art.rs`, the `media-*` actions):
  the user's own player. The native GUI's first playback slice calls the
  seat-local `thegn-media` backend; remaining panel, chapter, fullscreen and
  chooser actions need follow-up. If control of a service-host player is
  required, that is one `media.control` row, as `action-routes.md` notes.
- **Per-client preferences**: panel and sidebar width, keymap preset, palette
  usage rank, which sections are collapsed, selection, scroll, filter, zone
  focus, overlays, theme choice, locale. Stored in a client-local file (or the
  browser's local storage), never in the state database (slice 2).
- **The session recorder** (`recorder.rs`): it records this seat's composed
  frame; the daemon's own recorder (`sessions.record`) records a session.
- **Local self-profiling** (`perf*.rs`, `profile.rs`) and the splash.
- **Host-only CLI tools**: doctor, database maintenance, release prepare, debug
  adapters, plugin development and the ssh bridges: tools that inspect or
  repair the machine they run on. If a tool's subject is a remote workspace
  (`thegn doctor` against a remote daemon) it asks the service; the local
  checks stay local.

What does **not** qualify, however local it feels: reading the config file (a
service-owned configuration is the `config` topic; client preferences are the
only local file), reading `git` for the active worktree, spawning a converter
for a preview, scanning the worktree for a file tree, running a test command,
checking whether a container runtime is installed, starting an LSP server.
Each of those is a workspace act that would have to happen on the service host
when the TUI is remote.

## 7. The `[daemon] enabled = false` story

The design says there is no second code path: the same service is hosted
in-process behind `ControlApi`. What exists and what must be built:

| Piece                 | Exists today                                                                                                                                                               | Must exist                                                                                                                                                                                        |
| --------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| The service object    | `DaemonService` (`pub(crate)`, in the host binary), with its sessions map, event broadcast, `ViewHub`, `SharedDb`, config, a shutdown token and an idle-transition channel | A constructor that builds it without `daemon::run`: no listener, a no-op idle sink, no lease reaper or idle exit, an endpoint string only if panes need `THEGN_CONTROL_SOCKET` (below)            |
| The trait             | `ControlApi` (object safe, `BoxFuture`), plus `subscribe`, `subscribe_views`, attach and detach methods                                                                    | Nothing new on the trait; it is the seam                                                                                                                                                          |
| The frontend's handle | `ControlClient` (a concrete struct with inherent methods that return `Result<Value>` and wire DTOs) for sockets and TCP; `thegn-client` for thin clients                   | A `ControlHandle` the compositor holds: one trait or enum with a socket transport and an in-process transport that calls `Arc<DaemonService>` directly and hands streams over as channels         |
| Streams               | `AttachStream` over HTTP framing; the view hub's bounded per-subscriber queues with resnapshot on lag                                                                      | An in-memory stream type implementing the same frame contract, so a lagging in-process subscriber resnapshots exactly as a remote one does                                                        |
| Waking the loop       | `TerminalWaker` pulsed by every producer; `Waker` trait in `thegn-ui-core`                                                                                                 | The in-process transport pulses the `Waker` only on a frame that changes what is drawn. Heartbeats and lease frames are dropped, as `daemon/client.rs::adapt` already does                        |
| Panes                 | `[daemon] enabled = false` selects in-process PTYs (`pane_pty.rs`); pins, drawer and corner panes are in-process even with the daemon on                                   | The in-process service owns the PTYs through the same session actors (`daemon/session.rs`); the attach stream is the only way the compositor sees a pane; `pane_pty.rs` is deleted (slice 17)     |
| The database          | the compositor opens it on its own `Db::open` and its writer thread                                                                                                        | The service opens it, off the loop, lazily; the compositor never does. First frame comes from the last published snapshot (8b.8), so the open is not on the launch path                           |
| Authority             | a unix peer with the daemon's euid gets `AuthCtx::local_admin()` (full scope) when `[serve] local_admin` is on; remote callers carry token scopes                          | The in-process caller holds `AuthCtx::local_admin()`, audited on the same `thegn::control::audit` target. No code path asks "am I in-process?" to skip a check                                    |
| Lifetime              | the daemon outlives the UI; sessions survive detach                                                                                                                        | Sessions die with the process, which is what `enabled = false` already means. No lease, no idle exit, no resurrect-after-exit                                                                     |
| Processes in panes    | `THEGN_CONTROL_SOCKET` is exported into every session so a program in a pane can reach the daemon that owns it                                                             | If the in-process host has no listener, a program in a pane cannot reach it. Decide: bind a private socket anyway (preferred; one extra file descriptor), or export nothing and document it       |
| Tests                 | `conformance.rs` in `thegn-svc` runs a suite against a service; `muse` drives the real binary                                                                              | One conformance suite run against both transports (socket and in-process) in CI, and a `muse` case with `enabled = false`. The in-process service is also the test double for frontend unit tests |

Two consequences to accept up front. First, `DaemonService` and its helpers
live in a binary crate; frontend modules must reach them only through
`ControlHandle`. A second ratchet on `crate::daemon::` imports from non-service
files would keep that honest, and is cheap to add once slice 1 lands. Second,
the in-process path is the one every frontend unit test will use, so it must be
cheap to construct: an in-memory database, no threads until used, no sockets.

The 0%-idle contract needs one test: an in-process service with no subscriber
runs no task, no timer, no watcher and no forge call (task 5.7 already asks for
the same of the daemon).

## 8. Migration order

Twenty slices. Each lands independently, leaves `just ci` green, and deletes the
ratchet lines it names (a file's line goes when its last matching line goes; a
slice that only shrinks `run.rs` or `hydrate.rs` deletes no line but is real
progress and shows in the line count). "Needs" lists slices that must land
first; "1" is the in-process host and handle, which everything else uses.

Ordering principle: start with what unblocks the most at the least risk, then
take whole zones whose producers are naturally service-side before the zones
that need new interactive protocols (LSP, creation progress, layout), and
retire the loop last. Slices 2 and 18 need nothing else and can run in
parallel with slice 1: they have no user-visible change and no new protocol, and
delete 5 and 17 lines. Slices 3 and 4 need only the handle from slice 1, add
no interactive protocol, and delete 10 and 7 lines.

| #   | Slice                                             | Needs                                 | Ratchet lines deleted | Matching lines gone | What lands                                                                                                                                                                                                                                                                                                                                                                                                                                                       | Size and risk                                             |
| --- | ------------------------------------------------- | ------------------------------------- | --------------------- | ------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------- |
| 1   | **Frontend handle and in-process service host**   | none                                  | none                  | -                   | A `ControlHandle` the frontend holds, with a socket transport (`ControlClient`) and an in-process transport that hosts `DaemonService` and the view hub without a listener (section 7). A transport-parity test runs one conformance suite against both. Task 8b.2.                                                                                                                                                                                              | M: no ratchet line moves, but everything else needs it    |
| 2   | **Client preferences store**                      | none                                  | 5 files               | 11                  | Presentation state (panel and sidebar width, keymap preset, palette usage, yank registers, monitor toggles, sidebar collapse and sort) moves from `ui_state` rows to a client-local file store with no SQLite. The GUI uses local storage. Also removes about 5 of `run.rs`'s `db_task` writes (panel and sidebar width, keymap preset, palette usage, yank register).                                                                                           | S: no service call, pure removal                          |
| 3   | **Statusbar and masthead widgets**                | 1                                     | 10 files              | 64                  | Topics `weather`, `calendar`, `usage`, `fleet`, `measure`, `metrics`; `status` gains `state_db`. These producers are naturally service-side and have no write paths.                                                                                                                                                                                                                                                                                             | S-M                                                       |
| 4   | **Notifications inbox**                           | 1, 2                                  | 7 files               | 29                  | `notifications` topic and `notify.mark_read`, `notify.mark_all_read`, `notify.route_set`. Delivery (desktop, sound) stays local and is fed from the topic.                                                                                                                                                                                                                                                                                                       | S-M: do-not-disturb and mode become shared state          |
| 5   | **Sidebar and worktrees from the view stream**    | 1                                     | 6 files               | 21                  | The `sidebar` topic (worktree rows, glyphs, workspaces, folders, terminals). The TUI draws the sidebar from it; the in-process hydration for those rows goes. Task 8b.3.                                                                                                                                                                                                                                                                                         | M                                                         |
| 6   | **Panel: git (changes, documents, actions)**      | 1, 5                                  | 12 files              | 68                  | `panel:<wt>:changes`, `panel:<wt>:git`, `git.op` or its per-verb rows, `git.diff`, `git.hunks`, `git.show`. The watcher and the last-known-good caches move into the service.                                                                                                                                                                                                                                                                                    | M: the largest read path; keep the first-frame budget     |
| 7   | **Panel: pull request and CI**                    | 1                                     | 5 files               | 49                  | Extend `PrView` and the `ci` section; add `pr.merge`, `ci.rerun`, `ci.cancel`, `ci.autofix`; move the merged-worktree auto-clean into a service job.                                                                                                                                                                                                                                                                                                             | M                                                         |
| 8   | **Panel: issues and work**                        | 1                                     | 5 files               | 39                  | `panel:<wt>:issues`, `work`, `issues.link`; plugin-provided issue routing runs in the service.                                                                                                                                                                                                                                                                                                                                                                   | M                                                         |
| 9   | **Panel: tasks, tests, log**                      | 1                                     | 2 files               | 25                  | `tasks.*` rows and `panel:<wt>:tasks`; decide the log topic.                                                                                                                                                                                                                                                                                                                                                                                                     | M                                                         |
| 10  | **Merge queue and PR queue**                      | 1, 7                                  | 20 files              | 211                 | `merge_queue:<repo>`, `pr_queue` topics and the `merge.*`, `pr_queue.*` rows; the fold-actor, sweep, driver and leases run as service workers. All 20 files go in one slice because they share the claim and lease store.                                                                                                                                                                                                                                        | M-L                                                       |
| 11  | **Files, preview, search, LSP**                   | 1                                     | 12 files              | 40                  | `files.*`, `preview.render`, `lsp.status`, `panel:<wt>:diagnostics`; the TUI calls the existing `search.query` and `search.replace`.                                                                                                                                                                                                                                                                                                                             | L: LSP is interactive and rasterisation spawns converters |
| 12  | **System panel**                                  | 1                                     | 24 files              | 136                 | `hosts`, `environments`, `containers`, `shares`, `forwards` topics and their rows; the supervisors move to the service (section 9 asks whether shares may outlive the UI).                                                                                                                                                                                                                                                                                       | L: 24 files, three admin-scoped writes                    |
| 13  | **Worktree and workspace actions**                | 5, 6                                  | 28 files              | 183                 | Task 8b.6: `worktrees.create` with progress, `worktrees.rename`, `worktrees.remove`, `workspaces.*`, `zones.assign`, `folders.*`, `terminals.*`, `sidebar.reorder`.                                                                                                                                                                                                                                                                                              | L: the creation pipeline and the failover paths           |
| 14  | **Pipeline, agents, automations**                 | 1, 10                                 | 11 files              | 122                 | `pipeline` topic, `pipeline.action`, `launch.choice`, `bindings.*`; the autopilot driver, headless agent runs and the automation runtime run in the service.                                                                                                                                                                                                                                                                                                     | L                                                         |
| 15  | **Palette, onboarding, settings, themes, config** | 1, 2                                  | 7 files               | 42                  | `config` topic, `config.get`, `config.set`, `bindings.*`, `layouts.*`, `workspaces.list`. Needs the client-preference versus service-config split decided first.                                                                                                                                                                                                                                                                                                 | M                                                         |
| 16  | **Daemon-owned session model**                    | 1, 5                                  | 2 files               | 22                  | `SessionOp`, `session.model`, resurrection in the service. Task 8b.5 (completes add-runtime-session-split).                                                                                                                                                                                                                                                                                                                                                      | L                                                         |
| 17  | **One pane path**                                 | 1, 16                                 | 6 files               | 23                  | Every pane, including pins, drawer and corner, is a session; the silent in-process fallback is removed; the drain's notification and health writes become service events.                                                                                                                                                                                                                                                                                        | M                                                         |
| 18  | **Relocate provider and remote machinery**        | 1                                     | 17 files              | 141                 | Mechanical: move into `daemon/` (or `thegn-svc`) and start them from the service. Can run in parallel with any slice after 1.                                                                                                                                                                                                                                                                                                                                    | S-M                                                       |
| 19  | **CLI onto the control API (three parts)**        | 1, plus the zone rows each verb needs | 45 files              | 354                 | Each verb calls `ControlHandle` (socket when a daemon is up, in-process otherwise), so the CLI works with no daemon and a remote one alike. Part a: reads and small verbs (list, map, notify, open, pair, project, repos, zone, proxy, sandbox, forward, disk, autopilot, automations, agent, mcp, diff, secret, config). Part b: worktree, merge, pr, ci, issue, kaneo, integrate, land, share, host, env, placement. Part c: dispatch, supervise, session, wt. | L: 44 files; `cmd/dispatch.rs` alone is 7,442 lines       |
| 20  | **Retire the loop's data path**                   | 2 to 19                               | 6 files               | 254                 | Delete `Model` hydration, the DB writer thread and the handle installers; `thegn --connect <origin>` (8b.7); first frame from the last published snapshot (8b.8) with `just bench` before and after. The ratchet is then empty and becomes a plain lint.                                                                                                                                                                                                         | L                                                         |

Lines each slice deletes:

- Slice 1, Frontend handle and in-process service host: deletes no line.
- Slice 2, Client preferences store (5): `handlers/sidebar_persist.rs`, `monitor/state.rs`, `run_palette_db.rs`, `loading/track.rs`, `handlers/mod.rs`.
  Status: every preference group now lives in `client-prefs.json` (sidebar,
  monitor and keymap earlier; palette usage, yank registers and panel state with
  the `palette`, `registers` and `panel` migration groups), and `thegn session
move` carries the sidebar entries between profiles' documents. Three of the
  five files left the ratchet. `run_palette_db.rs` and `loading/track.rs` stay:
  their matches are the palette's other database-backed pickers and the loading
  screen's environment read, never preferences, so they belong to slices 15 and 13. `panel_util.rs` (a `Command::new` for the editor launch) and `palette.rs`
  (workspace and folder rows) lost their preference database calls but stay
  pinned for those other reasons.
- Slice 3, Statusbar and masthead widgets (10): `hydrate_weather.rs`, `hydrate_calendar.rs`, `calendar_docs.rs`, `handlers/calendar.rs`, `fleet_read.rs`, `handlers/usage_alert.rs`, `metrics.rs`, `measure/disk.rs`, `measure/loc.rs`, `measure/mod.rs`.
  **Progress (lane F2, 2026-11-18):** `weather` and `metrics` are done end to end
  (topics `weather`, `metrics`; producers `daemon/view_weather.rs`,
  `daemon/view_metrics.rs`; consumer `view_feed.rs`), and `hydrate_weather.rs`
  and `metrics.rs` have left `test/api-bypass-ratchet.txt` (two of the ten).
  `calendar`, `usage`, `fleet` and `measure` remain: each needs a typed body in
  `thegn-proto` (the GUI cannot link `thegn-core` types) plus its producer moved
  under `daemon/`; `fleet_read.rs` also serves `thegn fleet` and the sandbox
  budget gate, and `usage_alert.rs` writes the notification inbox (slice 4).
- Slice 4, Notifications inbox (7): `notify.rs`, `attention_status.rs`, `handlers/attention.rs`, `launch_notice.rs`, `push_notify.rs`, `hydrate_feed.rs`, `automation_events.rs`.
- Slice 5, Sidebar and worktrees from the view stream (6): `sidebar.rs`, `worktree_snapshot.rs`, `worktree_discovery.rs`, `warmcache.rs`, `handlers/switch_cache.rs`, `hydrate_terminal.rs`.
- Slice 6, Panel: git (changes, documents, actions) (12): `panel/gitui.rs`, `gitmut.rs`, `handlers/panel_changes.rs`, `diff_watch.rs`, `git_watch.rs`, `bounded_git_probe.rs`, `git_handle.rs`, `panel_util.rs`, `blast_radius.rs`, `repo_index.rs`, `structural.rs`, `structural_diff.rs`.
- Slice 7, Panel: pull request and CI (5): `forge_handle.rs`, `ci_refresh.rs`, `ci_autofix.rs`, `pr_head_outcome.rs`, `actions.rs`.
- Slice 8, Panel: issues and work (5): `handlers/tracker.rs`, `hydrate_tracker.rs`, `repo_issues.rs`, `plugin_providers.rs`, `handlers/plugins.rs`.
- Slice 9, Panel: tasks, tests, log (2): `task.rs`, `run_test_cache.rs`.
- Slice 10, Merge queue and PR queue (20): `handlers/merge_queue.rs`, `integrate.rs`, `integrate_gate.rs`, `integrate_persistence.rs`, `integrate_rerere.rs`, `merge_cleanup.rs`, `merge_driver.rs`, `merge_driver_claim.rs`, `merge_lifecycle.rs`, `merge_notify.rs`, `merge_ops.rs`, `merge_remote.rs`, `merge_sweep.rs`, `integrate_candidates.rs`, `handlers/pr_queue.rs`, `pr_driver.rs`, `pr_agent_lease.rs`, `pr_authorship.rs`, `review_handoff_headless.rs`, `review_task_handoff.rs`.
- Slice 11, Files, preview, search, LSP (12): `preview_fetch.rs`, `preview_jobs.rs`, `preview_watch.rs`, `rasterize.rs`, `drawer_state.rs`, `handlers/paste_image.rs`, `search_apply.rs`, `search_everywhere.rs`, `search_worker.rs`, `fff_backend.rs`, `lsp.rs`, `skill_seed.rs`.
- Slice 12, System panel (24): `host_ui.rs`, `handlers/host.rs`, `handlers/host_heal.rs`, `host_flow.rs`, `host_provision.rs`, `env_ui.rs`, `env_wizard.rs`, `env_halt.rs`, `sandbox_profile_ui.rs`, `sandbox_start.rs`, `monitor.rs`, `monitor_action.rs`, `toolchain_ui.rs`, `mise_provider.rs`, `lifecycle.rs`, `hibernator.rs`, `provision_gate.rs`, `handlers/provision.rs`, `devcontainer_probe_cache.rs`, `devcontainer_provider.rs`, `handlers/repo_trust.rs`, `share.rs`, `forward.rs`, `revtunnel.rs`.
- Slice 13, Worktree and workspace actions (28): `wizard.rs`, `handlers/wizard.rs`, `handlers/creating.rs`, `git_worktree.rs`, `worktree_lifecycle.rs`, `hook_run.rs`, `parity.rs`, `ssh_seed.rs`, `canonical_history.rs`, `subsystem.rs`, `build_cache.rs`, `handlers/worktree_rename.rs`, `handlers/worktree_delete.rs`, `close_teardown.rs`, `agent_teardown.rs`, `handlers/sidebar_actions.rs`, `handlers/sidebar_folder.rs`, `handlers/sidebar_keys.rs`, `handlers/sidebar_reorder.rs`, `zone_ui.rs`, `workspace_picker.rs`, `workspace_create.rs`, `workspace_identity.rs`, `handlers/workspace_remove.rs`, `handlers/terminal.rs`, `terminal_wizard.rs`, `workspace_switch_prep.rs`, `handlers/startup.rs`.
- Slice 14, Pipeline, agents, automations (11): `pipeline_board/action.rs`, `pipeline_board/mod.rs`, `autopilot_driver.rs`, `agent.rs`, `agent_run.rs`, `agent_configs.rs`, `agent_ssh.rs`, `bridge_sup.rs`, `automation_runtime.rs`, `automation_executor.rs`, `placement_flow.rs`.
- Slice 15, Palette, onboarding, settings, themes, config (7): `palette.rs`, `run_pending_db.rs`, `onboarding.rs`, `handlers/onboarding.rs`, `theme_store.rs`, `config_startup.rs`, `chrome.rs`.
- Slice 16, Daemon-owned session model (2): `session.rs`, `handlers/worktree_launch.rs`.
- Slice 17, One pane path (6): `pane.rs`, `pane_pty.rs`, `panes.rs`, `pane_recovery.rs`, `pane_source.rs`, `pty_drain.rs`.
- Slice 18, Relocate provider and remote machinery (17): `provider_factory.rs`, `provider_git.rs`, `provider_workdir.rs`, `egress_admit.rs`, `fly_reaper.rs`, `vps_reaper.rs`, `managed_ssh_rotation.rs`, `managed_tool.rs`, `nix_signing.rs`, `nixcache.rs`, `iroh_home.rs`, `remote_poll.rs`, `remote_enqueue_auth.rs`, `reaper_policy.rs`, `autoscale.rs`, `model_proxy_daemon.rs`, `mcp_proxy/upstream.rs`.
- Slice 19, CLI onto the control API (three parts) (45): `cmd/agent.rs`, `cmd/agent_spawn.rs`, `cmd/automations.rs`, `cmd/autopilot.rs`, `cmd/ci.rs`, `cmd/config.rs`, `cmd/diff.rs`, `cmd/disk.rs`, `cmd/dispatch.rs`, `cmd/dispatch_commit.rs`, `cmd/dispatch_gate.rs`, `cmd/env.rs`, `cmd/forward.rs`, `cmd/host.rs`, `cmd/integrate.rs`, `cmd/issue.rs`, `cmd/issue_tracker.rs`, `cmd/kaneo.rs`, `cmd/land.rs`, `cmd/list.rs`, `cmd/map.rs`, `cmd/mcp.rs`, `cmd/merge.rs`, `cmd/notify.rs`, `cmd/open.rs`, `cmd/pair.rs`, `cmd/placement.rs`, `cmd/pr.rs`, `cmd/pr_queue.rs`, `cmd/project.rs`, `cmd/proxy.rs`, `cmd/repos.rs`, `cmd/sandbox.rs`, `cmd/sandbox_profile.rs`, `cmd/secret.rs`, `cmd/session.rs`, `cmd/session_move.rs`, `cmd/session_tmp_warn.rs`, `cmd/session_track.rs`, `cmd/share.rs`, `cmd/supervise.rs`, `cmd/wt.rs`, `cmd/wt_batch.rs`, `cmd/wt_prune.rs`, `cmd/zone.rs`.
- Slice 20, Retire the loop's data path (6): `run.rs`, `hydrate.rs`, `hydrate_refresh_ticker.rs`, `main.rs`, `db_task.rs`, `db_maintain.rs`.

Rules for every slice:

- A slice is done when its ratchet lines are gone and the zone renders
  identically from the stream (design.md, "Migration order"). A screenshot
  comparison through `muse` is the test for a zone that has a baseline.
- No slice may add a line to the ratchet. If a slice needs a new row, the row
  lands first (catalog row, route, `API_CALLS` entry, `coverage_problems` test,
  help page if there is an action), then the frontend moves.
- Each slice records `just bench` before and after when it touches the first
  frame, and runs `just bench-soak` when it adds a publisher.

## 9. Open questions, and what the ratchet does not see

Decisions the migration needs from the owner:

1. **Client preferences versus service configuration.** `config.toml` mixes
   both. A remote TUI needs the service's forges, hosts and sandbox policy and
   its own keymap, theme, locale and widths. Until the split is decided
   (`config` topic for service config, a local file for preferences), slices 2
   and 15 are blocked on where `[ui]`, `[theme]` and `[keymap]` live.
2. **Shares and forwards outliving the UI.** Moving `ShareSupervisor` into the
   service means a public ingress URL stays up after the user closes the TUI.
   That is probably what a user of a daemon wants, and it is also a change of
   exposure; it needs a decision and a visible indicator.
3. **Whose log.** The panel's Log section tails the process log. With a service
   there are two logs. Proposal: the section shows the service log through a
   `logs` topic and the client's own log stays a local file.
4. **Multi-user identity for user-level topics.** `weather`, `calendar`, `usage`
   and `work` are about a person, not a workspace. A daemon with several tokens
   needs a rule for whose calendar a token sees.
5. **`HostOnly` actions that are really remote-control.** Remaining `media-*`
   and `voice-*` in `action-routes.md`: seat-local (this document) or one
   `media.control` row.
6. **Admin-scoped writes from a GUI token**: `worktrees.sandbox_profile_set`,
   `environments.create`, `config.set`, `repo_trust.approve`. `action-routes.md`
   already flags the first as a policy question.

What the ratchet does **not** see (so it is a floor, not a proof):

- Reads through `std::fs` (`read_to_string`, `metadata`, `canonicalize`): config
  files, `.thegn.*` overlays, document previews, `hydrate_semantic.rs` reading
  source text. Too common in legitimate local code to pin by pattern.
- `thegn_core::config::Config::load` and friends in the compositor: the service
  configuration path. Not pinned; slice 15 owns it.
- System samplers (`monitor_sampler.rs`, `proc_worker.rs`, `thegn_metrics`
  leaf-crate calls): the local-versus-remote question in section 5.
- A call into an I/O engine by short name after a braced `use`, when the file
  names no other pattern symbol (the pattern lists the common seam identifiers
  bare to narrow this, but a new engine module would need adding).
- `tokio::spawn_blocking` closures that call something not in the pattern.
- Type-only dependence on service DTOs (`thegn_svc::git::DiffCount`,
  `thegn_core::db::MergeQueueRow` inside `PanelData`): not a bypass, but the
  GUI cannot link them, so they move to `thegn-proto` as the view bodies replace
  them.
- Code in other crates a frontend might use directly (`thegn-media`,
  `thegn-voice`, `thegn-plugin-ui`): all seat-local or pure today.
- Files whose only matches are inside `#[cfg(test)]` modules were excluded by
  name (13 files); a real bypass added there later would go unseen.

What I am least sure of: the per-feature difficulty ratings are judgement, made
from reading call sites and file headers, not from prototyping; the split of
`run.rs` and `hydrate.rs` lines across features is by enclosing function and is
approximate; the proposed row and topic ids are proposals that the slices should
confirm one at a time against `action-routes.md` and the view-stream
implementation that is landing alongside; and the exemption list is a
justified-by-rule set, not a proven-by-use set, so the first slices should
revisit it.

## Appendix A: every pinned file

Ordered by zone, then by matching lines. The ratchet itself
(`test/api-bypass-ratchet.txt`) is the authoritative list; this adds the zone
and the counts.

| File (under `crates/thegn-host/src/`) | Zone | Lines | By kind                                              | LOC    |
| ------------------------------------- | ---- | ----- | ---------------------------------------------------- | ------ |
| `run.rs`                              | Z01  | 135   | DB 45, git 55, forge 1, provider 26, process 2, fs 6 | 29,350 |
| `hydrate.rs`                          | Z01  | 89    | DB 31, git 47, forge 9, fs 2                         | 5,903  |
| `db_task.rs`                          | Z01  | 15    | DB 15                                                | 926    |
| `main.rs`                             | Z01  | 8     | DB 2, git 1, forge 1, provider 4                     | 1,705  |
| `db_maintain.rs`                      | Z01  | 6     | DB 6                                                 | 428    |
| `hydrate_terminal.rs`                 | Z01  | 3     | DB 3                                                 | 189    |
| `chrome.rs`                           | Z01  | 1     | DB 1                                                 | 2,973  |
| `hydrate_refresh_ticker.rs`           | Z01  | 1     | DB 1                                                 | 947    |
| `session.rs`                          | Z02  | 18    | DB 13, git 5                                         | 2,492  |
| `handlers/worktree_launch.rs`         | Z02  | 4     | DB 4                                                 | 1,302  |
| `loading/track.rs`                    | Z02  | 2     | DB 2                                                 | 693    |
| `handlers/mod.rs`                     | Z02  | 1     | DB 1                                                 | 90     |
| `workspace_create.rs`                 | Z03  | 26    | DB 7, git 3, process 15, fs 1                        | 3,740  |
| `worktree_discovery.rs`               | Z03  | 8     | DB 5, git 2, fs 1                                    | 581    |
| `handlers/startup.rs`                 | Z03  | 7     | DB 5, process 1, fs 1                                | 352    |
| `handlers/workspace_remove.rs`        | Z03  | 7     | DB 7                                                 | 924    |
| `workspace_picker.rs`                 | Z03  | 7     | DB 1, git 6                                          | 2,191  |
| `workspace_switch_prep.rs`            | Z03  | 6     | DB 5, git 1                                          | 974    |
| `handlers/sidebar_folder.rs`          | Z03  | 5     | DB 4, git 1                                          | 522    |
| `handlers/sidebar_actions.rs`         | Z03  | 4     | DB 4                                                 | 286    |
| `handlers/sidebar_persist.rs`         | Z03  | 4     | DB 4                                                 | 460    |
| `handlers/sidebar_reorder.rs`         | Z03  | 4     | DB 4                                                 | 1,999  |
| `handlers/terminal.rs`                | Z03  | 4     | DB 4                                                 | 443    |
| `sidebar.rs`                          | Z03  | 4     | git 4                                                | 5,941  |
| `worktree_snapshot.rs`                | Z03  | 3     | git 3                                                | 673    |
| `zone_ui.rs`                          | Z03  | 3     | DB 3                                                 | 461    |
| `handlers/sidebar_keys.rs`            | Z03  | 2     | git 2                                                | 2,079  |
| `handlers/switch_cache.rs`            | Z03  | 2     | DB 2                                                 | 417    |
| `terminal_wizard.rs`                  | Z03  | 2     | git 2                                                | 761    |
| `config_startup.rs`                   | Z03  | 1     | DB 1                                                 | 615    |
| `warmcache.rs`                        | Z03  | 1     | DB 1                                                 | 33     |
| `workspace_identity.rs`               | Z03  | 1     | git 1                                                | 44     |
| `worktree_lifecycle.rs`               | Z04  | 38    | DB 25, git 13                                        | 3,494  |
| `mise_provider.rs`                    | Z04  | 18    | DB 8, provider 4, process 6                          | 1,589  |
| `handlers/worktree_rename.rs`         | Z04  | 12    | DB 2, git 10                                         | 747    |
| `handlers/repo_trust.rs`              | Z04  | 9     | DB 9                                                 | 621    |
| `ssh_seed.rs`                         | Z04  | 9     | DB 2, process 7                                      | 526    |
| `parity.rs`                           | Z04  | 7     | DB 4, provider 2, process 1                          | 819    |
| `wizard.rs`                           | Z04  | 7     | DB 6, git 1                                          | 3,114  |
| `git_worktree.rs`                     | Z04  | 6     | DB 2, git 4                                          | 473    |
| `canonical_history.rs`                | Z04  | 5     | DB 5                                                 | 286    |
| `handlers/worktree_delete.rs`         | Z04  | 5     | DB 3, git 2                                          | 1,145  |
| `subsystem.rs`                        | Z04  | 5     | DB 5                                                 | 913    |
| `build_cache.rs`                      | Z04  | 3     | process 3                                            | 1,232  |
| `agent_teardown.rs`                   | Z04  | 2     | DB 2                                                 | 214    |
| `close_teardown.rs`                   | Z04  | 2     | DB 1, git 1                                          | 234    |
| `handlers/creating.rs`                | Z04  | 2     | git 2                                                | 1,328  |
| `handlers/wizard.rs`                  | Z04  | 1     | DB 1                                                 | 236    |
| `hook_run.rs`                         | Z04  | 1     | process 1                                            | 1,856  |
| `toolchain_ui.rs`                     | Z04  | 1     | DB 1                                                 | 17     |
| `actions.rs`                          | Z05  | 16    | DB 9, forge 6, process 1                             | 3,497  |
| `panel/gitui.rs`                      | Z05  | 13    | git 13                                               | 3,464  |
| `blast_radius.rs`                     | Z05  | 12    | DB 8, git 1, provider 3                              | 826    |
| `diff_watch.rs`                       | Z05  | 10    | fs 10                                                | 2,265  |
| `gitmut.rs`                           | Z05  | 9     | DB 6, git 2, provider 1                              | 1,855  |
| `panel_util.rs`                       | Z05  | 5     | DB 4, process 1                                      | 251    |
| `repo_index.rs`                       | Z05  | 5     | DB 5                                                 | 419    |
| `bounded_git_probe.rs`                | Z05  | 3     | process 3                                            | 253    |
| `git_handle.rs`                       | Z05  | 3     | git 3                                                | 36     |
| `git_watch.rs`                        | Z05  | 3     | fs 3                                                 | 975    |
| `handlers/panel_changes.rs`           | Z05  | 2     | git 2                                                | 778    |
| `structural_diff.rs`                  | Z05  | 2     | process 2                                            | 593    |
| `structural.rs`                       | Z05  | 1     | process 1                                            | 207    |
| `ci_refresh.rs`                       | Z06  | 18    | DB 5, git 1, forge 11, provider 1                    | 3,279  |
| `ci_autofix.rs`                       | Z06  | 13    | DB 8, git 4, forge 1                                 | 2,790  |
| `forge_handle.rs`                     | Z06  | 1     | forge 1                                              | 38     |
| `pr_head_outcome.rs`                  | Z06  | 1     | git 1                                                | 572    |
| `handlers/tracker.rs`                 | Z07  | 18    | DB 3, git 6, forge 9                                 | 728    |
| `hydrate_tracker.rs`                  | Z07  | 14    | DB 2, git 1, forge 10, provider 1                    | 1,156  |
| `handlers/plugins.rs`                 | Z07  | 3     | DB 2, forge 1                                        | 6,882  |
| `plugin_providers.rs`                 | Z07  | 2     | forge 2                                              | 250    |
| `repo_issues.rs`                      | Z07  | 2     | git 2                                                | 197    |
| `task.rs`                             | Z08  | 23    | process 21, fs 2                                     | 4,217  |
| `run_test_cache.rs`                   | Z08  | 2     | DB 2                                                 | 139    |
| `integrate.rs`                        | Z09  | 21    | DB 3, git 12, process 5, fs 1                        | 7,915  |
| `merge_remote.rs`                     | Z09  | 21    | git 20, process 1                                    | 2,323  |
| `merge_lifecycle.rs`                  | Z09  | 19    | DB 16, git 3                                         | 2,944  |
| `merge_ops.rs`                        | Z09  | 19    | DB 15, git 4                                         | 2,075  |
| `merge_driver.rs`                     | Z09  | 18    | DB 10, git 8                                         | 4,171  |
| `handlers/merge_queue.rs`             | Z09  | 15    | DB 15                                                | 2,648  |
| `integrate_rerere.rs`                 | Z09  | 10    | git 2, process 3, fs 5                               | 617    |
| `merge_driver_claim.rs`               | Z09  | 10    | DB 10                                                | 311    |
| `merge_sweep.rs`                      | Z09  | 10    | DB 7, git 3                                          | 3,176  |
| `integrate_persistence.rs`            | Z09  | 6     | DB 6                                                 | 702    |
| `integrate_gate.rs`                   | Z09  | 5     | git 2, process 2, fs 1                               | 1,587  |
| `merge_cleanup.rs`                    | Z09  | 5     | DB 3, process 2                                      | 1,319  |
| `merge_notify.rs`                     | Z09  | 3     | DB 3                                                 | 409    |
| `integrate_candidates.rs`             | Z09  | 1     | git 1                                                | 204    |
| `handlers/pr_queue.rs`                | Z10  | 10    | DB 6, forge 4                                        | 1,477  |
| `pr_agent_lease.rs`                   | Z10  | 10    | DB 9, git 1                                          | 883    |
| `pr_driver.rs`                        | Z10  | 10    | DB 7, git 2, forge 1                                 | 4,751  |
| `review_task_handoff.rs`              | Z10  | 9     | DB 7, git 1, forge 1                                 | 846    |
| `pr_authorship.rs`                    | Z10  | 5     | DB 5                                                 | 199    |
| `review_handoff_headless.rs`          | Z10  | 4     | DB 3, forge 1                                        | 183    |
| `autopilot_driver.rs`                 | Z11  | 27    | DB 8, git 12, forge 7                                | 1,662  |
| `agent.rs`                            | Z11  | 26    | DB 15, git 1, provider 9, process 1                  | 5,626  |
| `placement_flow.rs`                   | Z11  | 23    | DB 20, git 2, provider 1                             | 1,633  |
| `agent_configs.rs`                    | Z11  | 15    | DB 4, git 2, provider 8, fs 1                        | 2,545  |
| `agent_run.rs`                        | Z11  | 9     | DB 3, process 6                                      | 4,017  |
| `automation_runtime.rs`               | Z11  | 7     | DB 7                                                 | 942    |
| `automation_events.rs`                | Z11  | 6     | DB 6                                                 | 377    |
| `agent_ssh.rs`                        | Z11  | 4     | DB 3, process 1                                      | 402    |
| `pipeline_board/action.rs`            | Z11  | 4     | DB 4                                                 | 281    |
| `automation_executor.rs`              | Z11  | 3     | DB 3                                                 | 223    |
| `bridge_sup.rs`                       | Z11  | 3     | DB 1, provider 1, process 1                          | 1,409  |
| `pipeline_board/mod.rs`               | Z11  | 1     | DB 1                                                 | 601    |
| `lsp.rs`                              | Z12  | 13    | provider 13                                          | 4,735  |
| `preview_fetch.rs`                    | Z12  | 6     | net 6                                                | 399    |
| `preview_jobs.rs`                     | Z12  | 4     | process 4                                            | 823    |
| `rasterize.rs`                        | Z12  | 4     | process 3, fs 1                                      | 2,327  |
| `skill_seed.rs`                       | Z12  | 4     | DB 1, git 1, fs 2                                    | 1,504  |
| `search_everywhere.rs`                | Z12  | 2     | DB 1, provider 1                                     | 2,039  |
| `search_worker.rs`                    | Z12  | 2     | fs 2                                                 | 338    |
| `drawer_state.rs`                     | Z12  | 1     | fs 1                                                 | 1,794  |
| `fff_backend.rs`                      | Z12  | 1     | fs 1                                                 | 741    |
| `handlers/paste_image.rs`             | Z12  | 1     | fs 1                                                 | 650    |
| `preview_watch.rs`                    | Z12  | 1     | net 1                                                | 201    |
| `search_apply.rs`                     | Z12  | 1     | fs 1                                                 | 392    |
| `hibernator.rs`                       | Z13  | 16    | DB 10, git 1, provider 5                             | 1,689  |
| `provision_gate.rs`                   | Z13  | 16    | DB 13, git 3                                         | 1,797  |
| `host_flow.rs`                        | Z13  | 15    | DB 13, git 1, provider 1                             | 1,795  |
| `lifecycle.rs`                        | Z13  | 14    | DB 10, git 3, provider 1                             | 1,891  |
| `revtunnel.rs`                        | Z13  | 6     | provider 6                                           | 517    |
| `handlers/host.rs`                    | Z13  | 5     | DB 5                                                 | 763    |
| `host_provision.rs`                   | Z13  | 5     | DB 1, git 1, provider 1, fs 2                        | 2,189  |
| `env_halt.rs`                         | Z13  | 4     | DB 3, provider 1                                     | 431    |
| `env_ui.rs`                           | Z13  | 4     | DB 2, provider 1, cfg 1                              | 851    |
| `host_ui.rs`                          | Z13  | 4     | DB 3, provider 1                                     | 684    |
| `monitor_action.rs`                   | Z13  | 4     | process 4                                            | 265    |
| `sandbox_profile_ui.rs`               | Z13  | 3     | DB 3                                                 | 391    |
| `devcontainer_provider.rs`            | Z13  | 2     | process 2                                            | 1,919  |
| `handlers/provision.rs`               | Z13  | 2     | DB 2                                                 | 2,432  |
| `monitor.rs`                          | Z13  | 2     | DB 1, git 1                                          | 1,869  |
| `monitor/state.rs`                    | Z13  | 2     | DB 2                                                 | 448    |
| `devcontainer_probe_cache.rs`         | Z13  | 1     | process 1                                            | 356    |
| `env_wizard.rs`                       | Z13  | 1     | secret 1                                             | 504    |
| `forward.rs`                          | Z13  | 1     | process 1                                            | 726    |
| `handlers/host_heal.rs`               | Z13  | 1     | provider 1                                           | 293    |
| `sandbox_start.rs`                    | Z13  | 1     | process 1                                            | 248    |
| `share.rs`                            | Z13  | 1     | DB 1                                                 | 2,607  |
| `hydrate_calendar.rs`                 | Z14  | 22    | DB 16, forge 6                                       | 1,563  |
| `measure/disk.rs`                     | Z14  | 16    | DB 7, git 1, fs 8                                    | 1,893  |
| `handlers/calendar.rs`                | Z14  | 6     | DB 6                                                 | 478    |
| `hydrate_weather.rs`                  | Z14  | 5     | DB 4, forge 1                                        | 282    |
| `measure/loc.rs`                      | Z14  | 4     | DB 4                                                 | 356    |
| `measure/mod.rs`                      | Z14  | 4     | DB 4                                                 | 430    |
| `hydrate_feed.rs`                     | Z14  | 3     | DB 3                                                 | 393    |
| `fleet_read.rs`                       | Z14  | 2     | DB 1, provider 1                                     | 426    |
| `handlers/usage_alert.rs`             | Z14  | 2     | DB 2                                                 | 541    |
| `metrics.rs`                          | Z14  | 2     | net 2                                                | 539    |
| `calendar_docs.rs`                    | Z14  | 1     | forge 1                                              | 452    |
| `run_pending_db.rs`                   | Z15  | 18    | DB 18                                                | 1,240  |
| `handlers/onboarding.rs`              | Z15  | 9     | DB 3, forge 1, cfg 5                                 | 511    |
| `palette.rs`                          | Z15  | 7     | DB 6, fs 1                                           | 1,973  |
| `theme_store.rs`                      | Z15  | 5     | fs 3, cfg 2                                          | 2,049  |
| `run_palette_db.rs`                   | Z15  | 2     | DB 2                                                 | 310    |
| `onboarding.rs`                       | Z15  | 1     | secret 1                                             | 1,850  |
| `attention_status.rs`                 | Z16  | 8     | DB 7, forge 1                                        | 1,694  |
| `notify.rs`                           | Z16  | 4     | DB 4                                                 | 1,037  |
| `push_notify.rs`                      | Z16  | 4     | forge 4                                              | 250    |
| `handlers/attention.rs`               | Z16  | 3     | DB 2, git 1                                          | 787    |
| `launch_notice.rs`                    | Z16  | 1     | DB 1                                                 | 260    |
| `pty_drain.rs`                        | Z17  | 7     | DB 6, git 1                                          | 2,793  |
| `pane_pty.rs`                         | Z17  | 5     | process 5                                            | 1,225  |
| `panes.rs`                            | Z17  | 5     | DB 1, provider 4                                     | 2,926  |
| `pane.rs`                             | Z17  | 4     | provider 3, process 1                                | 3,100  |
| `pane_recovery.rs`                    | Z17  | 1     | provider 1                                           | 345    |
| `pane_source.rs`                      | Z17  | 1     | provider 1                                           | 122    |
| `managed_tool.rs`                     | Z18  | 41    | process 33, fs 6, net 2                              | 3,521  |
| `provider_factory.rs`                 | Z18  | 23    | DB 2, git 3, provider 18                             | 939    |
| `autoscale.rs`                        | Z18  | 18    | DB 7, provider 11                                    | 980    |
| `remote_enqueue_auth.rs`              | Z18  | 18    | DB 5, provider 1, process 12                         | 1,870  |
| `remote_poll.rs`                      | Z18  | 8     | DB 2, git 5, fs 1                                    | 1,309  |
| `egress_admit.rs`                     | Z18  | 5     | provider 5                                           | 535    |
| `model_proxy_daemon.rs`               | Z18  | 5     | DB 2, process 1, fs 1, net 1                         | 2,023  |
| `iroh_home.rs`                        | Z18  | 4     | DB 2, provider 2                                     | 179    |
| `vps_reaper.rs`                       | Z18  | 4     | DB 2, provider 2                                     | 856    |
| `managed_ssh_rotation.rs`             | Z18  | 3     | provider 2, process 1                                | 2,460  |
| `nixcache.rs`                         | Z18  | 3     | process 2, fs 1                                      | 539    |
| `provider_git.rs`                     | Z18  | 3     | DB 1, git 1, provider 1                              | 1,409  |
| `nix_signing.rs`                      | Z18  | 2     | process 2                                            | 812    |
| `fly_reaper.rs`                       | Z18  | 1     | provider 1                                           | 488    |
| `mcp_proxy/upstream.rs`               | Z18  | 1     | process 1                                            | 282    |
| `provider_workdir.rs`                 | Z18  | 1     | provider 1                                           | 491    |
| `reaper_policy.rs`                    | Z18  | 1     | DB 1                                                 | 459    |
| `cmd/dispatch.rs`                     | Z19  | 51    | DB 44, git 7                                         | 7,442  |
| `cmd/wt.rs`                           | Z19  | 39    | DB 17, git 21, forge 1                               | 2,828  |
| `cmd/env.rs`                          | Z19  | 21    | DB 9, provider 9, process 1, cfg 2                   | 2,584  |
| `cmd/supervise.rs`                    | Z19  | 17    | DB 12, git 5                                         | 1,440  |
| `cmd/ci.rs`                           | Z19  | 15    | DB 5, forge 10                                       | 1,002  |
| `cmd/merge.rs`                        | Z19  | 15    | DB 15                                                | 2,362  |
| `cmd/host.rs`                         | Z19  | 12    | DB 11, provider 1                                    | 854    |
| `cmd/pr_queue.rs`                     | Z19  | 12    | DB 9, forge 3                                        | 993    |
| `cmd/dispatch_gate.rs`                | Z19  | 11    | DB 7, git 4                                          | 1,446  |
| `cmd/kaneo.rs`                        | Z19  | 10    | DB 5, forge 5                                        | 503    |
| `cmd/session.rs`                      | Z19  | 10    | DB 10                                                | 3,684  |
| `cmd/integrate.rs`                    | Z19  | 9     | DB 4, git 5                                          | 663    |
| `cmd/share.rs`                        | Z19  | 9     | DB 4, provider 5                                     | 1,353  |
| `cmd/session_move.rs`                 | Z19  | 8     | DB 8                                                 | 1,555  |
| `cmd/session_track.rs`                | Z19  | 8     | DB 8                                                 | 608    |
| `cmd/agent_spawn.rs`                  | Z19  | 7     | DB 6, git 1                                          | 1,217  |
| `cmd/config.rs`                       | Z19  | 7     | DB 2, git 2, process 1, cfg 2                        | 1,314  |
| `cmd/sandbox.rs`                      | Z19  | 7     | DB 2, provider 5                                     | 395    |
| `cmd/secret.rs`                       | Z19  | 7     | cfg 7                                                | 629    |
| `cmd/land.rs`                         | Z19  | 6     | DB 6                                                 | 699    |
| `cmd/pr.rs`                           | Z19  | 6     | DB 3, git 1, forge 2                                 | 1,154  |
| `cmd/repos.rs`                        | Z19  | 6     | DB 6                                                 | 594    |
| `cmd/placement.rs`                    | Z19  | 5     | DB 5                                                 | 365    |
| `cmd/sandbox_profile.rs`              | Z19  | 5     | DB 5                                                 | 314    |
| `cmd/forward.rs`                      | Z19  | 4     | DB 4                                                 | 125    |
| `cmd/issue.rs`                        | Z19  | 4     | forge 4                                              | 605    |
| `cmd/mcp.rs`                          | Z19  | 4     | DB 4                                                 | 1,668  |
| `cmd/open.rs`                         | Z19  | 4     | DB 4                                                 | 165    |
| `cmd/disk.rs`                         | Z19  | 3     | DB 3                                                 | 192    |
| `cmd/dispatch_commit.rs`              | Z19  | 3     | DB 2, git 1                                          | 318    |
| `cmd/list.rs`                         | Z19  | 3     | DB 2, git 1                                          | 299    |
| `cmd/project.rs`                      | Z19  | 3     | DB 3                                                 | 127    |
| `cmd/wt_batch.rs`                     | Z19  | 3     | git 3                                                | 562    |
| `cmd/zone.rs`                         | Z19  | 3     | DB 3                                                 | 101    |
| `cmd/autopilot.rs`                    | Z19  | 2     | DB 1, git 1                                          | 89     |
| `cmd/diff.rs`                         | Z19  | 2     | git 2                                                | 416    |
| `cmd/pair.rs`                         | Z19  | 2     | DB 2                                                 | 198    |
| `cmd/proxy.rs`                        | Z19  | 2     | DB 2                                                 | 206    |
| `cmd/session_tmp_warn.rs`             | Z19  | 2     | DB 2                                                 | 68     |
| `cmd/wt_prune.rs`                     | Z19  | 2     | git 2                                                | 567    |
| `cmd/agent.rs`                        | Z19  | 1     | DB 1                                                 | 300    |
| `cmd/automations.rs`                  | Z19  | 1     | DB 1                                                 | 296    |
| `cmd/issue_tracker.rs`                | Z19  | 1     | forge 1                                              | 662    |
| `cmd/map.rs`                          | Z19  | 1     | DB 1                                                 | 63     |
| `cmd/notify.rs`                       | Z19  | 1     | DB 1                                                 | 123    |

## Appendix B: the CLI verbs

| Verb file (`cmd/`)    | Class                                | Lines | By kind                            | Catalog rows that exist                                           | Gap                                                             |
| --------------------- | ------------------------------------ | ----- | ---------------------------------- | ----------------------------------------------------------------- | --------------------------------------------------------------- |
| `agent.rs`            | bypass, row exists                   | 1     | DB 1                               | `agent.list`, `agent.sessions`                                    | -                                                               |
| `agent_spawn.rs`      | client for some verbs, DB for others | 7     | DB 6, git 1                        | `sessions.open`, `worktrees.create`, `dispatches.put`             | the run-to-completion wait                                      |
| `automations.rs`      | client for some verbs, DB for others | 1     | DB 1                               | `automations.list`, `automations.test`                            | -                                                               |
| `autopilot.rs`        | bypass, row exists                   | 2     | DB 1, git 1                        | `autopilot.status`                                                | -                                                               |
| `ci.rs`               | bypass, row exists                   | 15    | DB 5, forge 10                     | `ci.runs`, `ci.logs`                                              | `ci.rerun`, `ci.cancel`                                         |
| `config.rs`           | host-local by nature, decide         | 7     | DB 2, git 2, process 1, cfg 2      | none                                                              | `config.get`, `config.set`, or exempt as a host-local file edit |
| `diff.rs`             | bypass, no row yet                   | 2     | git 2                              | none                                                              | `git.diff`                                                      |
| `disk.rs`             | bypass, no row yet                   | 3     | DB 3                               | none                                                              | `measure` topic, `disk.reclaim`                                 |
| `dispatch.rs`         | client for some verbs, DB for others | 51    | DB 44, git 7                       | `dispatches.{list,put,set_status,verify,wait,report,note,status}` | the remaining verbs (7,442 lines)                               |
| `dispatch_commit.rs`  | bypass, no row yet                   | 3     | DB 2, git 1                        | none                                                              | `dispatches.commit`                                             |
| `dispatch_gate.rs`    | bypass, no row yet                   | 11    | DB 7, git 4                        | none                                                              | `dispatches.gate` (Lead-only attestation)                       |
| `env.rs`              | bypass, no row yet                   | 21    | DB 9, provider 9, process 1, cfg 2 | none                                                              | `environments.*`                                                |
| `forward.rs`          | bypass, no row yet                   | 4     | DB 4                               | none                                                              | `forwards.*`                                                    |
| `host.rs`             | bypass, no row yet                   | 12    | DB 11, provider 1                  | `host.discover`                                                   | `hosts.*`                                                       |
| `integrate.rs`        | bypass, no row yet                   | 9     | DB 4, git 5                        | `merge.list`                                                      | `merge.integrate`                                               |
| `issue.rs`            | bypass, row exists                   | 4     | forge 4                            | `issues.*`                                                        | -                                                               |
| `issue_tracker.rs`    | bypass, row exists                   | 1     | forge 1                            | `issues.get`, `issues.update`, `issues.comment`                   | exact-account routing                                           |
| `kaneo.rs`            | bypass, row exists                   | 10    | DB 5, forge 5                      | `issues.*`                                                        | Kaneo-only verbs                                                |
| `land.rs`             | bypass, no row yet                   | 6     | DB 6                               | `merge.*`                                                         | `merge.land`                                                    |
| `list.rs`             | bypass, row exists                   | 3     | DB 2, git 1                        | `worktrees.list`                                                  | a richer row                                                    |
| `map.rs`              | bypass, row exists                   | 1     | DB 1                               | `semantic.map`                                                    | -                                                               |
| `mcp.rs`              | host-local by nature, decide         | 4     | DB 4                               | `mcp_proxy.status`, `mcp_proxy.reload`                            | server declarations are config: `config.set` or exempt          |
| `merge.rs`            | client for some verbs, DB for others | 15    | DB 15                              | `merge.list`, `merge.add`, `merge.clear`                          | `merge.drain`, `merge.sweep`, `merge.claims`                    |
| `notify.rs`           | bypass, row exists                   | 1     | DB 1                               | `notify.push`                                                     | `notify.mark_read` for the read side                            |
| `open.rs`             | bypass, row exists                   | 4     | DB 4                               | `worktrees.open`                                                  | -                                                               |
| `pair.rs`             | bypass, row exists                   | 2     | DB 2                               | `pairings.*`                                                      | -                                                               |
| `placement.rs`        | bypass, no row yet                   | 5     | DB 5                               | none                                                              | `placement.*`                                                   |
| `pr.rs`               | bypass, row exists                   | 6     | DB 3, git 1, forge 2               | `pr.status`                                                       | `pr.merge`, `pr.create`, `pr.comment`                           |
| `pr_queue.rs`         | bypass, no row yet                   | 12    | DB 9, forge 3                      | none                                                              | `pr_queue.*`                                                    |
| `project.rs`          | bypass, row exists                   | 3     | DB 3                               | `program.*`                                                       | -                                                               |
| `proxy.rs`            | bypass, row exists                   | 2     | DB 2                               | `model_proxy.*`                                                   | -                                                               |
| `repos.rs`            | bypass, row exists                   | 6     | DB 6                               | `project.*`                                                       | `workspaces.*`                                                  |
| `sandbox.rs`          | bypass, row exists                   | 7     | DB 2, provider 5                   | `containers.*`                                                    | -                                                               |
| `sandbox_profile.rs`  | bypass, row exists                   | 5     | DB 5                               | `worktrees.sandbox_profile`, `worktrees.sandbox_profile_set`      | -                                                               |
| `secret.rs`           | bypass, row exists                   | 7     | cfg 7                              | `secret.*` (set, rm, list, migrate, audit, ssh.rotate)            | the call goes to the host holding the credentials               |
| `session.rs`          | client for some verbs, DB for others | 10    | DB 10                              | `sessions.*`                                                      | the DB-only verbs (3,684 lines)                                 |
| `session_move.rs`     | client for some verbs, DB for others | 8     | DB 8                               | `sessions.migrate`                                                | -                                                               |
| `session_tmp_warn.rs` | bypass, row exists                   | 2     | DB 2                               | `sessions.open`                                                   | a helper that reads the roster                                  |
| `session_track.rs`    | client for some verbs, DB for others | 8     | DB 8                               | `dispatches.*`                                                    | roster tracking for plain opens                                 |
| `share.rs`            | bypass, no row yet                   | 9     | DB 4, provider 5                   | none                                                              | `shares.*`                                                      |
| `supervise.rs`        | bypass, no row yet                   | 17    | DB 12, git 5                       | `dispatches.*`                                                    | `supervise.*`                                                   |
| `wt.rs`               | client for some verbs, DB for others | 39    | DB 17, git 21, forge 1             | `worktrees.list`, `worktrees.create`, `worktrees.open`            | `worktrees.remove`, `worktrees.rename`, `worktrees.path`        |
| `wt_batch.rs`         | bypass, no row yet                   | 3     | git 3                              | `worktrees.create`                                                | the batch form                                                  |
| `wt_prune.rs`         | bypass, no row yet                   | 2     | git 2                              | none                                                              | `worktrees.prune`                                               |
| `zone.rs`             | bypass, no row yet                   | 3     | DB 3                               | none                                                              | `zones.*`                                                       |

Verb files that are not pinned: control clients and thin tools (`api.rs`,
`attach.rs`, `events.rs`, `session_fork.rs`), pure helpers and formatting
(`integrate_order.rs`, `session_brief.rs`, `target.rs`, `keys.rs`, `logs.rs`,
`theme.rs`, `skills.rs`, `search.rs`, `fleet.rs`, `bundle.rs`), and the exempt
host-only tools listed in section 2. `search.rs` and `fleet.rs` are bypasses the
pattern does not see (they call the search engine and the fleet read by module
name) and belong to slices 11 and 3.

## Appendix C: method

- Boundary and exemptions: `justfile` variables `api_bypass_pat` and
  `api_bypass_paths`; the header of `test/api-bypass-ratchet.txt`.
- Seeding: `RATCHET_UPDATE=1 bash test/ratchet.sh api-bypass '<pattern>'
<pathspecs>`, then the header restored; the check is `bash test/ratchet.sh
api-bypass ...` without the flag, which reports `clean (230 pinned)`.
- Zone assignment and per-kind line counts: a script over the pinned files that
  drops comment-only lines and `#[cfg(test)] mod` blocks and counts one line once
  per kind. Zone and slice membership were checked so every pinned file is in
  exactly one slice.
- Catalog coverage: the 100 rows of `thegn_proto::capability::CATALOG`, the
  `ControlApi` trait methods in `crates/thegn-svc/src/control/mod.rs`, and the
  view bodies in `crates/thegn-proto/src/view.rs` as they stood in this tree.
- Producers: `docs/audits/worker-inventory-2026-11.md`.
