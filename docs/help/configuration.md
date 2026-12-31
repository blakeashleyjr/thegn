---
id: configuration
title: Configuration
order: 30
actions: [mode-normal, mode-vim-normal, mode-vim-insert, mode-emacs]
---

# Configuration

Behavior lives in `~/.config/thegn/config.toml`. Trusted layers, low to high:
built-in defaults < the config file < the active profile's
`profiles/<name>/config.toml` < `THEGN_*` value overlays < `--set` values or
TOML fragments. The trusted files are TOML; `--config` changes the main file's
path but not its parser. A repo-root `.thegn.toml`, `.thegn.yaml`,
`.thegn.yml`, or `.thegn.json` is a separate untrusted overlay for
`[sandbox]` (trust-clamped), `[keybinds]`, `[notifications]`, `[issues]`, the
`env` selector, and metrics detection/refusal data. TOML, YAML, YML, and JSON
are accepted individually. If multiple candidates exist, thegn refuses to load
any of them and names the conflicting paths. Repo overlays are limited to
4 MiB; an oversized candidate is reported unreadable and is not loaded.

For completion and validation in a TOML editor (Taplo, Even Better TOML), put
this in the comment block at the top of your config file; the starter and
example files already have it:

```toml
#:schema https://raw.githubusercontent.com/blakeashleyjr/thegn/main/docs/api/config-v1.json
```

It describes the current development version. For the schema of the build you
run, save `thegn config schema` to a file and name that file's path instead.
The editor compares choice values exactly, so write them as listed: thegn also
accepts other letter case and surrounding spaces (`" OFF "`), which the editor
marks as an error. `thegn config validate` has the final say.

Stable includes placement, SSH/mosh remote worktrees, Sprites, Vercel Sandbox,
plugin app tabs, issue trackers, and opt-in voice. Admission preserves
Kubernetes and provider environments plus the configured host pool. When Iroh
is compiled in, direct-Iroh commands share the stable `Remote` channel gate.
Individual surfaces may still restrict access; for example, `thegn fleet`
filters stable inventory to Sprites and Vercel. The Lead agent remains
experimental except when in-app setup writes `[lead] preview = true`, which
config resolution preserves. The new sandbox backends and related confinement,
egress, plugin, preset, and escalation features are experimental.
`thegn doctor` reports feature channel status.

The repo `[issues]` overlay is restrict-only. A repo may narrow an unpinned
global scope, including choosing the default destination for user-initiated
creates, but never widen it: `providers` is intersected with the globally
enabled set, and a Linear team, Jira project, or Kaneo workspace/project pinned
in your own config is a ceiling the repo can only restate. Refused values are
ignored and logged once per repo. `linear.workspace_slug` is not a scope: it
only affects issue URLs.

CI autofix is only permitted in trusted user configuration:
`[project.<slug>.ci] mode = "suggest"` or `"auto"`; a repo-authored file
cannot enable it.

`[worktree] auto_suspend_secs` sets the idle time before automatic worktree
suspension. It defaults to `300` seconds; set it to `0` to disable.

See [[notifications]] for the inbox, notification routes, and sound settings.

`[project.<slug>]` in your own config refines settings for one repo —
including `[project.<slug>.merge_queue]` and
`[project.<slug>.pr_queue]`, which is where a repo whose gate,
integration branch, or review rules differ from your defaults belongs. `thegn
config explain <key>`, run inside the repo, names the layer that won.
`thegn info` shows the per-workspace and per-worktree answer, including the
backend that would launch.
The `<slug>` must be the normalized repo directory name (`My_Repo` →
`my-repo`). A differently spelled key, or two keys that normalize to the same
slug, fails `thegn config validate` and the block is refused rather than
guessed: none of it applies, that repo's queues, CI autofix and autopilot are
held off, `thegn land`/`integrate` refuse, and `config explain` and
`thegn repo trust` print why.

When two checkouts share a directory name, give each its own block with
`repo_path = "<absolute path>"` (`~` is allowed). A bound block is chosen by
path and never applies to another checkout; that checkout's trusted settings
are refused with the bound path named. Two blocks may not bind the same path.
Use the same path spelling that thegn shows for the repo. A `repo_path` that
reaches the checkout through a symlink is resolved during host config capture,
so reload the config if the link's target changes. A basename-only
legacy block is preserved but refused for root-scoped policy until it has an
explicit path binding; keybind and editor presentation settings may still use
the legacy key.
Workspace keybinds and the workspace editor setting are not applied from a
bound block.
Repositories with a non-UTF-8 directory name do not select a legacy slug
overlay; lossy path conversion could alias an unrelated trusted block. Canonical
repository identity binding is still pending, so `repo_path` cannot represent
every non-UTF-8 path. A registered repository path containing the Unicode
replacement character is also refused because it may be a lossy rendering of
different filesystem bytes.

`[env.<n>.provider] model_credentials` takes `none` or `upload` on Vercel and
Sprites; `proxy` and `inject` are refused on every provider. On Vercel it
defaults to `none`. On Sprites, leaving it unset asks once per project whether
to forward; set `none` to withhold without asking or `upload` to forward without
asking. Every other provider accepts only `none`: setting it withholds host
model API keys and agent login uploads, even when `[sandbox.home] agents` lists
agents. Leaving it unset there still allows both. See [[environments]] and [[vercel-sandbox]].

The canonical root for repositories is `projects_dir`; the former
`workspaces_dir` spelling remains accepted for three stable releases. The
same compatibility window applies to `[workspace.<slug>]`,
`confirm_delete_workspace`, `sidebar_workspace_sort`, and
`THEGN_WORKSPACES_DIR`; their replacements are `[project.<slug>]`,
`confirm_delete_project`, `sidebar_project_sort`, and
`THEGN_PROJECTS_DIR`. When both spellings are present, the canonical value
wins and validation reports both exact keys. Legacy values are accepted and
warned about, but canonical writes and generated references emit only the
project spellings. Tracker-owned `workspace_id`, `workspace_slug`, and
`project_id` keys are unrelated and remain unchanged.

The former `[workflow]` and `[workflows.<name>]` tables were removed: nothing
ran them. A config that still has them loads with one warning and both tables
ignored; delete them, and use `[[pipeline.stages]]` (see [[lead]]) for the
agent-stage chart.

The file is watched, and every key has a reload class. Most display
settings apply live: the sidebar, theme, bars, weather, calendar, panel,
keys, voice and LSP. Notification routing and push sinks, `[[plugins]]`
and `[media]` and `[metrics]` (targets restart on save) apply live too, and `[monitor]` `window_ladder`, `default_window`, `default_style` and `default_scale` take effect at the next monitor open. Refresh cadences also apply live: the clock
and date formats, `ci.poll_interval_secs`, `pr_queue.enabled` and its poll
interval, `git.auto_fetch` and its interval, `disk.scan_interval_secs`,
`loc.enabled`, `loc.scan_interval_secs` and `watch.pr_interval_secs` (the
PR refresh cadence, floored at 5 seconds; the rest of `[watch]` still needs
a restart). The status line lists them as "refresh cadences". `[metrics]`
applies live: saving restarts the metrics collector from the new targets, and
removing every target clears the metrics rows. The monitor's
`window_ladder`, `default_window`, `default_style` and `default_scale` apply
to the next monitor open. A style, scale or window you chose in the monitor
is kept; tabs still on the old default follow the new one, and an open
monitor keeps its state. `monitor.processes` applies live; the other
`[monitor]` keys need a restart. Some keys are read afresh each time they are used,
such as `[sandbox]`, `[env.*]`, `[project.*]`, the rest of `[git]` and the
queues, so the next worktree, launch or queue run picks them up. Daemon launches pick up `[env.*]` and
env-selection edits without a restart; `[host.*]`, `[sandbox.profiles.*]` and
the other `[sandbox]` and `[daemon]` keys still need one. A few are
read only at launch, such as `[daemon]`, `[serve]`, `[mcp]` and `[network]`,
and need a restart. After a save, the status line says what changed, for
example
`Config reloaded · live: sidebar, weather · restart required: daemon.enabled`.
A reload runs only the parts whose keys changed, so editing the theme no
longer restarts your plugins. Plugins restart when `[[plugins]]` changes,
or when a key read afresh on use changes, because plugin actions read the
config. `thegn config set` prints the same class for the key it wrote. Where
thegn cannot tell whether a running instance re-reads a key, it says restart.

## Highlights

- `[sidebar] inactive_workspaces = "main"` shows only each inactive
  workspace's `home` row. The default, `"all"`, keeps the full tree visible.
  `THEGN_SIDEBAR_INACTIVE_WORKSPACES` overrides the setting.
  This applies to the grouped workspace tree; flat layout has no workspace
  headers to fold.

Keyring operations have a bounded wait. If an operation times out after
starting, the broker reports an unknown outcome; presence checks do not cache
that result as absent. Mutations sharing one configured secrets directory are
refused until the earlier operation finishes. Separate `THEGN_CONFIG_DIR`
values do not yet share this lock.

- `[theme]` — `accent` recolors every surface; presets cycle with
  `Ctrl-Alt-t`; color/glyph fidelity degrade automatically per terminal.
- `[keybinds]` (+ `[keybinds.vim_normal]`, `[keybinds.emacs]`) — rebind
  anything; the [[keybindings]] page always shows the _effective_ result.
- **Keymap modes**: Normal (default), VimNormal (with a `Space` leader
  layer, plus a vim-insert passthrough mode), and Emacs. Switch live with
  `Ctrl-Alt-n` / `Ctrl-Alt-v` / `Ctrl-Alt-e`. The native GUI announces the
  active mode, and Escape cancels a pending mode sequence; `keymap_preset =
"vscode"|"jetbrains"` overlays familiar IDE chords.
- `[[actions]]` — custom shell or composite actions, surfaced in the
  [[command-palette]] and bindable.
- `[[agents]]` / `[[tools]]` — the `Alt-w` "what to run" picker entries, and
  the cast a pipeline names. Each entry carries its `command`, and optionally
  its `harness`, `model`, `env` overlay and headless `permissions` — see
  **Agents, models and accounts** below.
- `[pipeline].exec_env` — the default named `[env.<name>]` for pipeline lane
  worktrees; a stage can override it with `[[pipeline.stages]].exec_env`.
- `[[pipeline.stages]]` — the org chart a `/pipeline` Lead reads (stage,
  agent, prompt, concurrency, execution environment, `next`), with per-stage
  `model` / `env` / `permissions` overrides. Structure only: thegn validates
  and displays it, the Lead executes it. See [[system-monitor]] for the board.
- `[skills]` — embedded and user-authored prose recipes seeded into each
  configured harness's native project directory. See [[skills]].
- `[hooks]` — host-side commands at worktree and session boundaries. Entries
  accumulate across global, workspace, and trusted repo-local configuration;
  see **Worktree lifecycle hooks** below.
- `[editor]` — how editor/IDE handoff opens worktrees and files. `provider`
  selects `auto`, `vscode`, `cursor`, `zed`, `jetbrains`, `nvim_remote`, or
  `emacs`; `THEGN_EDITOR_PROVIDER` overrides the global choice for one run.
  `auto` uses `[[tools]] editor`, then `$VISUAL`/`$EDITOR`, then `vi`.
  A non-empty trusted `command` template (`{path}`, `{line}`, `{col}`) remains
  highest priority. `open_in = "auto"|"pane"|"external"` decides center tab
  vs detached window.
- `[workspace.<slug>] editor = "cursor"` selects a logical provider for one
  workspace and inherits `[editor] provider` when omitted. It is accepted only
  in the trusted user config, never from a repo-local `.thegn.*` overlay.
- `[lsp]` + `[[lsp.servers]]` — the language-server **registry**. The six
  built-ins (rust/typescript/tsx/javascript/python/go) are pre-registered;
  any other `lang` key with its `extensions` registers an arbitrary server
  (`zls`, `clangd`, an in-house DSL server). `command = ""` disables a
  language; `thegn doctor` lists every server and whether its command
  resolves. Servers named in a repo-local `.thegn.*` are ignored (a
  language-server command is untrusted) — declare them in your user config.
  A config reload restarts only servers whose registry entry changed; turning
  LSP off retires every server, while unchanged servers stay running. A changed
  server is not held back by an earlier unavailable or backoff result.
  Local servers start with a filtered environment that omits credentials and
  Git or loader injection settings. thegn resolves and rechecks each executable's
  canonical path, ownership, mode, size, modification time, and SHA-256 digest
  immediately before launch.
  If `[sandbox.limits]` sets a CPU or memory cap (`cpu_total` / `memory_total`)
  but a local scope cannot join the systemd slice, language servers still start
  outside the slice in best-effort mode. thegn logs one warning per run that
  aggregate containment could not be applied. To refuse such a launch, set
  `[lsp] require_containment = true`; the request reports why, and a config
  reload applies the setting to the next start. A reload that turns it on also
  cancels server starts still in flight, so none lands uncontained.
  `thegn doctor` shows whether containment is required or best-effort; JSON
  includes `require_containment`.
- `[sandbox.limits] heavy_slots` and `max_load` serialize heavyweight merge
  and dispatch gates on the local host; both are off by default. `heavy_slots`
  is a slot count, while `max_load` is an absolute one-minute load-average
  ceiling. `max_load` must be finite and non-negative in the global table and
  in every `[profiles.<name>.sandbox.limits]` / `[env.<name>.sandbox.limits]`
  overlay. `memory_total` accepts a systemd memory size such as `16G`, a bare
  byte count, or a percentage greater than `0%` and at most `100%` of installed
  memory; `0%` disables the aggregate memory cap.
- `[ci]` — cached, bounded CI run/log reads. `log_cache_runs = 0` disables
  persistence; `[ci.autofix] mode = "off"|"suggest"|"auto"` defaults to off
  and reuses the existing trusted PR-queue agent policy.
- `[merge]` path conflict strategies, `[merge_queue]`, `[pr_queue]`,
  `[autopilot]`, `[sandbox]`, `[limits]`,
  `[share]`, `[forward]`, `[media]`, `[network]`, `[replay]`, `[lifecycle]` —
  optional feature groups.
- `[lifecycle.snapshot]` stores hibernation artifacts locally by default or in
  an S3-compatible bucket. S3 uploads use server-side AES256 encryption and
  conditional creation by default; set `server_side_encryption = false` or
  `conditional_create = false` only for a compatible store that rejects that
  request header. Each hibernation capture uses its own immutable id with a
  128-bit random generation suffix, even when captures share a HEAD and second.
  A relative local `dir` resolves against `$XDG_STATE_HOME/thegn`, never the
  working directory; if `XDG_STATE_HOME` is not absolute, the host falls back
  to `$HOME/.local/state`. Stray non-directory entries and directories whose
  names are not valid snapshot IDs in a snapshot prefix are skipped with a
  warning; symlinked entries are refused. A published local snapshot file
  remains readable while its only extra link is the exact in-flight publication
  staging alias (`.tmp-<name>-<32 lowercase hex digits>` in the same directory
  with the same device and inode); any unrelated hard link is refused. Before
  upgrading with an existing relative `dir`, set it to the absolute path of
  the old store or move that store to the new state-relative location before
  restarting the host. Otherwise restore
  looks for saved IDs under the newly resolved root.
  Snapshot authority keys are versioned and scoped to the controller database
  and canonical repository/worktree paths. Older lossy snapshot prefixes are
  quarantined and are not considered during restore.
- `[placement.fleet_budget.<provider>]` — hourly burn budgets per provider
  (`fly`, `sprites`, `daytona`, `hetzner`, `digitalocean`, `machine0`),
  checked against the `thegn fleet cost` estimate. `warn_hourly` turns the
  masthead fleet badge amber; `max_hourly` refuses a new sandbox on that
  provider (resuming or reusing one is never refused). `0` turns a limit off.
  With a cap set, provisioning reads the provider's fleet first and refuses
  when it cannot read it completely. `thegn config validate` refuses a
  negative or non-finite limit and warns on an unknown provider key or a
  `warn_hourly` above `max_hourly`.
- `[placement] max_monthly_spend` and `[placement.price]` — the monthly
  compute cap and the hourly rates it is metered with. `thegn config validate`
  refuses a negative or non-finite value in either: such a cap would read as
  uncapped, and such a rate would meter a paid host at $0.
- `[[placement.autoscale.managed]]` — the ordered lanes autoscale creates
  hosts from. `thegn config validate` warns about a lane that can never
  create a host (a provider that is not a sizable VPS kind, a `size` that is
  not a valid plan slug, or a `cpu`/`memory` that does not parse), warns when
  `size` is omitted or `"auto"` (the provider's default plan is created, the
  declared `cpu`/`memory` is still used for capacity accounting, and no
  concrete `provider:size` price entry can match), and warns about two entries
  with the same provider and size, which count as one lane and share its host
  count and create-failure cooldown even when their `region` differs.

### Issue autopilot

`[autopilot]` is disabled by default. When enabled, it considers only issues
returned by the provider's authenticated “my issues” filter whose status is
`pickup_status` (default `todo`) and whose labels contain the exact
`trigger_label` (default `agent-ready`). `assignee = "me"` is the only accepted
value: the provider, rather than issue text, supplies consent.

Because enabling autopilot can run a command and write to a forge, repository
settings belong in the trusted user configuration under
`[workspace.<slug>.autopilot]`; a repo-root `.thegn.*` file cannot enable it.
`max_concurrent` and `max_attempts` bound work. `agent` selects an existing
`[[agents]]` entry or `agent_command` supplies its command template. A verified
commit is opened as `ready` or `draft`; the existing PR queue remains the owner
of review, CI, and merge. `done_on_merge` updates the matching issue only after
that queue observes a real merge.

### Selected job runner

`[jobs] runner = "<env name>"` selects where `thegn job run` executes a typed
build, test or lint recipe. It must name an `[env.<name>]` whose provider is
`sprites` or `vercel`, or whose placement is `ssh`; `thegn config validate`
refuses any other name. An SSH placement must resolve to a usable SSH target
through its `host` binding or inline SSH settings. It is empty by default, and
`thegn job run --runner <env>` overrides it for one run. The choice is
explicit: there is no placement fallback to another runner.

An SSH environment can declare build-host capacity floors in its trusted
`[env.<name>.builder]` table. `min_free_ram_mib` and `min_free_disk_mib` are
minimum free RAM and disk in MiB; `max_load` is the maximum one-minute load
average. `min_free_disk_mib` defaults to 10240 (10 GiB), even without the
table; the other two default to zero. Zero disables a floor. When enabled,
an unavailable measurement or a sample below a minimum (or at or above the load
maximum) refuses admission after the job reaches the SSH builder's queue.
The SSH runner uses the builder's shared queue with `max_heavy = 1`.

`[jobs] admission_timeout_secs` (default 30, `0` = no wait) bounds how long a
routed job waits for an unavailable runner to admit it; after that it fails
closed and names `THEGN_JOB_LOCAL=1` as the explicit local escape.

`[jobs] attempt_deadline_secs` (default 1800, floor 60) is the longest one
Sprites or Vercel job attempt may run, and `[jobs] transfer_budget_secs`
(default 900, floor 30) is the separate time allowed to upload its snapshot.
`job_attempt_deadline_secs` and `job_transfer_budget_secs` in
`[env.<name>.provider]` override them for one env (`0` inherits). The deadline
is a ceiling on `thegn job run --deadline`, whose own default stays 1800
seconds, so a longer job needs both. On Vercel the deadline, the transfer budget
and 300 seconds of teardown must fit the 5-hour session limit and the env's
`max_lifetime_secs`; `thegn config validate` refuses a job runner env where they
do not.

A project can bind its own runner in your own config:
`[project.<slug>.jobs] runner = "<env name>"` (the legacy `[workspace.<slug>.jobs]`
spelling works too). It wins over `[jobs] runner` for that project only, so two
projects can use different runners; the global key stays the fallback. A
repo-root `.thegn.*` file cannot set it. `thegn job route` shows the effective
runner and why. If the project's block is ambiguous nothing applies, not even
the global key.

`[project.<slug>.jobs] route = "auto"` opts that project into the automatic
route: a stock terminal agent's bare `cargo build` / `cargo test` runs on the
project's runner through the `thegn job shim` wrapper (`"off"`, the default,
intercepts nothing). It is per project only, has no global spelling, and does
nothing without a runner; `thegn job route` shows it as `automatic`. See
`thegn help cli` (automatic route) for what is covered.

Sprites and Vercel runners use that env's provider settings and token
reference. A Sprites env needs `id` set to the one Sprite bound to the project
(not a `{worktree}` template). A Vercel env needs `team_id` and `project_id`,
and honors `template`, `region` and `size`. Their token is resolved on this
machine and never enters the recipe's environment. An SSH runner uses the
env's resolved SSH host binding and keeps its SSH configuration on the host.
See [[cli]] for `thegn job run`.

## Database migration ownership

The shared state database has a startup-only ownership policy. Its safe default
allows automatic migrations only from a long-lived controller, never from an
ordinary CLI process found through a worktree-local `PATH`:

```toml
[database]
migration_authority = "controller" # controller | any | disabled
migration_executable = "/home/me/.local/bin/thegn" # optional absolute pin
```

With `controller`, worktree commands may use a schema that already matches but
cannot advance it. `disabled` requires migrations to be enabled explicitly for
an upgrade; `any` restores the legacy first-opener behavior. When
`migration_executable` is non-empty, its canonical path must also match the
running executable. Every database-using process holds a shared schema lease
for its lifetime, so a rebuilt controller refuses to migrate until controllers
using the old schema have exited. Stop the old host/daemon, rebuild, then start
the pinned controller to upgrade. When two processes first open a brand-new
state database together, the one that loses the creation race waits up to 5
seconds for the other process to finish. It then opens the database; an existing
older database still gets the old-schema refusal, and a long creation asks you
to retry shortly.

An operation that deliberately supports an older schema uses a separate,
operation-declared compatibility handle; this never grants migration authority.
For example, `thegn land` can evaluate its remote-target guard and (when
enabled) update sidebar lifecycle folders against schema v66 while a v67
controller upgrade is pending. The handle holds the shared schema lease for the
whole operation and verifies its required tables and columns before the first
operation query. An unsupported or malformed older schema is reported by name;
the command does not silently skip its safety guard.

If a running host observes a database schema newer than its own build, it keeps
the last successfully hydrated sidebar and panel but disables state-changing
host actions. The bottom chrome shows a persistent `DB REFUSED` banner
with the on-disk and build schema versions. Rebuild or reinstall `thegn`, then
restart both the host and daemon from that build. The banner is not a timed
notification: it clears only after a compatible hydration succeeds.

These keys are accepted only from trusted user/profile config (or the
`THEGN_DATABASE_MIGRATION_AUTHORITY` and
`THEGN_DATABASE_MIGRATION_EXECUTABLE` launcher overrides), never from a repo
overlay, so code in a worktree cannot grant itself authority.

## Iroh listener and relays: `[serve.iroh]`

`[serve.iroh] listen` selects the Iroh control listener that `thegn serve`
starts when neither Iroh flag is passed. The flags take precedence. `off`
(default) starts no Iroh listener, `direct` starts direct only without relays
or lookup, and `relay` starts the listener using the relay policy below. Relay
mode is refused on the stable channel just like `--iroh-relay`.

```toml
[serve.iroh]
listen = "direct"
```

The relay policy chooses which relay the listener may use. A relay helps two
endpoints connect when they cannot reach each other directly.

```toml
[serve.iroh]
listen = "relay"
relay = "custom"
relay_urls = ["https://relay.example.com"]
```

- `relay = "off"` (default): no relay. Any `relay_urls` are ignored, and
  `thegn config validate` warns that they are.
- `relay = "custom"`: use your own self-hosted `iroh-relay` servers, listed in
  `relay_urls`. At least one URL is required.
- `relay = "n0"`: opt in to n0's public relays. `relay_urls` must be empty;
  listing URLs here is an error, because it is unclear whether you meant n0's
  relays or your own.

Each `relay_urls` entry must be an `https://` URL with a host and an optional
port, such as `https://relay.example.com:8443`. It may not have a path beyond
`/`, a query, a fragment or a username and password. `thegn config validate`
reports each bad entry by its index, for example `serve.iroh.relay_urls[1]`.

n0's relays are third-party servers run by n0, not by you. They see connection
metadata: which endpoints connect, their IP addresses, and the timing and
volume of traffic. They do not see content, which stays end-to-end encrypted.
Use `custom` with your own relay if that metadata must stay on your servers.

Like the rest of `[serve]`, these keys are accepted only from your user config,
never from a repo overlay, and a change needs a restart.

## Quit confirmation: `[ui] confirm_quit`

`[ui] confirm_quit = true` (default) makes `Ctrl-q` ask before the UI closes.
The prompt defaults to Confirm. Press `Ctrl-q` again or `y` to confirm; `Down`
or `j` selects Cancel, and `Enter` accepts the highlighted row. `n`, `q`,
`Esc`, `Ctrl+c` or `Ctrl+g` cancels. Daemon-backed panes survive a quit either
way. Set it to `false` to quit at once. A change applies the next time you
press `Ctrl-q` (no restart needed).

## Interface language: `[ui] language`

`[ui] language` accepts `en-US`, `ja-JP`, or `auto` (the default). `auto`
uses the system locale when a supported catalog is available; an unsupported
language falls back to English. Locale is selected once when the host starts,
so restart thegn after changing this setting. The initial interface remains
left-to-right; right-to-left languages are not shipped yet. Some TUI surfaces
are still English while localization coverage is being completed.

## Background measurement: `[loc]` and `[disk]`

Both scanners fill a cache in the state database. LOC recounts on first sight,
after active worktree change signals, and on periodic backstop rounds when a
due background worktree's Git state changed. The LOC backstop runs at one
quarter of `[loc] scan_interval_secs`, with a 60-second minimum. Disk walks on
first sight, a filesystem-change signal, or a fixed ten-minute backstop; its
`scan_interval_secs` remains the per-row planner TTL and affects which rows are
due, not the backstop cadence. `max_scan_per_round` still means walks per round
(defaults 2 and 4). Neither default changed.

| key                                | applies to  | meaning                                                                                                                             |
| ---------------------------------- | ----------- | ----------------------------------------------------------------------------------------------------------------------------------- |
| `[loc] scan_interval_secs` (900)   | all         | Per-row planner TTL; LOC backstop uses one quarter of the TTL, at least 60 s. Due background rows walk only when Git state changed. |
| `[loc] max_scan_per_round` (2)     | background  | tokei walks per round. A background worktree is recounted only when its git state moved (root mtime, `HEAD`, `index`).              |
| `[loc] watch_invalidate_secs` (60) | active only | Shortest gap between edit-triggered recounts.                                                                                       |
| `[disk] scan_interval_secs` (45)   | all         | Per-row planner TTL; disk's backstop stays at ten minutes. Disk walks use change signals; active `du` runs at most once per 120 s.  |
| `[disk] max_scan_per_round` (4)    | all         | `du` walks per round.                                                                                                               |

How many rows a round may _examine_ (a few `stat`s each, no walk) adapts to the
registry size, so the lanes reach an idle state. A file-watch event refreshes
the active worktree; a switch or create kick includes that worktree plus
never-counted ones. The tokei pool is at most 2 threads. See the cost table on
[[bars|the bars page]].

### State database maintenance

The database maintains itself; there is nothing to configure. A UI and the
daemon both run maintenance, on the disk worker thread, so a server with no UI
is maintained too. The `locks/db-maintain.lock` file in the state directory lets
only one process maintain at a time. A process runs a pass at most every 10
minutes, the first one at least 120 seconds after the UI's first frame or the
daemon's start. Each admitted pass sweeps state files, then
applies bounded database row retention, before considering one database
reclamation action.

The state-file sweep removes `pty-shutdown/*.json` notes older than 14 days and
targets at most 500 notes when it has a complete directory listing. A shared
budget limits the sweep to 256 deletions per pass, so 1,024 fresh notes can
leave 768 after one pass and 512 after two. On a truncated listing the age rule
still applies to the scanned subset, while the count target is skipped. The
sweep considers up to 4,096 directory entries per store and may read one more
entry to detect truncation. It also removes `thegn.db.bak-*` copies older than
30 days while keeping the newest listed copy, and leaves other state files
alone.

The database reclamation action is one of:

- A legacy (non-incremental) database up to 256 MiB live is converted with a
  full `VACUUM`, at most 3 attempts per process. It needs `2 * live + 64 MiB`
  free on the database filesystem and `live` free in the temp directory; short
  of space, you get one toast and no attempt.
- A larger legacy database gets one toast asking you to run `thegn db vacuum`.
- An incremental database with at least `max(8 MiB, 10% of the file)` free gives
  pages back, 2,048 at a time, at most 16 steps a pass, stopping when a step
  takes over 250 ms.

After a pass that freed pages the write-ahead log is truncated. A log that grew
past 64 MiB, for example during a long read, shrinks back to 64 MiB when it is
next reused. The daemon reports only to its log; in a UI you see a toast
before and after a conversion, and one toast when a pass shrinks the file by 64
MiB or more. Otherwise nothing. `thegn doctor` ends its db space line with
`; auto-maintained`.

## Worktree lifecycle hooks

`[hooks]` contains host-side commands for the six lifecycle events:
`pre_create`, `post_create`, `pre_destroy`, `post_destroy`, `session_start`,
and `session_end`. The same table is valid in your global config, in
`[workspace.<slug>]`, and in a repo-root `.thegn.{toml,yaml,yml,json}`.
Entries accumulate in that order; they do not replace entries from a lower
layer, and declaration order within each event is preserved.

Each event is an array. A string is shorthand for an object with the defaults
for that event:

```toml
[hooks]
pre_create = ["./.thegn/pre-create.sh"]
post_create = [
  { command = "pnpm install --frozen-lockfile", wait = false, timeout_secs = 120, on_failure = "warn" },
]
pre_destroy = ["docker compose down"]
post_destroy = []
session_start = []
session_end = []
```

The object form accepts `command`, `wait`, `timeout_secs`, and `on_failure`.
Commands with an empty value are ignored. `timeout_secs` must be greater than
zero and defaults to 120. `wait` defaults to `false` and is valid only for
`post_create`; setting it holds the first pane behind the host-side
post-create completion gate. It never blocks the compositor event loop.
Timeout failures identify that the runner was waiting for the hook process to
exit. The host diagnostic records that spawn completed and pipe draining had
not started when the child-wait deadline expired.

Failure defaults are `block` for `pre_create` and `pre_destroy`, and `warn`
for the other four events. A blocking `pre_create` prevents the git checkout
and registration. A failed `pre_destroy` leaves a user-requested worktree in
place; legacy `wt rm --force` retains its hook-veto override. `wt rm --yes`
skips only the confirmation prompt. Unattended merge cleanup and rollback use
warn-and-continue semantics.
Repo hooks remain warn-only even after trust approval, so a cloned repository
cannot veto a local operation.

Hook working directories are event-specific: `pre_create` and `post_destroy`
run from the repository root; `post_create`, `pre_destroy`, `session_start`,
and `session_end` run from the worktree. The runner clears the inherited
environment and supplies the curated host baseline plus exactly these context
values: `THEGN_EVENT`, `THEGN_REPO_ROOT`, `THEGN_WORKTREE`, `THEGN_BRANCH`,
and `THEGN_WORKSPACE`. Hook entries do not inherit `env_passthrough`,
`host_env_allow_extra`, credentials, or agent sockets. Output is captured in a
per-worktree state log and failures are surfaced through notifications.
Each run gets a new file under `$XDG_STATE_HOME/thegn/hooks/`, with a
`<worktree-slug>-<digest>/<event>-<n>.log` name; an existing log is never
overwritten. The first line is `thegn-hook-run 1`; the next records a unique
run id, event, state, exit code, start/finish times, elapsed time and worktree
digest. The command is recorded as `[redacted]`.

Repo-local hook tables are trust-on-first-use gated. Until the existing repo
trust request for `hooks.<event>` is approved, those entries are omitted and
the pending request is reported; approval does not change their warn-only
failure policy. The legacy `[sandbox].prepare` list is still accepted as the
first global `post_create` entries (and repo `sandbox.prepare` as the first
repo `post_create` entries), using the same timeout, logging, notifications,
and failure rules. It is no longer a separate fire-and-forget mechanism.

`session_start` is scheduled once when the first pane for a worktree session is
about to spawn, and `session_end` once when its last pane exits or the tab
closes. Neither delays pane creation or tab close, and these latches are
process-local rather than stored in SQLite. `[sandbox].init_script` is
different: it remains a per-pane script executed inside the sandbox, not a
lifecycle hook.

## Session forking

Live daemon sessions can be forked with `thegn session fork` or the
`fork-session` pane action. Forking uses the daemon's retained launch recipe
and current harness capabilities; it has no additional TOML setting.

## Agents, models and accounts

An `[[agents]]` entry is _what runs_; optional keys say _how_:

```toml
[[agents]]
name = "reviewer"
command = "claude"
harness = "claude"            # the launch shape: claude | codex | pi | aider
model = "claude-opus-5"       # → `claude --model claude-opus-5` on every launch
env = { CLAUDE_CONFIG_DIR = "file:~/.thegn/accounts/review" }   # pin an account
permissions = ["Read", "Edit", "Bash", "Grep", "Glob"]        # headless allow-list
resume = true                 # reopen the newest session after a restart

# Optional ordered alternatives for this role. Existing entries with no
# `backends` continue to use the single harness/account above.
[[agents.backends]]
name = "pi-local"
harness = "pi"
model = "opencode-go/sonnet"
env = { PI_CODING_AGENT_DIR = "~/.pi" }
account = "~/.pi"             # usage key or credential-home path, when known

[[agents.backends]]
name = "codex-pro"
harness = "codex"
model = "gpt-6-luna"
env = { CODEX_HOME = "~/.codex-pro" }
account = "~/.codex-pro"
```

`[[agents.backends]]` entries are kept in order. A backend names its harness,
optional model, optional environment overlay and optional usage-account key or
credential-home path. `thegn agent list` shows backend names, harnesses,
models and environment variable names; it does not print environment values.
`thegn agent backends` reports the current headroom and reset time using the
per-account usage tracker. Unknown or unavailable usage is not considered
headroom. `thegn agent run --agent reviewer` selects the first backend with
known headroom; `--backend codex-pro` pins a named backend. Pipeline launches
continue to use the stage's configured single-backend fields.

- **`harness`** decides the headless form (`claude -p …`, `codex exec …`,
  `pi -p …`, `aider --message …`) and the model flag. Unset, it is inferred
  from the command's program name. `provider` is the older spelling; set one.
- **`model`** is appended through the harness's own flag (`--model`, `-m`).
  A model on a harness thegn has no flag for fails `thegn config validate` —
  it is never silently dropped.
- **`resume`** — when a worktree's agent comes back after a daemon restart or
  reboot, resume the newest session the harness recorded for that worktree
  (`claude --resume <id>`, `codex resume <id>`) instead of starting a new
  conversation. The built-in `claude` entry and agents written by the welcome
  tour turn it on. An entry you write yourself is off unless you set
  `resume = true`. It applies only to harnesses that can resume a session by
  id (claude, codex); pi, aider and other commands always start fresh. If no
  session for the worktree is found, or the stored id looks unsafe, the agent
  starts fresh.
- **`env`** is applied last, so it wins over the composed identity env. Values
  expand `env:VAR` and `file:PATH`; never write a raw secret here. A `file:`
  reference follows symlinks and checks the resolved target: it must be a
  regular file owned by you or root, have no world permission bits, one link,
  and be at most 64 KiB. Group-readable files such as agenix's 0440 secrets
  are allowed with a one-time warning naming the path. World-readable files,
  extra hard links, dangling symlinks and non-regular targets are refused.
  This lets one entry run under a second account (`CLAUDE_CONFIG_DIR`,
  `CODEX_HOME`) or a relocated pi home (`PI_CODING_AGENT_DIR`).
- **`permissions`** is granted to that one launch on the command line, so a
  headless worker never auto-denies its first tool. For claude it rides
  `--settings '{"permissions":{"allow":[…]}}'`: a per-session layer that
  merges with your user/project/local settings (their deny rules, hooks and
  other keys keep applying) and writes no file. Nothing under the worktree is
  read or written, a concurrent launch never inherits another's grant, and
  nothing persists after the process exits. A harness with no command-scoped
  grant thegn can vouch for (codex, pi, aider) **refuses** a non-empty list —
  the launch fails and a stage dispatch is held before its roster row exists —
  rather than silently dropping it; `thegn config validate` and `thegn doctor`
  report it, including a stage that swaps `harness` and inherits the entry's
  list. Because the grant merges rather than replaces, a
  `.claude/settings.local.json` that an older thegn seeded into a worktree
  still grants whatever it lists — delete the entries you did not write, or a
  narrowed `permissions` list will not take effect.
- **Autonomous Claude launches** (headless queue and pipeline agents, and
  every pipeline-stage launch including resume, continue, and fork) pass
  `--setting-sources user`. The worktree's `.claude/settings.json` and
  `settings.local.json` do not load, so their hooks and permission rules do
  not apply. Your own `~/.claude/settings.json` and the command-scoped
  `permissions` grant still apply. An explicit `agent_command` runs exactly as
  written; add the flag yourself if it should skip project settings.
  Interactive panes you open load project settings as usual. A resurrected
  pipeline-stage pane keeps its recorded stage and uses `--setting-sources user`;
  if that stage was removed from the configuration, the agent relaunch is refused
  and the shell fallback remains.

A stage overrides any of these for its own launches — including `harness`, so
one generic role can run on claude for reviews and pi for the fan-out — and
`thegn session open --stage <name>` applies them:

```toml
[[agents]]
name = "pipeline-pi"
command = "pi"
harness = "pi"
model = "model-proxy/standard"     # pi models are `provider/id`

[[pipeline.stages]]
name = "code"
agent = "pipeline-pi"
model = "model-proxy/fast"         # the fan-out tier runs cheaper
concurrency = 3
next = "review"
prompt = "Implement {parent_artifact} in {worktree}; summarise to {artifact}."

[[pipeline.stages]]
name = "review"
agent = "pipeline-pi"
harness = "claude"                 # this stage swaps harness; model rides its flag
model = "claude-opus-5"
prompt = "Review {parent_artifact}; verdict to {artifact}."
```

```sh
thegn session open --agent pipeline-pi --stage code \
  --worktree ~/wt/app/fix --prompt "Implement chunk 1" --json
thegn doctor            # "[[agents]] (effective)" — harness · model · env keys · permissions
thegn config validate   # a model on a flagless harness, a bad env key, a
                        # harness/provider disagreement, `permissions` on a
                        # harness that cannot grant them: all reported here
```

Edits to `[[agents]]` take effect on the next launch — the daemon re-reads
its config per agent launch, so no restart is needed.

## Skills

```toml
[skills]
enabled = true
user_dirs = ["~/.config/thegn/skills", "./team-skills"]
exclude = ["mq"]
```

- **`enabled`** controls automatic seeding during worktree creation and
  startup reconciliation. It defaults to `true`; `thegn skills seed` remains
  an available explicit operation when it is `false`.
- **`user_dirs`** names additional package roots. Each immediate,
  non-symlink child directory may contribute `<name>/SKILL.md`; discovery is
  bounded and non-recursive, and embedded entries win duplicate names. The
  list defaults empty. Invalid or unreadable entries produce diagnostics and
  do not prevent other packages from loading.
- **`exclude`** is a duplicate-free list of path-safe skill names withheld
  from every harness. A previously seeded file is removed only while its
  managed marker and hash prove that it has not been edited.

Skills go into the selected worktree's native Claude, Codex, or Pi project
layout, never into a harness home. Harness targeting, feature gates, package
frontmatter, and conflict rules are detailed on [[skills]]. The generated
[[config-reference]] carries the same defaults and inline key documentation.

## Inspecting

```sh
thegn config show        # the effective merged config
thegn config get ui.language          # any dotted key; --json for real types
thegn config set merge_queue.regenerate_paths '["**/Cargo.lock", "pnpm-lock.yaml"]'
                          # **/<name>: that file in any directory; a bare name: the repo root only
thegn config set merge_queue.strip_paths '[".lane/**"]' # removed from folded trees; [] disables it
thegn config explain merge_queue.gate_command   # value + which layer set it
thegn config validate    # strict validation; reserved provider kinds are
                          # reported by name, malformed repo-overlay sandbox
                          # mounts are warned about
thegn doctor             # resolved terminal capabilities + every provider's probe
thegn keys list          # every binding, grouped by zone (--json, --zone)
thegn keys validate      # chord conflicts; exits non-zero, so it fits a hook
thegn keys hints --zone sidebar   # what that zone's hint strip renders
```

Static config warnings (an unreachable pipeline stage, a duplicate preset, a
retired `[observe]` or `[llm_proxy]` section) do not print on every command;
`THEGN_LOG=debug` shows them. `thegn config doctor` (the same check as
`thegn config validate`) lists each one with the file that raised it until it
is fixed. In the app, a refused trusted `[project.<key>]` block that stops the
PR or merge queue is toasted once per session (one toast even with both queues
on), and stays in the notification inbox, with the checkout and the fix, until
the block is fixed. `config doctor` also lists every checkout the queues
recorded as refused, from any directory.

Custom Git command hotkeys in `[[git_commands]]` should avoid `j`, `k` and `q`,
in either case: those keys move through or cancel the custom-command menu.
`thegn config validate` warns about them; the command remains available by
selecting its row and pressing Enter.

When GitHub or GitLab CI is selected, `thegn doctor` prints a value-free `CI credential placement` section with
`credential placement: github/local`, `github/ssh`, `github/provider` (or the
matching `gitlab/...` rows) under `Providers`. With `provider = "auto"` the
provider is resolved per worktree origin, so both the `github/...` and the
`gitlab/...` rows are shown; `--json` keeps these notes under
`providers` and adds matching `credential_placements` rows with a stable
`probe` state. The placement rows say `configured (not probed)` unless an
existing bounded local probe supplies stronger evidence; `thegn doctor` does
not make a network call just to validate a credential. For GitLab CI, the
probe reports the configured credential mode of the `[ci.gitlab]` token
without printing its value, and what each mode does for a local worktree and
for an SSH or provider worktree:

- CLI-managed (no token, or the default `env:GITLAB_TOKEN` is unset): a local
  worktree uses the local `glab auth login` with inherited token aliases
  (`GITLAB_TOKEN`, `GITLAB_ACCESS_TOKEN`, `OAUTH_TOKEN`) and GitLab CI
  auto-login inputs (`GLAB_ENABLE_CI_AUTOLOGIN`, `GITLAB_CI`,
  `CI_SERVER_FQDN`, `CI_JOB_TOKEN`) cleared. An SSH or provider worktree uses
  remote glab auth whose account is not verified by the local probe.
- `env:GITLAB_TOKEN` (the shipped default, set): the token is passed to the
  local glab only when the local origin host matches `[ci.gitlab] host`, or
  `gitlab.com` when `host` is empty; any other host is refused before glab
  starts. An SSH or provider worktree
  uses remote glab auth whose account is not verified by the local probe.
- A configured token that resolved: passed to the local glab only for the
  configured host (`gitlab.com` when `host` is empty); for any other host or
  for an SSH or provider worktree it is refused, never forwarded.
- A configured token that cannot be resolved: every GitLab call is refused.

The shipped `env:GITLAB_TOKEN` default is the compatibility path for an
intentionally supplied environment token. Setting `[ci.gitlab].token = ""`
explicitly selects CLI-managed mode. A resolved token rotation changes the
GitLab cache identity without storing the token there. CLI-managed account
rotation has no broker-visible generation and cannot be distinguished.

On an SSH or provider worktree thegn pins glab to the origin's host with
`--hostname`, and only `glab api` calls run there. A token is never placed in
an argument list.

`thegn config show`, `get` and `explain` mask secret-named values and calendar
account URLs, usernames, environment values and command arguments after the
program as `***redacted***`. The MCP config view uses the same redaction.

Some provider `kind` values are **reserved**: the name is accepted so a
config stays forward-compatible (for example `[ci] provider = "drone"`,
`[[forges]] kind = "forgejo"`, `[media] backend = "jellyfin"`), but this build
has no implementation behind it. Most reserved values load with a warning and
fall back to the default. Reserved `[model_proxy.providers].kind` values are
retained so the proxy can omit those lanes while routing implemented providers.
`thegn config validate` rejects reserved values by name, and `thegn doctor`
lists them as unavailable with the reason.

## Layers, env vars, unknown keys

Settings resolve in a fixed order: built-in defaults → your `config.toml` →
the active profile overlay → older `THEGN_<SECTION>_<KEY>` environment
variables → `THEGN__SECTION__KEY` environment variables → `--set key=value` on
the command line. A repo's selected `.thegn.*` overlays
`[sandbox]`, `[keybinds]`, `[notifications]`, `[issues]`, the `env` selector,
and trust-gated `[hooks]`; a metrics table is recognized for the existing
refusal diagnostic.

`--set` infers booleans and numbers for fields that accept those types. Text
fields keep unquoted values such as `1.5`, `-1` or `true` as strings, including
optional string fields that are currently unset. In the tolerant config view,
an override that cannot be represented is skipped without preventing later
valid overrides from applying. An existing profile overlay that cannot be read
is reported with its path and reason.

Those trusted layers are **admitted** before anything authority-bearing
starts: a config file that exists but cannot be read, decoded, parsed or
validated stops the launch with a typed message naming the source and the
key, instead of silently falling back to defaults. Only a genuinely absent
default config file is a first-run default; an explicit `--config` that is
missing is an error. A selected profile's overlay file is optional (nothing
creates one), but if it exists it must be admissible. Values the runtime has
always clamped or dropped (`metrics`, `preview`, `clipboard`, `bars` display
settings) still clamp — each named in a warning. `thegn config validate` and
`thegn doctor` run exactly this admission, so they report what a launch
would refuse. Syntax errors, duplicate keys, wrong types, unknown security
keys and invalid sandbox policy report a source line when TOML can locate the
problem. An invalid hot reload keeps the last good generation visible, marks
the configuration degraded, and refuses new launches until a valid reload.
Config files are read within byte and structure budgets before parsing. A final
symlink is refused even when it points to an ordinary file, and diagnostics
show safe error categories and source locations without echoing config values.

Diagnostic and recovery verbs deliberately stay usable when the
configuration or the state database is what is broken: `config
show/get/validate/explain`, `config edit`, `config set`, `doctor`, `logs`,
`notify`, `host rm`, the stdio bridges and `automations test`
run on a tolerant display projection that is never published as authority.
If the state database cannot be read (a newer schema, a refused migration, a
damaged host row) the configuration is still admitted — without the stored
hosts — and a statusbar banner says so; agent and tool launches are refused
until it is fixed.
`host list` reads stored host definitions to build its catalog, so it fails
when the state database cannot be opened or queried instead of reporting an
empty catalog.
If the database cannot be opened at all when a pane launches, configured
agents and tools are refused because the worktree's saved sandbox override and
credential-overlay gate cannot be checked. A plain shell, including the
`clean-shell` fallback, still starts without the worktree's saved sandbox
override, and the reason is logged as a warning. While the UI is running, the
warning also appears on the status line and is recorded in the notification
inbox; the CLI still prints it.

Warnings from the launch menu and `thegn open --preset` (including refused
agents or tools, sandbox halts and fallbacks), and pane spawn failures, also
appear on the status line, in a toast and in the notification inbox.

If a worktree's env-bundle binding or pinned coding-agent account cannot be
read, a configured agent launch is refused and a plain shell starts with a
warning; thegn does not use the agent's default account instead. A split
preset adds its tab only after at least one pane starts; failed panes appear on
the status line, in a toast and in the notification inbox, as above.

Adopted coding-agent accounts with an empty or whitespace-only `dir` are hidden
from the account picker and refused if selected through an identity or bundle.
Other directory values are preserved exactly, including leading and trailing
spaces.

Configured bundle dotfiles are prepared before a pane starts. If their staging,
publication, or materialization-signature write fails, the configured launch is
refused so no pane can use a HOME whose prepared state was not recorded.
Managed bundle HOME paths use a versioned identity derived from the exact bundle
name, owning zone, effective inherited bundle generation, and referenced
identity policy, beneath a reserved
namespace that cannot overlap legacy slug homes. If an existing legacy slug
tree occupies the candidate identity of a bundle that applies to the worktree,
the launch is refused and the tree is preserved until its owner is resolved. A
zone-owned bundle the worktree may not compose is skipped and recorded as
denied before its managed HOME is checked, so a foreign bundle's legacy tree
never blocks the launch. Bundle names and inheritance references
are validated before secret resolvers or HOME preparation; aliases, cycles,
unknown parents, and cross-zone inheritance are rejected.

Any ordinary config key can be set from the environment as
`THEGN__SECTION__KEY`. Two underscores separate the parts of the key, so
`THEGN__THEME__ACCENT=cyan` sets `theme.accent` and
`THEGN__STATS__ALERTS__ENABLED=false` sets `stats.alerts.enabled`. The value
has the same form as with `--set`; write a list as `["a", "b"]`. An empty
variable counts as unset. A value that does not fit the key stops the launch,
and the message names the variable but not its value.

Keys that decide trust, isolation or spending, or that hold credentials, cannot
be set this way, because a repository's shell could set them without you seeing
it. thegn ignores a `THEGN__…` variable for one of these: use the config file or
`--set`. They are `[client]`, `[credentials]`, `[hooks]`, `[inbox]`, `[lead]`,
`[merge_queue]`, `[model_proxy]`, `[pipeline]`, `[placement]`, `[pr_queue]`,
`[privacy]`, `[sandbox]`, `[secrets]`, `[serve]`, `[share]`, `[voice]`,
`[workers]`, `[workflow]`, `[autopilot]`, `[automations]`, the lists of agents,
tools, accounts, actions, commands, forges, pins, plugins, presets, tasks and
worktree templates, and single keys such as `jobs.runner`. Entries you name
yourself, such as `[env.<name>]`, also need the file or `--set`.

About 90 older names, such as `THEGN_BASE_BRANCH`, `THEGN_SANDBOX_BACKEND` and
`THEGN_LOG_LEVEL`, keep working. If both forms set the same key, the generic
`THEGN__SECTION__KEY` form wins, except for `update.check`: the legacy
`THEGN_UPDATE_CHECK` value remains authoritative when supplied. `thegn config
explain <key>` shows whether the environment set a key, and
[[environment-variables]] lists every variable thegn reads or sets.

Unknown keys depend on where they are. In a **security-relevant** table they
refuse the launch, because "ignored" there can mean a policy you wrote is
silently not applied: `[accounts]`, `[actions]`, `[[agents]]`, `[apps]`,
`[automations]`, `[autopilot]`, `[bundle]`, `[calendar]`, `[ci]`,
`[client]`, `[clipboard]`, `[credentials]`, `[daemon]`, `[database]`, `[disk]`,
`[drawer]`,
`[editor]`, `[env.*]`, `[forges]`, `[forward]`, `[git]`, `[git_commands]`,
`[hooks]`, `[host.*]`, `[host_discovery]`, `[identities]`, `[inbox]`, `[issues]`,
`[jobs]`, `[lead]`, `[lifecycle]`, `[limits]`, `[lsp]`, `[managed_tools.*]`,
`[media]`, `[merge]`, `[merge_queue]`, `[metrics]`, `[mcp]`, `[mcp_proxy]`,
`[mcp_servers.*]`, `[model_proxy]`, `[network]`, `[notifications]`,
`[pins]`, `[pipeline]`, `[placement]`, `[plugins]`, `[pr]`,
`[pr_queue]`, `[presets]`, `[profiles]`, `[project.<slug>]`, `[remote]`,
`[sandbox]` (including nested tables), `[secrets]`, `[serve]`, `[share]`, `[skills]`,
`[stats]`, `[tasks]`, `[[tools]]`, `[toolchain]`, `[usage]`, `[voice]`, `[watch]`,
`[weather]`, `[workers]`,
`[workspace.<slug>]` (the legacy spelling),
`[worktree_templates]`, and `[zone.*]`. The per-project overlay
`[project.<slug>]` (also written `[workspace.<slug>]`, which is normalized to
`[project.<slug>]`) — that subtree holds accounts, hooks, sandbox mounts, the
queues, ci, autopilot, the MCP scope ceiling, env bundles, git and editor.
The two root path keys `worktrees_dir` and `projects_dir` count as well, so a
typo of them refuses rather than silently relocating every worktree.
A typo of one of these tables (`[sandboxx]`, `[metric]`) refuses too: the
nearest-key hint names what you meant. The cost of that is deliberate and
worth knowing: a top-level table within about two edits of a
security-relevant name is refused even when it is not a typo — so a table a
newer build adds called `[hosts]`, `[bundles]`, `[zones]`, `[secret]`,
`[agent]` or `[stat]` will stop an older build that does not know it. (The
schema already has such neighbours: `profile` and `profiles`.) If you hit
that, rename or remove the key, or run the build that knows it. Everywhere else —
and for an unknown top-level table — the key is ignored with a warning, so
one `~/.config/thegn/config.toml` shared by builds of different ages keeps
working when a newer build adds a key. `thegn config validate` reports both,
with a nearest-key hint and the file and dotted key
(`sandbox.enabeld: unknown key (did you mean `enabled`?)`) — run it after
editing by hand. A repo overlay is not a trusted layer: every unknown key
there is still reported as a problem. It also checks the active profile and selected repo overlay
when those files exist; missing optional layers are quiet. The generated
config reference contains every documented key with its example value; those
values are illustrative and are not promised to equal code defaults.

The home-manager module (`programs.thegn.*`) renders only options you set; unset
options fall through to the binary's defaults. Its option names and value types
are covered by the schema drift gate, which checks exposed keys, explicit
omissions, enum destinations and numeric ranges. The Nix evaluation fixture
validates its generated minimal and maximal configs with the supported
`thegn config validate` command. The CLI applies its normal layer validation
policy and does not provide an all-unknown-keys `--strict` flag. The module also
exposes `confirmDelete` and the scalar theme options
`themePreset`, `themeFocusBorder`, `themePanePadding`, `themeUndercurl`,
`themeColor`, `themeGlyphs`, `themeAgentGlyphs`, `themeMascot` and
`themeMascotMotion`. It also exposes 24 scalar UI options, including
`uiLanguage`, `uiSidebar*` and `uiFullscreen*`; `ui.sidebar_width` and
`ui.sidebar_wide_ratio` remain omitted. It also exposes
`searchMaxResults`, `searchRespectGitignore`, `searchIncludeHidden`,
`searchStructural`, `paletteContentMaxResults`, `paletteFileMaxResults`,
`paletteSymbolMaxResults` and `paletteContentSearchHidden`.
It also exposes `sessionScrollbackLines`, `sessionRestoreGraceSecs`,
`sessionFocusOnCreate` and `sessionResidentPoolLimit` for `[session]`, and
`clipboardImagePaste`, `clipboardMaxImageBytes`, `clipboardRemoteDir` and
`clipboardKeepHours`, `clipboardPersistRegisters`,
`clipboardAllowPaneWrites`, `clipboardCopyOnSelect` and
`clipboardWordSeparators` for `[clipboard]`.
It also exposes `locEnabled`, `locScanIntervalSecs`, `locMaxScanPerRound` and
`locWatchInvalidateSecs` for `[loc]`, and `replayEnabled`,
`replayMaxBytesPerPane`, `replayMaxDurationSecs`, `replayKeyframeIntervalMs`,
`replayKeyframeIntervalBytes`, `replayIdleThresholdMs` and `replayPersist` for
`[replay]`.
It also exposes `drawerCommand`, `drawerConfigHome`, `drawerHeight`,
`drawerWidth`, `drawerImagePreviews`, `drawerGitStatus`, `drawerContain`,
`drawerMemoryMax`, `drawerMemorySwapMax`, `drawerCpuQuota`, `drawerPoolLimit`
and `drawerPrewarm` for `[drawer]`, and `stripVisible` for `[strip]` `visible`.
These options default to `null`, which uses the binary's default.

The `[git]` scalars are `gitBackend` (`auto`, `gix` or `cli`), `gitOverrideGpg`,
`gitMergeGuard`, `gitAutoFetch`, `gitAutoFetchIntervalSecs`,
`gitAutoFetchMinIntervalSecs`, `gitAutoFetchNotify`, `gitStructuralDiff`
(`off`, `auto` or `difft`), `gitAutoFetchColocated` and `gitSubmodules`
(`auto` or `off`); an interval of `0` disables the periodic auto-fetch poll.
These git enum options are exposed with canonical spellings only; the float,
list and table-valued git/stat settings remain omitted. The `[stats]` masthead widgets take
`statsCpuIcon`, `statsMemIcon`, `statsNetIcon`, `statsGpuIcon`, `statsTempIcon`,
`statsSwapIcon`, `statsFreqIcon`, `statsLoadIcon`, `statsUptimeIcon`,
`statsBatteryIcon`, `statsBatteryChargingIcon` and `statsDiskIcon` (text or a
symbol), plus `statsBatteryWarn`, `statsDiskFreeWarn`,
`statsDiskFreeCritical` and `statsDiskPath` (the filesystem the disk widget
measures; empty means the filesystem holding the worktrees directory). The
thresholds accept values from 0 through 255. `statsRefreshSecs` sets the
polling interval in seconds (fractions allowed, 0 through 2678400), and
`statsRefreshRates` the rates the refresh keybind cycles through (see below).
`stats.alerts` is exposed through `statsAlerts`; `stats.net_icons` remains
omitted.

The `[notifications]` booleans are `notificationsDesktop`,
`notificationsSurfaceSelfLogErrors`, `notificationsGithubMentions`,
`notificationsAgentAttentionInbox` and `notificationsMergeQueueHoldDesktop`.
`notificationsSoundMode` (`command` also needs `notifications.sound.command`
in a private TOML file) and `notificationsSoundAlwaysKinds` are exposed too, along with
`notificationsSoundMinPriority` and `notificationsDndAllowPriority` (`info`,
`notice` or `alert`) and the `notificationsSoundPerKind` map (notification
kind name to a sound reference; invalid entries are refused at load).
`notificationsRules` exposes ordered rules, except their `sound` field because
legacy values may contain shell commands. Rule routes accept `inbox`,
`desktop`, `toast` and `sound`; an empty list disables delivery.
`notificationsModes` maps user-defined names to optional labels, and
`notificationsActiveMode` selects the active mode. The sound command,
per-priority shell commands, push sinks and rule sound overrides remain
available in a private `config.toml` with `programs.thegn.manageConfig = false`.
`[activity]` takes `activityEnabled`, `activityRedRequiresAgent` and
`activityAgentPrograms` (a list of extra agent CLI program names).

Recording, media and the monitor process table are also exposed:
`recordingDir`, `recordingMaxBytes`, `mediaEnabled`, `mediaBackend`, `mediaShowArt`,
`mediaDefaultAction`, `mediaOverlayOnBadgeClick`, `mediaSeekStepSecs`,
`mediaSeekStepVideoSecs`, `mediaPollIntervalSecs`, `mediaPlayersPriority`,
`monitorProcRows`, `monitorProcesses` and `monitorProcessIo`, plus
`mediaVolumeStep` (0.0 through 1.0). The `mpv`/`mpd` socket paths are exposed as `mediaMpvSocket` and `mediaMpdSocket`; `media.mpd.password` (a credential) is not exposed. This
exposes the existing default-action setting only; it adds no action ids.

The `[limits]` and `[diagnostics]` tables are exposed as `limitsTestCpuQuota`,
`limitsTestMemMax`, `limitsTestMaxParallel`, `limitsTestTimeoutSecs`,
`limitsDiscoverTimeoutSecs`,
`limitsIsolatedTargetDir`,
`diagnosticsCrashReports`, `diagnosticsCrashRetention` and
`diagnosticsRingSize`. The signed `test_nice` and the reserved `crash_sink`
are not exposed.

The `[sandbox.limits]` gate-scheduling keys `heavy_slots` and `max_load` are exposed as `limitsHeavySlots` and `limitsMaxLoad`.

The float keys `stats.refresh_secs`, `media.volume_step`, `usage.warn_percent`
and `usage.crit_percent` are exposed as `statsRefreshSecs`, `mediaVolumeStep`,
`usageWarnPercent` and `usageCritPercent`, each a bounded `numbers.between`
option. thegn warns about a volume step outside 0.0 through 1.0 or a usage
percentage outside 0 through 100, or any non-finite value; the warning names
the key, the value and the valid range, and the value is still loaded, so an
existing config never stops thegn from starting. A
critical percentage below the warning percentage is accepted and treated as
the warning tone.

The list `stats.refresh_rates` and the float `notifications.sound.volume` are
exposed as `statsRefreshRates` (a list of `numbers.between 0.5 315360000`) and
`notificationsSoundVolume` (`numbers.between 0 1`). thegn warns about each
refresh rate below 0.5 seconds, above the duration cap or non-finite, naming
its index, value and range, and still loads it; an empty list is valid and
turns off rate cycling. A sound volume outside 0.0 through 1.0 is an error.
The other `[notifications.sound]` keys apart from `mute` and
`suppress_focused` are not exposed.

The `[activity]` float keys `cpu_percent`, `runaway_core_fraction`,
`runaway_secs`, `quiet_grace_secs`, `resume_grace_secs`, `spawn_grace_secs`,
`unsolicited_gap_secs` and `output_hint_ttl_secs` are exposed as
`activityCpuPercent`, `activityRunawayCoreFraction`, `activityRunawaySecs`,
`activityQuietGraceSecs`, `activityResumeGraceSecs`, `activitySpawnGraceSecs`,
`activityUnsolicitedGapSecs` and `activityOutputHintTtlSecs`, each a bounded
`numbers.between` option. thegn warns about a CPU percentage outside 0 through
100 or a runaway core fraction outside 0.0 through 1.0, or any non-finite
value, and still loads it; a `cpu_percent` of `nan` is treated as the default 3. The six seconds keys are durations: a negative,
non-finite or over-ten-year value is rejected, as before.

The `[disk]` scalar keys are exposed as `diskShowSizes`, `diskWarnThresholdGb`,
`diskScanIntervalSecs`, `diskMaxScanPerRound`, `diskAutoCleanOnMerge`,
`diskCleanOnPrClosed`, `diskIdleCleanDays`, `diskGenerationMinAgeDays`,
`diskReclaimOnLowDisk` and `diskSccache`. The `sccache_dir` and
`shared_target_dir` paths are not exposed.

`[sandbox].compiler_cache` controls whether compiler-cache state enters a
sandbox. `off` strips sccache and kache wrappers, cache settings, and remote
cache credentials, including the `KACHE_HOST_CONFIG` host-config selector.
`auto` currently admits sccache only; kache remains disabled until its private
store, runtime socket and contained transport fallback are supported.

The `[daemon]` and `[network]` scalar keys are exposed as `daemonEnabled`,
`daemonIdleExitSecs`, `daemonLeaseGraceSecs`, `daemonStreamGapWindowSecs`,
`networkMode`, `networkOfflineAfterFailures` and `networkRecoveryProbeSecs`.
The `daemon.socket` path is not exposed.

The `[preview]` scalar keys are exposed as `previewEnabled`,
`previewFetchTimeoutMs` and `previewMaxBodyBytes`. The `preview.ports` list and
the `preview.allow_external_urls` SSRF security opt-in are not exposed.

The `[lsp]` scalar keys are exposed as `lspEnabled`, `lspHover` and
`lspRequireContainment`. The `lsp.servers` registry entries are not exposed
because they carry executable commands.

The `[semantic]` scalar keys are exposed as `semanticWorktreeIndex`,
`semanticIndexMaxFiles` and `semanticMapBudgetLines`.

The `[log]` scalar keys are exposed as `rotationSizeMb`, `maxFiles`,
`stderrCapMb`, `level`, `file`, `dir` and `format` under the `log` option.

The `[usage]` scalar keys are exposed as `usageEnabled`, `usageStatusbar`,
`usageDiscoverProfiles`, `usageTokenRollups`, `usageHistoryDays`,
`usagePollIntervalSecs`, `usageWarnPercent` and `usageCritPercent`. The
`usage.providers`,
`usage.profile_roots`, `usage.accounts` and `usage.alerts` are omitted. Tailnet
discovery exposes `hostDiscoveryTailnetEnabled` and
`hostDiscoveryTailnetOnlineOnly`; `host_discovery.kind`,
`host_discovery.tailnet.tag_filter` and `host_discovery.tailnet.tailscale_bin`
are omitted. The `[workers]` keys are also intentionally omitted from dedicated
Home Manager options; configure them in the generated TOML file.

`keys list`, `keys validate` and the hint strip read the active profile's
`[profiles.<name>.keybinds]` under the global `[keybinds]`, in the same order
the keymap applies them, so a profile rebind and the conflicts it creates show
up there too. `leader` and `Space` are the same key.

`keys list` covers the keymap registry **and** the zone-local tables — the
sidebar's row keys and each panel section's row-mode keys. Those are handled
by the focused zone rather than the registry, so they are not rebindable, but
they are listed so nothing is hidden. See [[keybindings]] for the rebindable
set.

`[workers]` configures agent-only cloud-worker routing. `route` is `auto`,
`included`, or `metered`; metered providers also require `allow_metered = true`
and are bounded by `metered_daily_usd`; zero daily spend disables metered
dispatch. `min_headroom_pct` must be 0–100. `max_active = 0` disables all
dispatch, while `default_model`, `default_effort`, and `default_budget_usd`
provide request defaults (`default_budget_usd = 0` means no global budget
override). `idle_archive_after_secs` (default one day; `0` disables) is how
long a finished worker bound to no registered worktree, and holding no
uncollected result, stays idle before the worker reaper archives it
(`thegn env reap --workers` previews or applies the same pass). A metered worker must end up with a budget (per spawn, per env or
`default_budget_usd`); there is no unlimited default. Today's metered spend
(UTC) is summed from provider cost reports, and a metered spawn is refused once
it reaches `metered_daily_usd`. Active workers hold slot leases against the
global `max_active` and an agent-only env's own `[env.<name>.provider]
max_active` (0 = global cap only); a refusal names the workers holding the
slots, and a slot is released when its worker finishes, fails or is
cancelled. A worker that reaches its budget pauses (`paused_budget`):
providers with a server-side cap stop it themselves, others are interrupted by
thegn. Raising a worker's budget adds to the cap and resumes it; agents may only
raise it over MCP with `agents_may_raise_budget = true`.
Worker spend today shows on the top bar's `fleet` meter as `wk $x` (`wk ≥ $x`
while a cost report is stale). Worker settings do not add
provider support or enable a provider by themselves.

The agent-only providers `codex-cloud` and `openai-agents` run worker requests
without a shell transport and are available on the dev channel only. Codex
Cloud accepts `codex_env_id`, `codex_home`, `codex_bin`, `remote`,
`push_prefix`, `attempts` (1–4), `model`, `effort`, `poll_secs`,
`timeout_secs`, `max_active` and `push_ok`; it uses the signed-in Codex account
and refuses `api_key_env`. OpenAI Agents accepts `api_key_env` as a SecretRef,
`api_base`, `container_size`, `network`, `allowed_domains`, `vault_ids` and
`budget_usd`; it is metered and requires a positive budget. `network = "enabled"`
requires the explicit `allow_unrestricted_egress = true` opt-in. Domain entries
must be exact hostnames without wildcards. `allowed_domains` may be omitted;
when specified, it must contain 1–100 entries.
Strict config validation applies an endpoint rule to OpenAI Agents
(`api_base`), Fly (`api_base` and `graphql_url`), Hetzner, and DigitalOcean
(`api_base`): a configured endpoint must use `https`, and plain `http` is
refused except for a loopback host (`localhost`, `127.0.0.0/8`, or `[::1]`),
since the endpoint receives the provider API token. An empty endpoint selects
the provider default and is accepted. Only those four providers run this
check.
Fly also accepts `org` (organization slug, default `personal`) and
`graphql_url` (the GraphQL endpoint for IP allocation, default
`https://api.fly.io/graphql`).

The complete key-by-key documentation is the generated
[[config-reference]] — schema/example coverage and generated-key coverage keep
it from drifting from the shipped example. The `THEGN_*` variables are listed in
[[environment-variables]].

## Built-in floors

A few timings and limits are **floors**: below them thegn stops working
correctly, so they are fixed in the source rather than offered as config keys.
This list is generated from the source code, so it names every floor in the
build you are running.

<!-- policy-floors:begin (generated by test/policy-floors.sh; do not edit) -->

- `HIBERNATE_RETRY_FLOOR_SECS` = `60` (`crates/thegn-core/src/config_env_tables.rs`): retrying a failed hibernate faster than this re-runs a 10-minute capture back to back
- `REAPER_INTERVAL_FLOOR_SECS` = `60` (`crates/thegn-core/src/config_env_tables.rs`): a faster reaper tick hammers provider list APIs and the cross-process lease
- `STALE_CREATE_FLOOR_SECS` = `600` (`crates/thegn-core/src/config_env_tables.rs`): below this a VPS create still in flight is judged crashed and its record or machine reaped

<!-- policy-floors:end -->
