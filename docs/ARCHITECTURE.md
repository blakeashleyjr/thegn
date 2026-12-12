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
   ├─► thegn-media, thegn-metrics, thegn-proc ── per-OS leaf crates (core-free)
   ├─► thegn-voice ── optional CPAL/Whisper leaf; handles owned by voice worker
   ├─► tg-kit + gtui-* ── the embedded-app contract (AppTile) and the Observe app
   ├─► thegn-plugin-ui ── pure widget engine for plugin app tabs (AppView → ratatui buffer;
   │                       input → AppEvent); no I/O
   └─► thegn-plugin-sdk ── plugin-side helper crate (NDJSON framing, session/request correlation, private state,
                           OS credential store); linked by plugin processes ONLY, never by thegn-host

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
`thegn proxy …`; no control-API, gRPC, MCP or plugin door)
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
`thegn-host/src/idle_poll.rs::poll_timeout`. Every off-thread producer (PTY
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

A damage-region compositor (`render_plan.rs` + the `run.rs` render block):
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

The control API (HTTP/WS/SSE + gRPC), the `thegn` CLI control verbs, the MCP
server and plugin `host.call`s are projections of
`thegn_core::capability::CATALOG` — one row per control `Verb`, each with a
stable id, the scope `required_scope(verb)` demands, and the surfaces it is
exposed on. HTTP routes are _built_ from `thegn-svc/src/control/routes.rs`,
and its `API_CALLS` table (`cap`, method, path — pinned against `ROUTES`)
is the generic-client spine: `thegn api list|schema|call` performs any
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
excuse. Each surface's implemented set is one table (`API_CALLS`, `GRPC_CAPS`,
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
MCP/plugin), per-surface `coverage_problems` tests (HTTP, gRPC, CLI, MCP,
plugin), `api_calls_mirror_routes`, `tests/plugin_api_wire.rs` +
`tests/control_schema.rs` snapshots, the `examples/plugins/hello.sh` golden
test, and `thegn plugin check` / `thegn plugin list` in `test/smoke.sh`.

## 7. Configuration

Rust structs are the schema (`schemars` → `thegn config schema`, the strict
validator, the MCP resource). `config/config.toml.example` is hand-authored
prose that documents every key and is the source of the runtime-generated
config-reference help page; schema/example gates keep it from losing keys, and
the reference documents the example's values rather than promising code-default
parity. Trusted configuration is TOML-only: built-in defaults →
`$XDG_CONFIG_HOME/thegn/config.toml` (or `--config`, which changes the path but
not the parser) → the active external profile's
`profiles/<name>/config.toml` → `THEGN_<SECTION>_<KEY>` value overlays →
`--set` values/fragments.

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
sandbox/placement/merge policy (`SECURITY_RELEVANT_ROOTS`, mirrored in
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
`tests/env_overlay_coverage.rs` (every shallow key has an env knob or is
pinned in `test/env-overlay-ratchet.txt`; every knob is exercised),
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
`just sandbox-e2e-db` in `just ci`.

Network: only `network = "none"` is enforced locally (reported offline);
allow/block lists are advisory; no thegn egress datapath exists yet.

The local Unix control endpoint trusts the daemon's effective uid, an owner-only
parent, and the connected peer-uid check; the sandbox control-socket guard
contains it. See `thegn_svc::ipc` and [Daemon and sessions](help/daemon-and-sessions.md)
for the enforced boundary and token-only migration path.

## Adding things

Step-by-step recipes, each ending with the gate that fails if you skip a
step: `docs/extending/`.
