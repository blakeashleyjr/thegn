---
id: plugins
title: Plugins
order: 32
actions: [plugin-app-drafts, plugin-app-requests]
---

# Plugins

Extend thegn with external programs speaking newline-delimited JSON — no
compile step, no special runtime: a shell script is a valid plugin. The
bundled example (`examples/plugins/hello.sh` in the repo) is a two-line
statusbar segment.

## Declaring a plugin

Two equivalent homes:

- A `[[plugins]]` entry in your config (the full spec: id, name, version,
  `api = "0.6.0"`, `command = ["…"]`, contributions).
- A directory: `<config dir>/plugins/<name>/plugin.toml` with the same
  fields. Its `cwd` defaults to that directory, and a relative `cwd` is
  resolved against that directory. It must resolve inside the plugin directory;
  parent paths and symlinks that leave the directory are refused. A one-shot
  or resident launch refuses a configured or default `cwd` that no longer
  exists (say the directory was renamed).

Plugins start with a clean environment: only PATH, HOME, the user, locale,
time-zone, terminal, and temp-directory variables (plus the Windows system
variables a process needs) are passed through, along with the plugin's own
`env` map. Tokens, agent sockets, and thegn's own variables are not passed
through unless the user's `[[plugins]]` entry sets `trusted_native = true`,
which keeps the full environment, including variables whose name or value
is not UTF-8. The repo-targeting Git variables (`GIT_DIR`, `GIT_WORK_TREE`,
`GIT_INDEX_FILE`, `GIT_COMMON_DIR`, `GIT_NAMESPACE`, `GIT_OBJECT_DIRECTORY`,
`GIT_ALTERNATE_OBJECT_DIRECTORIES`) are always removed, even when inherited or
set in `env`, so a plugin never acts on the repository thegn has open;
sandboxed plugins also lose `SSH_AUTH_SOCK` even when `env` sets it. In
particular, untrusted plugins do not receive `XDG_*`
config, state, data, or runtime paths; `DISPLAY`,
`WAYLAND_DISPLAY`, `DBUS_SESSION_BUS_ADDRESS`, `SHELL`, `SSL_CERT_FILE`,
`NIX_SSL_CERT_FILE`, `RUST_LOG`, or proxy variables. Notification and GUI
plugins, plugins that need HTTPS certificate configuration on non-NixOS
systems, and plugins that call back into `thegn` need `trusted_native = true`
or explicit entries in their `env` map. Values may be
`keyring:NAME`, `env:VAR`, or `file:PATH` references, resolved just before the
plugin starts; other values pass verbatim. Only a `[[plugins]]` entry in your
config may use references: a reference in a directory `plugin.toml` refuses
that plugin. An empty or unresolved reference also refuses the plugin, with
the reason in the status line and log. Config output shows a reference as
written, never its resolved value, and masks literal values under
secret-looking names such as `*_TOKEN`.

Every plugin gets `THEGN_PLUGIN_STATE_DIR`, a private (owner-only) directory
under thegn's state directory (`plugins/<id>`), created before the plugin
starts; if it cannot be created safely (for example a symlink sits in its
place) that plugin is refused and the others still start. The host always
overwrites this variable: a `THEGN_PLUGIN_STATE_DIR` entry in a `[[plugins]]`
config entry is ignored without parsing or resolving its value, so even an
unresolved secret reference there does not refuse the plugin. A directory
`plugin.toml` still refuses a secret reference for this key. It is a place to
keep state, not a sandbox. The plugin sandbox, below, is what contains the
process.

Check what thegn sees with `thegn plugin list`; validate everything (api
compatibility, command presence, contribution acceptance) with
`thegn plugin check` — it exits non-zero on problems, so it fits a hook.
Inspect live dispatcher, queue, provider-bridge and scheduler counters with
`thegn plugin status [--json]`. The scheduler columns are `skipped` (a tick
dropped because the plugin's previous run was still going) and `deferred` (a
tick retried next interval because the global one-shot cap was full); JSON
names them `sched_skipped` and `sched_overloaded`. This reads `GET /v1/plugins/status` from the daemon; counters
are available while the UI is running with `[daemon] enabled`.
`thegn doctor` reports configured plugin commands that are missing. A one-shot
plugin that cannot start its executable, or exits with code 127, is disabled
until config reload and reported once in the status line.
For each enabled plugin, `check` prints the negotiated plugin/host API versions,
host-call scopes, granted and missing capabilities, and every accepted or
rejected contribution with its rejection reason. Inspection never starts the
plugin process.

`plugin list` is an offline inspection and does not attach to the compositor.
Its stable `state` vocabulary is `disabled-by-config`, `starting`, `healthy`,
`degraded`, `crash-disabled`, `stopped`, and `unknown`. A configured enabled
plugin is therefore reported as `unknown` with `live_health = unavailable`;
the command never infers health from a manifest or process absence. Failure,
restart-count, and backoff fields are `null` when no authoritative supervisor
snapshot is attached. Both text and `--json` retain exit-zero inspection
semantics; `plugin check` remains the validation command with failure exits.

Startup, reload, `thegn plugin list` and `thegn plugin check` use the same
admitted plugin set. `plugin list` therefore shows the same admit or refuse
decision and reason that `plugin check` reports, including set-wide problems
such as duplicate IDs, together with the source digest each plugin was
admitted with.

## Modes and rendering

- `mode = "one_shot"` (default): thegn runs the command on the cadence its
  contribution declares (`interval` milliseconds). It reads output until the
  plugin exits, then gives the pipes about half a second to drain; a background
  child cannot keep the run open by holding them. If it has not exited by its
  timeout, the run times out. On timeout or cancel, thegn also stops
  descendants that detached into their own session; on Linux this uses the
  process tree under `/proc`, and other platforms stop the process group only.
  Manifests may declare intervals from 100 ms through 24 hours. Intervals under
  100 ms are rejected; intervals from 100 through 999 ms are raised to 1 second
  when the plugin loads, with a warning naming the plugin. Each tick of a
  one-shot plugin spawns a process, so choose the longest cadence that is useful.
  Output still unread at the reader deadline is discarded; messages already read
  are kept. Each run accepts at most 20,000 non-blank records (blank lines are
  ignored and do not count toward the limit), 1 MiB per record, 8 MiB of retained
  stdout, and keeps up to 8 KiB of stderr. Extra non-blank records and oversized
  records mark the output truncated.
  At most four one-shot runs, scheduled or started from the palette,
  run at once across all plugins. Each plugin's first one-shot run uses the
  same limit: if the cap is full, it stays pending until a later scheduler
  tick, and is dropped if the plugin is disabled meanwhile. When more plugins
  are due than the limit allows, the least recently started go first so every
  plugin gets a turn. A scheduled run waits for its next interval if that
  limit is reached or its previous run is still going; missed ticks are
  skipped and never replayed. A palette action reports `... is already running` or
  `... not started: too many plugin runs in flight (4 max)` in the status
  line. A run still in progress when its plugin is disabled or plugins are
  reloaded is stopped: its process group is killed and its output discarded.
  A run in flight when thegn quits is killed with thegn on a best-effort
  basis.
- `mode = "resident"`: one long-lived process for the session; thegn sends
  `activate`, then `render` per cadence, and `deactivate` on shutdown.

A `StatusBarSegment` contribution's `update` messages paint a segment in the
statusbar; a `NotificationSource`'s `notify` messages land in the
notification center; a `PaletteAction` contribution appears as a row in the
[[command-palette]] — invoking it sends the plugin an `on_event`
(`kind: Action`) if it is resident, or runs it once if it is one-shot. Lines that are not valid JSON are kept as diagnostics
(the most common mistake is a stray `echo`) — `thegn plugin check` and the
log surface them.

A view over 256 rows, 4096 spans or 128 KiB of text is rejected, and the
previous view stays in place. JSON frames nested more than 64 levels are
rejected before parsing.

Plugin declarations are bounded too: a manifest may have up to 64 contributions
and 64 capabilities. Each contribution allows 32 metadata entries (keys up to
256 B and values up to 1 KiB); labels and chords can be up to 256 B. The generic
manifest quota limits the plugin ID, name, and version, plus contribution,
surface, and capability identifiers, to 128 B, and contribution capability
data to 4 KiB. The runtime plugin ID rule is stricter: IDs must be 1 to 64 ASCII
bytes of `[A-Za-z0-9._-]` and may not be `.` or `..`. `thegn plugin check`
reports the specific quota or ID-rule reason when a declaration is rejected.
Command arguments, `cwd`, and `env` keys and values may not contain NUL bytes;
`env` keys must match `[A-Za-z_][A-Za-z0-9_]*` and be at most 128 bytes, all
launch fields together are limited to 64 KiB, and plugin ids differing only by
letter case are duplicates, because plugin IDs name private state directories.
An alert source over 128 B is refused; a message longer than 1 KiB is truncated
for display.
Resident plugins with an accepted `WorktreeField` contribution and valid caps
may subscribe to `thegn.worktree_scanned`. This host-to-plugin event carries the
changed worktree path and branch. Subscriptions last only for that resident
session and must be re-established after a restart. Pending notifications
coalesce by plugin and worktree; if the bounded writer queue is full or closed,
the notification is dropped and a later changed scan can deliver fresh state.
Other event names are refused as unsupported, and plugins cannot send events to
the host: `emit` is reserved. `io` and `host.value` are also reserved and are
refused before their request payloads or grants are evaluated; an id-bearing
resident request receives a typed `unsupported` response. One-shot output and
notifications have no reply channel. The support table's permitted modes are
empty for all reserved verbs.

Plugin state and views share an 8 MiB per-plugin limit; new state or views are
refused when they cannot fit. No incoming-event retention is promised.

Resident plugin messages use a bounded queue of 1024 messages and 8 MiB per
plugin, and 8192 messages and 32 MiB total. Repeated `update` and `invalidate`
notifications for one surface, and `state.set` for one key, coalesce to the
latest value. At any of these limits, notifications are dropped. Requests
rejected because the inbox is full are queued for a `rate_limited` reply with
`host plugin queue full`, subject to a separate FIFO limit of 1024 pending
rejections per plugin and 8192 total. Once either rejection limit is full,
further requests that need a new pending entry are dropped without a reply.
Rejected replies are delivered on a best-effort basis: a session may close or
its live writer may be full before the reply is admitted.
Saturation logs one `thegn::plugin` warning per plugin per flush. Exit is never
dropped.

`WorktreeField` is also wired for resident, on-demand row-field producers.
It requires `surface:rowfield`; its `caps.field` name uses
`[a-z0-9_-]{1,32}`, and each `update` replaces the field's row values.

The general compositor host accepts `WorktreeField`, `AppTab`,
`StatusBarSegment`, `NotificationSource`, `PaletteAction`, and `IssueProvider`
extension points. `PanelSection`, `SidebarTab`,
`Theme`, `Automation`, `HarnessAdapter`, `ProgramAdapter`, `CiProvider`,
`ForgeProvider`, and `DebugAdapter` are wire vocabulary only there:
`thegn plugin check` rejects them until their host runtime lands. `DataSource`
has a separate, calendar-account-specific command adapter; it is not a general
UI contribution. Native theme files and configured drawer tools are not runtime
plugin surfaces.

THE-107 adopts bounded `SidebarTab`, `Theme`, and plugin key-zone contracts for
future implementation. They are not implemented, so `thegn plugin check`
still rejects `SidebarTab` and `Theme`, and key zones have no runtime
vocabulary. The proposed follow-up changes are `add-plugin-sidebar-tab`,
`add-plugin-theme-contributions`, and `add-plugin-key-zones`. Plugin themes are
complete data-only palettes; plugin keys are declared actions limited to the
plugin's focused sidebar rows. These future review rows and local chords are
distinct from the already-wired resident top-level `AppTab` and `WorktreeField`
row-field seams. The whole UI is not plugin-editable.

The machine-readable source for this classification is embedded in
`docs/api/plugin-api-0.6.json` as `x-thegn-extension-support`; its companion
`x-thegn-host-verb-support` table names verb authority and permitted modes, and
the API version each verb needs (a verb newer than the plugin's declared `api`
is refused as unsupported). `x-thegn-host-call-capabilities` is the exact set
of dispatchable catalog ids; `merge.add` is intentionally absent because the
daemon cannot bind a plugin session to a canonical worktree and branch at the
queue mutation.
The `subscribe` verb requires an accepted resident `WorktreeField` contribution
with valid caps. `io`, `emit`, and `host.value` are reserved; each receives a
typed `unsupported` response only for an id-bearing resident request. A
one-shot process and a notification have no reply channel.
`StatusBarSegment`, `NotificationSource`, and `PaletteAction` accept one-shot
or resident plugins. `IssueProvider` is resident-only because provider calls
need a reply channel. Palette actions and providers are on-demand; status and
notification contributions may also use an interval. Other cadence/mode
combinations fail `plugin check` with an actionable reason.

## App tabs

A resident API 0.4 plugin can contribute an `AppTab` with a `surface` and the
`surface:app` capability. The tab id is `plugin:<plugin>:<contribution>` and
can be selected with `[apps] default_tab` or ordered with `tab_order`. App tabs
are available on both stable and dev channels. An app-tab plugin is resident
third-party code.

Inside a plugin app, your configured quit, detach, palette, and help chords
remain available, as do the Alt tab-switch chords. Other input goes to the app.
Text widgets stop scrolling when their content ends, and table sort direction
restarts when you change the selected column. Plugin app content and
diagnostics rendered by the shared UI engine have terminal controls and bidi or
invisible formatting characters neutralized.
F2 (`plugin-app-drafts`) opens draft recovery and F3
(`plugin-app-requests`) opens request recovery for submissions whose outcome is
unknown. Both actions are rebindable. These chords remain available when focus
is on the masthead or status bar, while editing a panel filter, and while an
inline Files preview is open. F2 and F3 pass through to terminal programs in
the Work tab.

For a resident plugin, set `background = true` and declare the
`background:sync` capability to let a hidden app keep syncing.

## Previewing app plugins

`thegn plugin preview --fixture gallery` renders the bundled widget gallery with the shared app renderer, with no
account, network or plugin process. Add `--headless` for a one-line JSON screen snapshot (`--size COLSxROWS` sets the
geometry), or pass `--fixture <file>` with your own `{"view": ..., "inputs": [...]}` document. `--record <file>` writes a
new owner-only trace (an existing file is never overwritten); only synthetic fixtures recorded with `--include-content`
can be replayed with `--replay <file>`. Input that replay would refuse (a paste over 32 KiB, a function key above F35,
a control-character key) is left out of the trace, with a log warning while recording. If a fixture file in the
current directory is named `gallery`, pass it as
`--fixture ./gallery` to distinguish it from the bundled fixture. Use `--plugin-dir <DIR> --headless [--wait-ms N]` to
preview the first valid view from the resident plugin in DIR; its manifest must declare mode `resident` and an `AppTab`
contribution. The preview grants `surface:app` only, answers plugin requests with `denied`, and reads no secrets, manifest
environment or plugin state. The JSON snapshot includes a `live` object with `plugin`, `surface`, `revision`,
`rejected_views` and `junk_lines`. Without `--headless`, the plugin's views render live in the terminal; keyboard,
paste and resize input is forwarded as `on_event`, and Ctrl+Q closes the preview. A crash keeps the last view visible
with a status note; notes about rejected views or dropped events clear when a
later valid view arrives. Host-call denials wait for writer capacity, and an
exhausted bounded request queue closes the session with a visible failure.
`--wait-ms` applies only to headless previews. A headless crash, timeout or
unclean shutdown exits non-zero; the plugin is stopped and reaped before the
command exits.
`--record <file>` also works with `--plugin-dir`: it writes a new owner-only trace of what the plugin and thegn exchanged,
as metadata only (method name, request id and an error flag per frame, never a payload, and the real session token is not
recorded). A live trace is capped at 8 MiB and 20,000 records, is written even when the preview fails (a crash trace),
cannot be replayed, and is refused up front if the file already exists. Input forwarded from the keyboard is not part of
the trace.

## Provider plugins

A plugin can _be_ a provider: an `IssueProvider` contribution makes the
plugin an issue-tracker backend — the host bridges the issue seam's
operations to it as `provider.call` requests, and its issues join the
panel beside your configured accounts (the contribution's label is the
account name). A plugin declares at most one `IssueProvider` contribution;
`thegn plugin check` reports any further one as rejected. Its contribution
`caps` object may declare `comments` and
`labels`; omitted or `null` caps are all false, and a false-cap optional call
is rejected locally without a `provider.call` round trip. The host uses the
existing issue JSON shapes and maps an RPC `unsupported` reply to the same
typed unsupported behavior. Unanswered calls time out at the plugin's
`timeout_secs` (clamped to 1–3600 seconds with a warning) and surface like any
provider error. Re-invoking a running one-shot reports that the contribution
is already running. `CiProvider`/`ForgeProvider`
are reserved wire vocabulary for the same pattern.

`Automation`, `HarnessAdapter`, and `ProgramAdapter` are also deferred wire
vocabulary. The native automation engine owns rule evaluation; the harness
registry is not open to plugins; and the program selector has no plugin
lifecycle contract. `CiProvider` and `ForgeProvider` remain unsupported because
their selectors cannot choose dynamic plugin providers. All five are rejected
before adapter activation, allocate no adapter-specific resources, and gain no
execution or network authority from their surface capability. An independently
accepted contribution may still use the same plugin process. Each needs an owned
implementation issue, a defined lifecycle/resource/trust contract, and
conformance fixtures before host support can change.

A manifest that is a symlink, or that lists the same capability twice, is
refused. An issue plugin's update reply is checked against the requested
fields. A listing over 1000 rows is reported as partial, and a reply naming
one issue id twice is refused.

The standalone `thegn doctor` does not start resident plugins. Use
`thegn plugin list --json` or `thegn plugin check` to inspect per-plugin
containment; the human-readable plugin list shows trust, validation status,
source, and `gated by`, with a generic containment note. Human-readable plugin
inspection output neutralizes terminal controls and bidi/invisible formatting
in manifest- and plugin-derived text and redacts secret-shaped values. The
human-readable doctor report shows trust and `gated_by`; `thegn doctor --json`
includes per-plugin containment and detailed admission status.

Plugin issue providers are served only by the running UI; the standalone
`thegn issue list --status …` uses only your configured `[issues]` accounts
and names skipped plugin issue providers on stderr. `thegn wt new --from-issue`
also uses only those accounts and names skipped providers when it cannot resolve
the issue because no tracker is configured or the fetch fails.

## Capabilities and host calls

The manifest's capabilities and the plugin's `scopes` gate what the host does for
it over the protocol; the plugin sandbox (below) is what contains the process.
Surfaces require their capability (e.g. `surface:statusbar`),
and `host.call` requests (invoking a host capability like `worktrees.list` by
catalog id) require the exact declared `control:<catalog-id>` capability, a
capability exposed to plugins, and a configured scope that satisfies the
control-API `read`/`write`/`git`/`merge_add`/`exec`/`admin` lattice. `write`,
`git`, and `exec` each satisfy `read`; `git` also satisfies `merge_add`; and
`admin` satisfies every scope check. `merge_add` is the narrow, worktree-bound
remote-enqueue grant, though plugin `merge.add` calls are always refused.
Undeclared means denied, and every denial is audited. `tools.run` is the
current exec-scoped plugin call;
`launch.preset` remains CLI-first and is not advertised to plugins until its
generic control route exists.

`host.call` has its own bounded dispatcher, separate from the resident-message
queue above: at most 64 calls are outstanding across all plugins, with at most
8 per plugin. Calls over either limit get `rate_limited`; a call that runs
longer than 30 seconds gets `timeout`, and a stopped dispatcher replies
`other`. A queued call is skipped if its plugin exits before the call runs. If
the plugin exits before its reply can be delivered, the reply is dropped and
counted as abandoned. Full or oversized reply frames are counted as
undelivered. Dispatcher pressure is warned once per plugin per drain.

## The plugin sandbox

For how plugin grants are admitted, what they do and do not authorize, and
where to inspect the decision, see [[plugin-sandboxing]].

Every plugin without `trusted_native = true` runs sandboxed: under
bubblewrap (`bwrap`), the same sandbox the Lead agent uses, on Linux, and
under a Seatbelt profile thegn generates for that plugin and runs through
`sandbox-exec` on macOS.

- **Filesystem.** Your home directory, thegn's own config, state, data and
  cache directories, the agent harness homes (`~/.claude`, `~/.codex`,
  `~/.pi`), `$XDG_RUNTIME_DIR` and the daemon's control-socket directory are
  hidden. The plugin sees its own directory and its program read-only by
  default, and its `THEGN_PLUGIN_STATE_DIR` read-write. An absolute configured
  `cwd` is also bound read-only. A discovered directory plugin's relative
  `cwd` resolves against its own directory and is bound read-only with it; a
  config-declared plugin's relative `cwd` resolves against the host's working
  directory, where bwrap also binds it read-only while macOS starts there
  without adding a Seatbelt path grant. A
  permitted writable grant can cover the plugin directory or program. An
  `fs` capability names an absolute path: `fs:/srv/notes` (read-only) or
  `fs:rw:/srv/out` (read-write). Ordinary subpaths of your home may be
  granted; a grant covering all of home or an ancestor of home is refused.
  Grants overlapping in either direction with protected thegn, harness or
  control directories are refused. On Linux the host root is read-only by
  default and `/tmp` is private, so readable host paths do not all need a
  grant. On macOS every other path is denied except
  the read-only system paths a process needs to start and run system tools:
  `/bin`, `/sbin`, `/usr` (`bin`, `sbin`, `lib`, `libexec`, `share`,
  `local`), `/opt/homebrew`, `/nix/store`, `/System/Library`, the system
  cryptex and the dyld cache, plus `/dev/null`, `/dev/zero` and the random
  devices.
- **Network.** Denied by default: on Linux the plugin gets a private network
  namespace with only its own loopback; on macOS the profile denies every
  socket connection, loopback included. Declare `network:any` to share the
  host network (on macOS: IP traffic and name resolution; Unix-domain sockets
  stay denied). The sandbox cannot filter destinations, so a `network:<host>`
  capability is refused rather than silently widened.
- **Processes.** Children stay inside the same sandbox, and the plugin cannot
  signal host processes or run a binary outside the paths above. On Linux it
  also runs in its own PID namespace and session and dies with its launcher.
  A `process:` capability is refused.
- **Control.** Its `control:<verb>` capabilities and `scopes` still bound what
  it may ask the host for.

A plugin loads sandboxed without `trusted_native` only when every capability
it declares can be enforced: the host protocol checks `surface:`, `control:`,
`host:` and `background:` (protocol permissions), while the OS sandbox enforces
`fs:` and `network:any`. For instance, `background:sync` takes effect for a
resident plugin when `background = true` and the capability is declared.
thegn refuses the plugin with a message naming the missing piece when the
platform sandbox is missing or cannot start, or when a capability cannot be
enforced. The message also names the escape hatch:
`trusted_native = true` in the user's `[[plugins]]` entry runs the plugin
unsandboxed with your full user authority, as before. A directory plugin
cannot trust itself: `trusted_native = true` in its `plugin.toml` is ignored
and reported as `trusted_native in plugin.toml ignored`; an explicit `false`
produces no such diagnostic.

`thegn plugin list --json` includes per-plugin `containment`; its
human-readable form shows trust, validation status, source, and `gated by`,
then a generic containment note. `thegn plugin check` prints admission or
refusal details and negotiated manifest grants. Its `granted` and `missing`
lists do not report OS enforcement: configured filesystem or network
capabilities can appear under `missing` even when the sandbox can honor them,
and a refused plugin can still show negotiated grants. Invalid and disabled
entries may omit negotiation details. The check runs before launch-time path
validation and environment resolution, so success does not guarantee that the
plugin will start or that its grants are active. The human-readable `Plugins`
section in `thegn doctor` shows trust and `gated_by`; `thegn doctor --json`
includes per-plugin containment and detailed admission status.

Crashed resident plugins restart with backoff (three attempts, then disabled
until a config reload that changes `[[plugins]]` or a read-on-use key). A pending restart is cancelled when the plugin is
disabled, on config reload and on shutdown; restarts wait on one background
timer rather than a thread each. That crash/backoff state is process-lifetime
supervisor state: it is not persisted across a daemon or compositor restart.
After such a restart, the offline `plugin list` command cannot reconcile live
state and reports an enabled plugin as `unknown` with
`live_health = unavailable` until a future attached-snapshot surface exists.
If the plugin host, restart worker, or a scheduled run cannot start, the status
line reports the failure. A restart that cannot be scheduled counts as a failed
restart, so the plugin is disabled after the usual attempts. A scheduled run
start failure is reported once until a run starts successfully. If any enabled
plugin fails validation, no plugin starts and the status line names the first
problem (`thegn plugin check` lists them all).
A failed one-shot run (non-zero exit, timeout, start or protocol failure) is
reported on the status line: every time for a palette action, once per distinct
failure for a scheduled run until a run succeeds. The plugin's stderr is never
shown there; use `thegn plugin check` or debug logging.
Each resident process has its own session generation. After a reload or restart
replaces a process, late events from that old process are ignored, so its exit
cannot stop the new process or schedule another restart.
Resident-plugin stderr is drained and, when debug logging is enabled, written
to the debug log at most 20 lines per second; a line is capped at 512 bytes,
and excess lines are suppressed. thegn keeps the last 8 KiB and line counts
internally; no command shows them yet. On Linux, stopping or timing out a
resident plugin also kills observed descendants it started in a new session,
such as with `setsid`, including those re-parented before cleanup.
A `trusted_native` plugin is _not sandboxed_: treat it like any program you
choose to run. For a non-empty list, `thegn plugin list` ends with a note that
capabilities are not containment; its `--json` rows carry `"containment"`
(`bwrap` or `none`), and `thegn plugin check` prints a `containment:` line for
every plugin.

## Writing one

The wire format and every verb live in the developer docs
(`docs/extending/plugin.md` and `openspec/specs/plugin-api` in the repo).
Start from the example, keep stdout pure JSON, and print one message per
line.
