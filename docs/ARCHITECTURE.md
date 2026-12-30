# thegn architecture

The single source for how thegn is put together and which invariants are
enforced. `AGENTS.md` and `openspec/config.yaml` point here; the behavioural
contracts live in `openspec/specs/<capability>/spec.md`. Each section ends
with the **gate** that fails when the invariant is broken — an invariant with
no gate is a wish, not an architecture.

## 1. Crates and dependency direction

```
thegn-host  ── compositor: tokio runtime, portable-pty, termwiz Surface, chrome,
   │           daemon client/server, CLI verbs, the forge/git handles
   ├─► thegn-svc ── service seams: git (gix → CLI), forge (native GraphQL → gh),
   │      │         CI, issue trackers, calendar, control API adapters,
   │      │         providers, plugin transport
   │      └─► thegn-core ── substrate-agnostic domain logic: config, DB,
   │                        keymap registry, theme, termcaps, sandbox tables,
   │                        seam vocabulary, capability catalog, plugin wire,
   │                        forge/CI models + parsers
   │                          └─► thegn-proto ── the portable wire contract: frame
   │                                codec, control scopes/verbs, capability catalog,
   │                                error taxonomy, terminal snapshots. No database,
   │                                runtime or process code, so every frontend
   │                                (TUI, daemon, native client) links one definition
   ├─► thegn-ui-core ── substrate-free UI logic shared with the native client:
   │                     geometry, the pane tree, the pure render decision
   │                     (`render_plan`), the idle-poll policy, the `Waker` seam
   ├─► thegn-term ── the pane emulator seam (`PaneEmulator`, sole owner of
   │                  `alacritty_terminal`) and the key/paste/mouse encoder a
   │                  frontend without an outer terminal needs
   ├─► thegn-media, thegn-metrics, thegn-proc ── per-OS leaf crates (core-free)
   ├─► thegn-voice ── optional CPAL/Whisper leaf; handles owned by voice worker
   ├─► tg-kit ── the embedded-app contract (AppTile)
   ├─► thegn-plugin-ui ── pure widget engine for plugin app tabs (AppView → ratatui buffer;
   │                       input → AppEvent); no I/O
   └─► thegn-plugin-sdk ── plugin-side helper crate (NDJSON framing, session/request correlation, private state,
                           OS credential store); linked by plugin processes ONLY, never by thegn-host

thegn-client ── reconnecting control client for thin frontends (attach, events,
   └─► thegn-proto   input, resize). NOT a dependency of thegn-host.

gui/ ── a SEPARATE cargo workspace (own Cargo.lock): thegn-gfx (wgpu renderer)
        and thegn-gui (the native client). It path-depends on thegn-proto,
        thegn-term and thegn-client; nothing in the root workspace depends on it.

thegn-proxy ── OPT-IN model-proxy daemon (binary `tgproxy`): the axum I/O shell
   └─► thegn-core   around `thegn_core::proxy`'s pure routing logic. Its own
                    process, NOT a dependency of thegn-host — the AI-free shell
                    never compile-depends on it (see §Background processes).
```

Rules: `thegn-core` never depends on a substrate (tokio, termwiz, portable-pty,
reqwest, axum, alacritty_terminal, gix); each substrate has exactly
the owner crates listed in `crates/thegn-core/tests/crate_boundaries.rs`.
`vt100` and `russh` are banned outright (`deny.toml`) — both are names from
plans that never landed.

termwiz is vendored at `vendor/termwiz` deliberately (THE-681): crates.io is
still 0.23.3 while upstream git is active but unpublished, so thegn owns the
copy and re-evaluates at the next crates.io release (exit condition in
`vendor/termwiz/PATCH.md`). `alacritty_terminal` is a different layer (emulator
grid, not the outer-terminal Surface/input) and not a drop-in replacement.
`portable-pty` is unpatched and its replacement is explicitly deferred, to be
re-evaluated together with termwiz.

The Jobs contract is a separately versioned group of workspace libraries.
`thegn-job-spec` uses `thegn-cas` for snapshot and output identities.
`thegn-lease` defines attempt transitions, and `thegn-guest-proto` owns
the bounded guest wire format. All four build independently of the daemon
and UI. The [Jobs RFC](rfcs/jobs.md) describes their daemon and executor integrations.

The Windows sandbox helper (`thegn-sandbox-win.exe`, WS06) has its own
separately versioned library: `thegn-sandbox-proto` owns the request, probe and
status wire types, the bounded numbered-environment request transport and the
argv quoting that `thegn-core` (lowering) and the standalone helper must agree
on. It is deliberately serde-only — no `cfg` code, no spawn, no threads, no OS
calls — so the helper links it without the daemon and core lowers Windows
sandbox policies into it without Win32 FFI. The helper, not this crate, owns the
exit codes and the AppContainer/Job Object decisions.

`thegn-core` may depend on the `thegn-proc` leaf for bounded process
supervision; it has no core dependency. This is one of the sanctioned
core-to-leaf edges — `thegn-media` and the serde-only `thegn-sandbox-proto` are
the others — pinned in `crate_boundaries.rs`.

`thegn-proto` holds the modules a client must share with the daemon but cannot
take from core, because core links SQLite, tree-sitter grammars and process
supervision and so does not build for a browser or a phone. Core re-exports
each one under its original path (`thegn_core::control_wire`,
`thegn_core::capability`, …), so the split is invisible to existing callers.
`shared_crates_are_wasm_clean` in `crate_boundaries.rs` pins what a portable
crate may depend on; the design record is the openspec change
`add-native-client`.

Native dictation is a default-on host edge (`voice-native`; `voice-metal` is implied on macOS), never
a core dependency. The same binary's private worker owns microphone/Whisper;
the host supervises cancellation/deadlines off-loop and wakes the UI for scoped
partial/final events. HTTP and pinned atomic model acquisition live in services.
The legacy command adapter remains parent-owned, including after native capture,
so killing a native worker cannot orphan its transcriber. Recordings stay in RAM.
Desktop enablement and platform latency/permission evidence remain gated in
[`voice-verification.md`](voice-verification.md); remote bridges omit native features.

**Gate:** `crate_boundaries.rs` (`just test`), `cargo deny check bans`
(`just deps-audit`).

**Background processes (two, both per state dir).** thegn owns at most two
background daemons, each with its listen endpoint as its single-instance lock:
the **pane daemon** (`crates/thegn-host/src/daemon/`, default-on) owns PTYs so
sessions survive UI detach; the **model proxy** (`crates/thegn-proxy`, binary
`tgproxy`, OPT-IN via `[model_proxy]`) is the local dual-protocol model endpoint
— tier routing, ordered failover, cost/budget accounting. The proxy is a
separate process precisely so the AI-free shell never compile- or run-depends on
it: with `[model_proxy]` absent nothing launches, spawns, writes, or renders.
It is live but not part of the stable shell, and the alpha tarball and flake
ship only `thegn` (build `tgproxy` from source; see
`docs/help/ai-usage.md`).
The host supervises it off the UI loop (`model_proxy_daemon.rs`, `core::backoff`
restarts) and projects control through four CLI-only capability rows (local
`thegn proxy …`; no control-API, MCP or plugin door)
(`model_proxy.status/stats/start/stop`). The pure routing logic lives in
`thegn_core::proxy` (95%-gated); the resurrection boundary is firm —
ACP/bouncer/tool-interception, token compression, remote-sandbox tunnels, and
the managed-agent dialer stay excised (removed before the alpha, not reopened by
the proxy).

The in-process host and daemon worker families, their wake sources, visibility
gates, cancellation paths, and event-ingress drain budgets are source-inventoried
in the private dated worker inventory (2026-11). The
performance rules that distinguish admission, coalescing, delivery, idle polling,
and process-wide resource ceilings live in
[`performance-metrics.md`](performance-metrics.md).

## 2. The event loop (no polling when idle)

When idle the loop blocks on termwiz `poll_input(None)` — no tick, no timeout.
While work is already in hand (a dirty frame, queued input, an exhausted
frame budget) it polls with an 8 ms batching timeout; a gate-deferred frame
arms its exact remainder. That decision is the pure function
`thegn-ui-core/src/idle_poll.rs::poll_timeout`. Every off-thread producer (PTY
readers, hydration on `spawn_blocking`, fs-watchers, the 2 s ticker) sends on
a tokio mpsc channel **and pulses the `TerminalWaker`**; the loop drains on
wake. Never put blocking I/O on the loop — and the launch path before the first
frame runs no synchronous subprocess I/O either. The two startup git jobs —
the main-checkout heal (`startup_heal::spawn`, over the launch dir, each
session worktree group and the canonical checkout) and the merge-sweep's repo
root resolve — run off the loop: the heal on its own named `Background`-QoS
thread, the sweep's resolve inside its existing `spawn_blocking` task. The
first successful composed-frame write admits the heal and startup scans. The
initial model hydration waits off-loop on `startup_heal::HealGate` until
healing completes, so a stray `core.worktree` cannot poison a hydration pass.
A heal that changes repository state sends one `RefreshKind::Model` + waker so
the UI converges on repaired state. The remaining sanctioned on-loop subprocess
sites are interactive and post-frame (`git init` on explicit user confirm,
documented at the site) or not the loop at all (`src/cmd/` CLI verbs, work
already inside `spawn_blocking`/threads) — the host `clippy.toml`
`disallowed-methods` gate plus local `#[expect]`s with reasons is the
enforceable form of this rule.

**Gate:** `idle_poll` unit tests; `just lint` asserts exactly one timed
`poll_input` site (`run.rs`) and that every other call is `None` or a
zero-timeout drain; `render_plan::plan` tests lock the render decision
(`Skip` / `Panes` / `Full`); thegn-host clippy.toml disallowed-methods
(blocking child waits) with local expects at sanctioned off-loop sites.

## 3. Rendering and terminal degradation

A damage-region compositor (`thegn-ui-core`'s `render_plan.rs` + the `run.rs` render block):
`full` (geometry), `chrome` (sidebar/panel/bars/overlays/model) and
`dirty_panes` (per-pane PTY content) map to `Skip`, `Panes` (bounded diff) or
`Full`. The frame is always composed in truecolor + Unicode; degradation
happens at two chokepoints — color quantizes truecolor→256→16→mono in
`wire.rs::color_spec`, glyphs swap Unicode↔ASCII via `caps::active_glyphs()`.
Capabilities come from `thegn_core::termcaps` (pure, env-driven, optional
DA/XTVERSION probe) folded with `[theme] color`/`glyphs`.

**Gate:** `test/color-literal-ratchet.txt` and `test/glyph-literal-ratchet.txt`
(no literals outside the chokepoints, shrink-only); `just term-check` (six
terminal environments through `thegn doctor`) in `just ci`.

## 4. Platform code

Per-OS code lives in `thegn-host/src/platform/`, the `termcaps`/`sandbox*`
tables in core, and the per-OS leaf crates (`thegn-metrics`, `thegn-media`,
`thegn-proc`). A `#[cfg(unix|windows|
target_os…)]` anywhere else is debt.

**Gate:** `test/platform-cfg-<crate>-ratchet.txt` ×6 (shrink-only; five detect
inner `#![cfg]` / `#![cfg_attr]` attributes; the thegn-proc ratchet is a line
scan for `#[cfg(` and `cfg!(`);
`test/state-env-<crate>-ratchet.txt` ×3 (tests isolate HOME/XDG and Windows
user-state through `testenv`, shrink-only); `just check-cross`,
`just check-features`, `just check-msrv` in `just ci`; opt-in
`just test-windows-wine` (not in `ci`).

## 5. Provider seams

Every substitutable backend is a _seam_ (`openspec/specs/provider-seams`):

| Seam             | Trait                                                                                                                  | Impls                                                                                      | Selected by                                              |
| ---------------- | ---------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------ | -------------------------------------------------------- |
| forge            | `thegn_core::forge::Forge` (sync)                                                                                      | GitHub: `GithubNative` → `GithubCli` ladder                                                | `[[forges]]` by origin host; GitHub default              |
| git              | `thegn_svc::git::GitBackend`                                                                                           | `GixGit` (native reads) → `CliGit`                                                         | `[git] backend` (`auto`/`gix`/`cli`)                     |
| CI               | `thegn_svc::ci::CiProvider`                                                                                            | GitHub Actions, GitLab CI                                                                  | `[ci] provider` (Drone/Woodpecker/Jenkins/Argo reserved) |
| editor           | `thegn_core::editor::Editor`                                                                                           | template (`[editor] command`) → `[[tools]] editor` → `$VISUAL`/`$EDITOR` → `vi`            | `[editor]`; placement per program or `open_in`           |
| issues           | `thegn_svc::issue::IssueBackend`                                                                                       | Linear, GitHub, Jira, Kaneo                                                                | `[[issue_accounts]]`                                     |
| calendar         | `CalendarBackend`                                                                                                      | ICS, ICS URL, CalDAV, command (plugin)                                                     | `[[calendar_accounts]]`                                  |
| media            | `thegn_media::MediaBackend`                                                                                            | MPRIS, playerctl, mpv, MPD, SMTC, MediaRemote, AppleScript                                 | `[media] backend` (Jellyfin reserved)                    |
| sandbox          | `Backend` - closed `Copy` enum + `BackendProfile` table (not a trait object; see `fix-truth-in-reporting`)             | podman, docker, bwrap, systemd, apple, jobobject, none (reserved: smol, wsl, appcontainer) | `[sandbox] backend` / `backend_chain`                    |
| remote providers | `RemoteProvider` (create/destroy/list) + egress/checkpoints/files sub-traits; exec/proxy/caps via `enum Provider` arms | Daytona, Sprites, VPS (Hetzner/DO), Fly, Machine0, Iroh                                    | `[env.<name>.provider]`                                  |

The shape: **object-safe trait, always** — plain `&self` when every impl is
process-bound (forge, git, CI, editor), `fn m<'a>(…) ->
BoxFuture<'a, R>` when callers are async (control API, issues, calendar,
media, remote providers). Never `async fn` in a seam trait, and never a
hand-written per-method delegation enum — dispatch is `Box<dyn T>` /
`&dyn T` accessors, so a new provider is a registration, not N match-arm
edits. Then: `caps()` ⇔ optional ops defaulting to `Unsupported`, a
`SeamError` that classifies for `Ladder` fall-through
(`Unsupported`/`NotInstalled`/`NotConfigured` fall through; `Auth`/
`NotFound`/`Transient` are final), `Probe` → `thegn doctor`'s Providers
section, and a `config_enum!` kind where every value is implemented or
`reserved` (`config validate` rejects reserved) — or, for
account-shaped seams (issues, calendar), an open `[[…_accounts]]` list whose
factory builds `Some` exactly for implemented kinds. Vendor CLIs are called
only inside their implementation files. Account routers accept
dynamically-provided backends (`push_backend`) — how provider-as-plugin
composes (§6).

Share tunnels (`thegn_svc::share`) are not a seam: `ShareProvider` is a sealed
internal dispatcher over the built-in bore/frp/tailscale/iroh backends, and
share-provider plugins are intentionally unsupported (THE-329).

VPN sidecars (`thegn_svc::vpn`) are likewise not a seam: `VpnProvider` is an
internal dispatcher over the built-in tailscale, headscale, WireGuard, OpenVPN,
NetBird, ZeroTier and custom providers. VPN-provider plugins are unsupported.

**Gate:** `test/forge-leak-ratchet.txt` (4 impl files), `kind_coverage` per
seam, `test/async-trait-ratchet.txt` (**empty and stays empty** — clippy's
`-D warnings` catches a bare `async fn` in a public trait, and the allow
that silences it is a ratchet violation), `thegn_svc::conformance` (probe
shape, reserved reporting, account-factory coverage, determinism),
`registry::probes` in `thegn doctor` (asserted by `test/smoke.sh`).

## 6. External doors: one capability catalog

The control API (HTTP/WS/SSE), the `thegn` CLI control verbs, the MCP
server and plugin `host.call`s are projections of
`thegn_core::capability::CATALOG` — one row per control `Verb`, each with a
stable id, the scope `required_scope(verb)` demands, and the surfaces it is
exposed on. HTTP routes are _built_ from `thegn-svc/src/control/routes.rs`,
and the shared route table (`thegn_proto::for_each_control_route!`), whose
`API_CALLS` projection (`cap`, method, path — pinned against `ROUTES`)
is the generic-client spine and whose rows also generate `ROUTE_TYPES` and
`thegn_client::api`'s typed builders: `thegn api list|schema|call` performs any
routed capability with **no per-verb client code**, `cli_control_caps()`
derives the CLI surface from it, and the control wire types are pinned by
`docs/api/control-v1.json`. `thegn mcp serve --scopes` adds state tools
(`mcp::state::StateRouter`, scope-gated) beside the docs tools. What a
surface does not implement yet is an entry in `SURFACE_GAPS`, which only
shrinks — pinned shrink-only by `test/surface-gaps-ratchet.txt`
(`ratchet_pins_surface_gaps`): adding an excuse fails the build until the file
grows a line, and the terminal state (empty table) is pinned empty. A surface a
capability is _deliberately never_ exposed on (pairing management + shutdown are
HTTP + CLI only) is expressed by narrowing the row's surface set, never by an
excuse. Each surface's implemented set is one table (`API_CALLS`,
`cli_control_caps()`, `MCP_STATE_CAPS`, `plugin_host_call_caps()` — derived from
the catalog) that `coverage_problems` arbitrates; `thegn api coverage` prints
the per-surface ledger (implemented / **stub** / excused / declared — a
routed-but-inert compatibility row carries a `stub` marker so it never reads as
done; the catalog currently has no such rows) and `thegn doctor` the one-line
summary. Plugin `host.call`
dispatches any routed non-streaming plugin row generically through the
`API_CALLS` spine; the event feed is bridged to resident plugins as `on_event`.
Every mutating control call and every auth/scope rejection emits a structured
record on the `thegn::control::audit` tracing target (`thegn_core::control_audit`;
never a token secret).

The CLI's `thegn events tail` is the reference thin client for the streaming
`events.subscribe` projection. It uses the existing discovered Unix socket or
the existing bearer-authenticated TCP endpoint, and accepts only narrowing
filters (`--kinds`, `--session`) plus opt-in bounded-loss signaling
(`--signal-lag`). It has no replay journal: a `lagged` frame or reconnect tells
the consumer to resynchronize through `sessions.list` and `worktrees.list`.
The command is read-only and does not enable the `sessions.input` interlock
(`--allow-session-input`).

**Plugins** speak the NDJSON wire in `thegn_core::plugin_api`, versioned by
`API_VERSION` and pinned by `docs/api/plugin-api-<v>.json`, and are _run_ by
the plugin runtime (`openspec/specs/plugin-runtime`): loader (`[[plugins]]`

- `plugins/*/plugin.toml`), one-shot and resident modes, statusbar/palette/
  notification surfaces, scope-checked `host.call`, and provider-as-plugin —
  an `IssueProvider` contribution is bridged onto the issue seam over
  `provider.call` (`ProviderBridge` correlation + per-plugin timeout) and
  joins every `IssueRouter` beside configured accounts. Nothing plugin-side
  ever touches the idle loop (channel + waker, like every producer).

Plugin app tabs use the adapter in `apps/plugin.rs` and loop glue in
`handlers/plugin_apps.rs`. Reliable app requests are keyed by the resident
`SessionGen`, so responses from an old process cannot complete a new session's
request. Their deadlines are folded into the poll timeout only while a request
is pending; an idle app adds no timer or wake source.

Resident process ownership lives in `thegn-svc::plugin::session`; platform I/O
and child identity operations are confined to `plugin/platform/`. That narrow
service-owned seam is excluded from the platform-cfg ratchet because the host
already depends on svc, so using host process ownership here would create a
cycle. Arbitrary platform cfg growth elsewhere remains prohibited. The host
retains one supervisor across reloads and awaits its receipts outside the UI
loop. Receipts separate leader reaping and pipe settlement from the currently
unproven guarantee of complete descendant containment (THE-154 remains open).

**Gate:** catalog tests (`every_verb_has_exactly_one_row`, admin never on
MCP/plugin), per-surface `coverage_problems` tests (HTTP, CLI, MCP,
plugin), `api_calls_mirror_routes`, `tests/plugin_api_wire.rs` +
`tests/control_schema.rs` snapshots, the `examples/plugins/hello.sh` golden
test, and `thegn plugin check` / `thegn plugin list` in `test/smoke.sh`.

### ControlHandle: the frontend's one door

Every interface (the TUI, the graphical and web clients, the CLI) uses the same
control API, locally and remotely. **Frontend code reaches the service only
through `ControlHandle`** (`crates/thegn-host/src/control_handle.rs`): one
cheap-to-clone handle with typed methods (`sessions`, `open`, `attach`,
`views`, …) and no knowledge of which transport it holds.

- **Two transports, one interface.** _Socket_ wraps `ControlClient` (the local
  daemon's unix socket, or a remote TCP/HTTP origin or Iroh peer with a token,
  chosen by the pure `select_transport` over one parsed remote selection —
  `--connect`/`THEGN_CONNECT` (`origin` or `peer:NAME`), else the
  `THEGN_CONTROL_ADDR` alias — else `[daemon] enabled`).
  _In-process_ is `[daemon] enabled = false`: the same `DaemonService`, built by
  `DaemonService::new_in_process` (`daemon/in_process.rs`) and called directly
  through `ControlApi` as `AuthCtx::local_admin()`. Every in-process call is
  scope-checked and audited as the same record on `thegn::control::audit` that a
  socket local-admin call leaves; nothing asks "am I in-process?" to skip a
  check. There is no second code path.
- **One stream type.** An attach, the event feed and the view stream are all a
  `ControlStream`: frames plus a wake. Both transports feed frames through
  `thegn_proto::attach_stream::StreamState`, so `Hello` first, snapshot then
  deltas, stale-delta discard and lag-then-resnapshot behave identically, and
  the consumer's `thegn_ui_core::Waker` is pulsed only when a frame was queued,
  at most once until it drains (`ControlStream::try_next`). No polling task and
  no timer.
- **Idle.** An in-process service with no subscriber and no call runs no task,
  timer, watcher or forge call; constructing one spawns nothing. Producers start
  only for a subscription and end with it. The control socket that panes see as
  `THEGN_CONTROL_SOCKET` is bound lazily, on the first session open, by the same
  router a daemon's local listener serves.
- **Who may host a service.** Only the terminal UI (`Caller::Tui`) hosts a
  service in its own process or starts the daemon. A command-line verb
  (`Caller::Cli`, the default) uses a service that is already running — the
  socket `THEGN_CONTROL_SOCKET` names, else the daemon — or fails with an error
  that names the fix (`open_for_cli`); it never builds a private, empty service
  that would report "no sessions" while the UI that launched it has ten.
  `thegn views tail` is the reference CLI consumer. Verbs that still call
  `cmd::session::connect` directly are bypasses to migrate as their slice lands.
- **The host's socket is private.** The in-process host binds
  `tui-<pid>-<n>.sock` beside the daemon's canonical socket, never the canonical
  path, so it cannot collide with a daemon or another UI and a pane is never
  handed another process's service. Only the path actually bound is offered to
  panes (`ControlHandle::pane_control_socket`, `None` when the bind failed, which
  is logged once); a dead host's leftovers are swept on the next start. The
  listener refuses `daemon.shutdown`: a program in a pane cannot stop the UI's
  service.
- **Producers have one owner.** `daemon::run` starts the push inbox, pipeline
  retry, pipeline reaper and the daemon-event automation subscription; an
  in-process service starts none of them by default. A migration slice that
  moves one behind the service starts it through
  `ControlHandle::start_producers(&[Producer::…])`, which is idempotent, and
  deletes the UI-side copy in the same change.
- **Version skew.** Sessions outlive upgrades, so the daemon a new UI meets is
  often older. `ControlHandle::features()` reads the service's greeting once per
  connection; `skew(required)` applies the pure `skew_policy` and answers `Ok`,
  `Degraded { missing }` (do without) or `RestartDaemon { missing }` (an
  essential feature, `views.v1`, is absent). The UI shows a restart prompt
  rather than empty chrome.
- **Commands are never silently dropped.** `StreamControl::try_send` coalesces
  consecutive input into one ordered run (refused as `Refused::Full`, not
  dropped, past 4 MiB, and the consumer is woken when room returns), keeps only
  the latest resize, and queues view commands in order up to a bound.
- **Calling from the event loop.** The loop never awaits. It owns a
  `control_handle::loop_adapter::Driver`: `read(key, future)` or
  `mutate(future)` returns a `ReqId` at once and runs the call on the runtime;
  the task sends a `Completion` and pulses the loop's `Waker`; the loop calls
  `drain` on the wake and handles completions like any other channel message.
  A newer read of the same `Key` aborts the older one and discards its result
  (switching worktree never paints the old panel); a mutation is never aborted,
  only its result ignored; a call that ends without an answer is reported
  `Lost`; in-flight calls are bounded. Optimistic UI is `Overlay`: a just-issued
  change shown over the last confirmed view body until a revision newer than the
  mutation's settle point arrives (`observe`), with an age backstop (`expire`)
  that needs no timer. Frontend code calls the service from the loop **only**
  through this adapter; topic changes are not requests but
  `StreamCommand::Views` on the view stream.
- **A wake is never lost.** The consumer's final empty look and the pump's
  enqueue-then-flag are each one critical section of `WakeGate`, so there are
  exactly two interleavings and both wake; the reasoning is in
  `control_handle/stream.rs` and `no_wake_is_lost_across_threads` hammers it
  with real threads.
- **Enforced.** `test/daemon-import-ratchet.txt` pins every non-test host file
  outside `daemon/` and `control_handle*` that imports `crate::daemon::`; it only
  shrinks, and a migrated zone deletes its line (beside the `api-bypass`
  ratchet). `control_handle/parity_tests.rs` runs one script of calls against
  both transports and requires equal results, frames and audit records;
  `control_handle/idle_tests.rs` pins the idle guarantee.

**Gate:** the `control_handle` tests (`just test`), `just lint` (the
`daemon-import` and `api-bypass` ratchets). Migration order and the data each
zone reads: `openspec/changes/add-native-client/api-bypass-inventory.md`.

**Frontend isolation gates (`just lint`, via `just ratchets`):**

| Gate                                                             | Rule                                                                                                                                                                                                                                                   |
| ---------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `crate_boundaries.rs::gui_crates_depend_only_on_frontend_crates` | `thegn-gfx` and `thegn-gui` may depend only on the four shared client crates from the root repo; `thegn-gui` may also depend on its sibling renderer. The check rejects host/core/service/database/git crates and tokio outside the native GUI target. |
| `shared-frontend-io`                                             | Shared crates stay free of tokio, rusqlite, `std::process` and `std::fs`, except the native client module, Unix socket permission checks and test fixtures/snapshots.                                                                                  |
| `gui-direct-io`                                                  | GUI source outside `shell/`, `web.rs` and `live/` does no filesystem, process, socket, HTTP-client or browser fetch/WebSocket I/O.                                                                                                                     |
| `gui-purity`                                                     | App, view, surfaces and UI code do not read clocks, environment or randomness directly.                                                                                                                                                                |
| `gui-route-literal`                                              | `/v1/` URL literals live in `thegn_client::api`; GUI drivers build typed requests there. Production `net/` is scanned; only test files and the conformance fake daemon are not.                                                                        |
| `frontend-db`                                                    | Host frontend code outside daemon/database/CLI maintenance boundaries does not open the state database. This typed gate supersedes the DB matches in `api-bypass`.                                                                                     |
| `frontend-git`                                                   | Host frontend code routes git and provider work through control verbs. This typed gate supersedes git/provider matches in `api-bypass`.                                                                                                                |
| `daemon-import`                                                  | Existing gate: no frontend `crate::daemon::` or `super::daemon::` imports outside the service and ControlHandle. It already covers the requested import pattern.                                                                                       |
| `cli-direct-connect`                                             | CLI verbs open the ControlHandle through `control_handle::open_for_cli`, not session/daemon connectors or direct `ControlClient` construction.                                                                                                         |

The shell ratchets are seeded with today's baseline (RG5, on the gate box):
`frontend-db` 161 files and `frontend-git` 125 (the compositor still opens the
state database and runs git itself: the migration debt, mostly top-level
`crates/thegn-host/src` files and `cmd/`), `gui-purity` 23, `cli-direct-connect`
8, `gui-direct-io` 3, `shared-frontend-io` 3, `daemon-view-timer` 2,
`gui-route-literal` 0. Test files are excluded by path where the scan is
file-level. A baseline is file-granular: a pinned file can gain more violations
unnoticed, so burn the list down rather than treating a pinned file as clean.
Do not run `just ratchet-update` blind: it rewrites every baseline and drops the
reason comments written inside them. The pre-existing `api-bypass` ratchet
remains during migration; `frontend-db` and `frontend-git` provide narrower,
typed replacements for its database and git/provider pattern families.

#### API self-consistency gates

| Gate                   | Rule                                                                                                                                                                                                                                                                                                                                                                                                                                                                 | Enforcement                                                                                                                                                                                                                                                                       |
| ---------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| DTO compatibility      | Replies, frames and bodies tolerate unknown fields and unknown enum values (`Unknown` catch-alls; an unknown scope grants nothing); request DTOs reject unknown fields so a newer client's precondition is never silently dropped. The `deny_unknown_fields` set is pinned by type, mutating request types that still accept unknown fields may only shrink, closed `Deserialize` enums need a reasoned exception, and committed schema required fields cannot grow. | `dto_wire_types_reject_unknown_field_deny_attributes`, `open_request_dtos_only_shrink`, `deserializing_dto_enums_are_open_or_reasoned`, `schema_required_fields_do_not_grow` in `thegn-proto` (`just test`); pins in `test/dto-*-ratchet.txt` and `test/dto-required-fields.txt`. |
| Error-code contract    | Error codes, wire names, HTTP statuses and prose documentation stay aligned; `status_for_code` covers every code.                                                                                                                                                                                                                                                                                                                                                    | `control_error_codes_are_pinned_append_only` in `thegn-proto` (`just test`); `test/error-codes.tsv`.                                                                                                                                                                              |
| Mutation contract      | Every non-read verb (and every read verb with a POST route) has one reviewed row for audit, invalidation topics, preconditions, idempotency, confirmation and duration; unknown values fail, bad values (`idempotent=no`, a `none:` precondition) are accepted and are the to-do list for idempotency keys. The audit column must equal the audit rule.                                                                                                              | `mutating_verb_contract_is_complete_and_resolved` in `thegn-proto` (`just test`); `test/mutating-verbs.tsv`.                                                                                                                                                                      |
| Verb / handle contract | Every control `Verb` has a `ControlHandle` method with a socket arm and an in-process arm that the transport parity script calls, or a reasoned row in the exemption list; a verb that gains a method must leave the list.                                                                                                                                                                                                                                           | `every_verb_is_on_the_handle_on_both_transports_or_exempt_with_a_reason` in `thegn-host` (`just test`); `test/verb-handle-exemptions.tsv`.                                                                                                                                        |
| Feature contract       | Every `.v1` feature advertised by Hello is documented, and every GUI checked feature is advertised by the daemon.                                                                                                                                                                                                                                                                                                                                                    | `hello_features_and_gui_feature_checks_are_pinned_and_documented` in `thegn-host` (`just test`); `test/features.tsv`.                                                                                                                                                             |
| View timer ownership   | View modules do not add independent timers or detached tasks; refresh remains owned by the subscriber-scoped registry pacer.                                                                                                                                                                                                                                                                                                                                         | `test/daemon-view-timer-ratchet.txt` through `just lint`.                                                                                                                                                                                                                         |
| View topic registry    | Every topic sets `user_level` and `time_driven`; timed topics have a refresh arm; registry kinds stay one-to-one with the idle-test inventory and the general idle test remains present.                                                                                                                                                                                                                                                                             | `registry_topics_deliberately_set_policy_and_time_driven_refresh` and `every_registered_view_topic_is_pinned_to_the_idle_test` in `thegn-host` (`just test`); `test/topic-idle-tests.txt`.                                                                                        |

The route catalog, `ROUTE_TYPES`, generated route table and schema already have
separate consistency tests in `thegn-svc`; changes to a route must satisfy each
projection. Source ratchets above intentionally do not infer semantics: DTO
enum exceptions need human reasons, and a source scan cannot prove that a
background timer is actually subscriber-scoped.

## 7. Configuration

Rust structs are the schema (`schemars` → `thegn config schema`, the strict
validator, the MCP resource). `config/config.toml.example` is generated by
concatenating the hand-authored fragments in `config/example/`.
It documents every key and is the source of the runtime-generated
config-reference help page; schema/example gates keep it from losing keys, and
the reference documents the example's values rather than promising code-default
parity. Trusted configuration is TOML-only: built-in defaults →
`$XDG_CONFIG_HOME/thegn/config.toml` (or `--config`, which changes the path but
not the parser) → the active external profile's
`profiles/<name>/config.toml` → frozen `THEGN_<SECTION>_<KEY>` value overlays →
the generic `THEGN__SECTION__KEY` layer (`env_contract.rs`) → `--set`
values/fragments.

A repo-local overlay is the deliberate untrusted exception and may be
`.thegn.toml`, `.thegn.yaml`, `.thegn.yml`, or `.thegn.json`, in that precedence
order. It carries repo-scoped `[sandbox]` (trust-clamped), `[keybinds]`,
`[notifications]`, `[issues]`, the `env` selector, and metrics
detection/refusal data. Unknown keys and malformed values are dropped or
warned on tolerant load so a launch is never blocked; `thegn config validate`
strictly checks the main file, active profile, and selected repo overlay with
file/key context. When candidates are shadowed, the loader warns with paths
only.

**Config admission (THE-505).** Every configured process verb, `open`, and
the interactive launch run on one strictly admitted generation
(`thegn-host/src/config_startup.rs` over `thegn_core::config_admission` and
`config_admission_store`). The process inputs (selected config path, profile
roots, the env keys the mapper reads, `--set`) are captured once; every
non-DB layer is admitted before the state DB is opened; only then is the
admitted `[database]` migration policy installed and the store opened (so a
legitimate older schema still upgrades), and host definitions are captured
strictly from the migrated store. Any failure is a typed hard error before
authority-bearing work starts — the only default is an absent _implicit_
config file. Runtime tuning (`[remote]`/`[network]`) is installed only after
publication. Reload re-admits from the frozen capture off the loop and
publishes by generation CAS; a failed reload keeps the last generation for
display only and the store refuses to authorize any revision until a reload
succeeds. Hydration reads the published snapshot instead of reparsing; the
daemon's per-launch refresh refuses rather than falling back to its boot
snapshot. Source-inspection/recovery verbs (`config show/get/validate/
explain/edit/set`, `automations test`) keep the tolerant display projection
so a broken file can still be diagnosed and fixed; it is never published.

Unknown keys follow a per-call-site policy (`config_validate::UnknownKeys`):
the two admitted configuration layers (main file, selected profile overlay)
refuse an unknown key only under a security-relevant table — one that can
execute, reach a remote, hold or select credentials, gate migrations or set
sandbox/placement/merge/workflow policy (`SECURITY_RELEVANT_ROOTS`, mirrored in
`docs/help/configuration.md`, and kept honest by a schema-derived rot guard
that fails when a new root carries a command/argv, a credential or a
URL/host field) — and warn elsewhere, because one
`~/.config/thegn/config.toml` is shared by builds of different ages. Every
other consumer of the same walk (repo overlay, `host_definition_snapshot`'s
row decoder, any other schema) keeps `UnknownKeys::Reject`; the relaxation
is passed in at the call site, never decided inside the walk. Entries are
SCHEMA property names: `[workspace.<slug>]` is normalized to
`[project.<slug>]` before any walk, so `project` is the protected name. A
typo of a security table refuses through the walk's nearest-key hint. That
also refuses a legitimately new top-level table within the hint's edit
distance of a security-relevant name (`[hosts]`, `[secret]`, `[stat]`, …) —
a typo and a new neighbour are the same shape, so the trade-off is
irreducible; `unknown_key_refuses` documents how to drop it (delete the
top-level branch, keep the nested rule).

Config files are read through bounded opened-file adapters. Linux admits a
resolved regular-file symlink component-wise; on macOS/Windows a _final_
config symlink is resolved with the OS resolver, the resolved ordinary file
is read through the no-follow adapter, and a retarget during the read is
refused (`FinalLinkResolvingReader`). This is observed coherence in a stable
owner-controlled namespace, not a hostile same-UID guarantee. The macOS and
Windows paths are compiled-only from Linux CI.

**Gate:** `tests/config_example.rs` (every key documented; example parses and
validates clean, and the generated reference retains the documented key set),
`tests/env_overlay_coverage.rs` (every key is settable through the generic env
layer or on its deny list; the hand-written overlay is frozen and exercised),
`tests/env_contract_coverage.rs` (every `THEGN_*` name is registered),
`tests/hm_module_drift.rs` (the home-manager module renders only real keys and
offers only accepted enum values), the `config_enum` pinned count, and the
format-specific repo-overlay unit tests. No JSON/YAML reader is added to the
trusted config path.

## 8. Keymap, palette, help

`ACTION_SPECS` (`thegn-host/src/keymap_specs.rs`) is the action registry:
every `Action::key()` id has a spec (label, keywords, default chords, palette
flag); `keymap_merge::collect` folds specs + zone key tables + user rebinds
into the one list `thegn keys list` and the generated keybindings help page
share. The command palette is spec-driven — there are no string-keyed verbs.
Every action id is claimed by a `docs/help/` page that actually mentions it.

**Gate:** `every_action_key_has_a_spec_and_round_trips`,
`declared_default_chords_actually_dispatch`, `every_palette_key_is_an_action`,
the three help ratchets (`test/help-*-ratchet.txt`),
`every_help_page_is_registered`, `cli_help::GROUPS` drift test.

## 9. State

SQLite at `$XDG_STATE_HOME/thegn/thegn.db` (WAL, `user_version`-versioned,
ladder-tested migrations): repos, workspaces, worktrees, PR cache, layouts,
UI state. **git is the source of truth** for worktrees; the forge is the source
of truth for PRs; the DB is a cache + resurrection layer. Ignored `Result`s
on cache writes are the sanctioned best-effort pattern and are marked
`// best-effort:`.

**Gate:** `db_tests` migration ladder; `let_underscore_future = deny`;
`test/ignored-result-ratchet.txt`.

The background disk scan also prunes Cargo fingerprint generations for profiles
measured in that round, plus the active/main checkout even when its size walk is
skipped. `[disk] generation_min_age_days` defaults to 14; the two newest
generations per (package, unit kind) are retained, and older generations are
eligible after the smaller of that configured age and three days. This applies
to active and dirty worktrees too. A running slot or a held `.cargo-lock` still
skips that profile; the existing lock must be acquired nonblocking and held
through pruning. The host removes the fingerprint directory before its mapped
`deps/` and `incremental/` paths. Mapping covers `lib<crate>-<id>` library
outputs plus `<crate>-<id>` dep-info/executable names and package target-name
suffixes. If interrupted, Cargo sees a missing fingerprint and rebuilds rather
than treating a missing output as fresh. This
guarantees only the retention rule; it makes no claim about the rebuild cost of
a mistaken footprint association. Structured per-profile logs keep measured
generation bytes, planned bytes, successfully removed bytes, remaining measured
bytes, and failures separate from whole-`target/` reclamation.

**Known deviations.** Two seams do not have this shape today. The sandbox
seam is a closed `Backend` enum with a `BackendProfile` table rather than a
trait object (WS02 replaces it). The remote-provider seam delegates exec,
proxy and caps through a hand-written `enum Provider` with per-method match
arms (WS08 replaces it). New code must not extend either shape.

## 10. Sandboxing

A worktree's interactive process can run in a container (podman → docker →
bwrap → none, or the Windows/Apple native backends) with the worktree
bind-mounted at its real path so host-side git keeps working; remote
backends run it on another machine. Backend availability is a three-state
probe (present / absent / unreachable) so an undecidable remote halts rather
than silently degrading.

**Gate:** `openspec/specs/sandbox` (59 requirements at `cbf36fe3a`),
`just sandbox-e2e-db` (CI `sandbox-e2e` job; also covered by `just test`).

Network: only `network = "none"` is enforced locally (reported offline);
allow/block lists are advisory; no thegn egress datapath exists yet.

The local Unix control endpoint trusts the daemon's effective uid, an owner-only
parent, and the connected peer-uid check; the sandbox control-socket guard
contains it. See `thegn_svc::ipc` and [Daemon and sessions](help/daemon-and-sessions.md)
for the enforced boundary and token-only migration path.

## Adding things

Step-by-step recipes, each ending with the gate that fails if you skip a
step: `docs/extending/`.
