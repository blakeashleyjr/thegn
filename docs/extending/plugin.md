# Write a plugin

Plugins are out-of-process programs speaking newline-delimited JSON
(`thegn_core::plugin_api`, `openspec/specs/plugin-api`). Any language works;
a POSIX shell script with `printf` is enough.

1. **Manifest**: declared, not printed — a `[[plugins]]` entry or a
   `<config_dir>/plugins/<name>/plugin.toml` with `id`, `name`, `version`,
   `api` (the contract version, currently `"0.6.0"`), `capabilities`
   (`surface:statusbar`, …), `contributions` (extension point + label +
   surface + cadence), `command = ["…"]`, and optional `scopes`, `mode`
   (`one_shot`/`resident`), `timeout_secs` (clamped to 1–3600 seconds with a
   warning). Directory plugins
   default their `cwd` to their own directory. Re-invoking a running one-shot
   reports that the contribution is already running.
   A one-shot executable that is missing at launch, or exits with code 127,
   disables that plugin until config reload; `thegn doctor` reports missing
   configured commands.
   Plugin IDs are 1–64 ASCII bytes from `[A-Za-z0-9._-]`; contribution and
   surface IDs are bounded to 1–128 ASCII bytes from `[A-Za-z0-9._/-]` with
   non-empty segments, and capability IDs use the bounded `kind:target` grammar.
   `thegn plugin check` rejects invalid IDs with bounded diagnostics.
2. **Validate it**: `thegn plugin list` shows what the loader sees;
   `thegn plugin check` negotiates against the host contract and exits
   non-zero on problems. Start from `examples/plugins/hello.sh` +
   `examples/plugins/hello/plugin.toml`.
3. **Lifecycle**: read `activate` / `render` / `on_event` / `deactivate`
   notifications on stdin. A resident plugin can reply to `id`-bearing requests
   with `{"id":n,"result":…}` or
   `{"id":n,"error":{"code":…,"message":…}}`; one-shot output and
   notifications have no reply channel. Send `update` / `notify` / `state.set` /
   `host.call` as you need.
4. **Host calls** require both an exact `control:<verb>` capability declaration
   and a matching `scopes` grant using the control scope lattice —
   `control:sessions.list` plus `read` for `sessions.list`, or
   `control:worktrees.open` plus `write` for `worktrees.open` — and
   exposed predeclared tools need `exec`. Plugin `merge.add` is currently
   refused for every scope because the daemon cannot bind the plugin session
   to a canonical worktree and branch at the queue mutation. `write`, `git`,
   `merge_add`, and `exec` are independent in the control scope lattice;
   `admin` implies every scope there, but does not override the plugin
   `merge.add` refusal. Contribution capabilities do not grant a host-call
   scope. `tools.run` is callable today; `launch.preset` remains CLI-first and
   is not advertised to plugins until it has a generic control route.
5. **Provider plugins**: declare an `IssueProvider` contribution (with
   `capabilities = ["surface:provider"]`), an optional `caps` object, and
   answer `provider.call` requests —
   `{"id":n,"method":"provider.call","params":{"seam":"issues",
"op":"list_issues","args":{…}}}` — with the op's result (the issue
   seam's JSON shapes) or `{"code":"unsupported"}` for ops you don't
   implement. Omitted or `null` issue caps are all false; a false-cap optional
   operation is refused locally and does not round-trip. The contribution's
   `label` becomes the account name in the panel. See the complete
   [tracker-provider recipe](tracker-provider.md).

## Plugin-visible text and localization (API 0.6)

API 0.6 treats plugin-provided labels and content as plain text. This includes
manifest contribution labels, statusbar and palette views, app and row fields,
notification messages, and provider error messages. Plugins are responsible
for choosing and localizing that text before sending it. The host displays the
provided text as text; it does not look plugin strings up in the host's Fluent
catalog or change them when the host UI locale changes. Stable error codes,
IDs, and protocol fields remain machine vocabulary and are not translated.

API 0.6 does not negotiate a locale with a plugin and has no locale-keyed
bundle, key namespace, or host-side translation fallback. A plugin should send
useful default-language text when it has no translation for its own active
locale. Missing optional content remains absent; required labels should always
have a readable default. This behavior preserves the existing string fields
and wire schema. A future locale-bundle contract must use a new negotiated API
version, namespaced keys, an explicit default-text fallback, bounded bundles,
and compatibility behavior for hosts that do not support it; API 0.6 plugins
continue sending plain text unchanged.

The host still applies each surface's existing limits and safety rules. For
example, worktree row fields are sanitized to one line and at most 48 display
columns, while notification text is capped at 1 KiB at the host boundary.
Plugins should keep strings concise because the host lays them out in terminal
cells and may clip them to fit.

## Current host support (API 0.6)

API 0.6 plugins do not acquire model-gateway hooks during an upgrade. There is
no automatic conversion from `[[plugins]]` to gateway hook configuration. Any
future migration must add a separate `gateway_hooks` entry with an explicit
executable, API major, callback class and failure policy, capability, and
granted fields. Review the resulting grant diff before enabling that hook;
omitted grants remain absent. The gateway hook runtime is not currently
available, so this contract does not enable third-party execution.

The checked-in JSON schema carries this same table as
`x-thegn-extension-support`; `thegn plugin check` applies it without launching
the plugin. The table below is generated from `HOST_EXTENSION_SUPPORT` in
`thegn-core`; "Since API" is the plugin API version that introduced the wire
name, not a promise that the host runs it. Regenerate both generated tables
with `THEGN_UPDATE_SNAPSHOTS=1 cargo test -p thegn-core --test plugin_api_wire`.

<!-- BEGIN GENERATED extension-support -->

| Extension point      | State            | Required capability    | Modes              | Cadence             | Owner                                       | Since API |
| -------------------- | ---------------- | ---------------------- | ------------------ | ------------------- | ------------------------------------------- | --------- |
| `WorktreeField`      | wired            | `surface:rowfield`     | resident           | on-demand           | sidebar row fields                          | 0.5.0     |
| `AppTab`             | wired            | `surface:app`          | resident           | on-demand           | plugin app runtime (dev channel)            | 0.4.0     |
| `StatusBarSegment`   | wired            | `surface:statusbar`    | one-shot, resident | on-demand, interval | general compositor statusbar runtime        | 0.1.0     |
| `PanelSection`       | reserved         | `surface:panel`        | —                  | —                   | THE-108                                     | 0.3.0     |
| `SidebarTab`         | reserved         | `surface:sidebar`      | —                  | —                   | THE-107                                     | 0.1.0     |
| `PaletteAction`      | wired            | `surface:palette`      | one-shot, resident | on-demand           | general compositor palette runtime          | 0.1.0     |
| `NotificationSource` | wired            | `surface:notification` | one-shot, resident | on-demand, interval | general compositor notification runtime     | 0.1.0     |
| `HarnessAdapter`     | reserved         | `surface:harness`      | —                  | —                   | add-agent-harness-seam                      | 0.1.0     |
| `ProgramAdapter`     | reserved         | `surface:program`      | —                  | —                   | no accepted runtime owner                   | 0.1.0     |
| `Theme`              | reserved         | `surface:theme`        | —                  | —                   | THE-107                                     | 0.1.0     |
| `Automation`         | reserved         | `surface:automation`   | —                  | —                   | native automation engine; no plugin adapter | 0.1.0     |
| `DataSource`         | separate adapter | `surface:data`         | —                  | —                   | calendar command-account adapter            | 0.1.0     |
| `IssueProvider`      | wired            | `surface:provider`     | resident           | on-demand           | issue provider bridge                       | 0.2.0     |
| `CiProvider`         | reserved         | `surface:provider`     | —                  | —                   | no dynamic CI provider selector             | 0.2.0     |
| `ForgeProvider`      | reserved         | `surface:provider`     | —                  | —                   | no dynamic forge provider selector          | 0.2.0     |
| `DebugAdapter`       | reserved         | `surface:debug`        | —                  | —                   | THE-102                                     | 0.3.0     |

<!-- END GENERATED extension-support -->

The five non-UI adapter contributions have explicit deferred dispositions for
API 0.6. Their wire names remain accepted for forward compatibility, but the
general plugin host rejects those contributions before activation, and both
negotiation and `thegn plugin check` report them as typed unsupported
rejections (`RejectionKind::Unsupported`). The schema snapshot carries the same
decisions as `x-thegn-adapter-dispositions`; the table is generated from
`ADAPTER_DISPOSITIONS`:

<!-- BEGIN GENERATED adapter-dispositions -->

| Extension point  | Decision | Owner issue | Declared capability  | Host-call scopes | Reason                                                                                                                            | Lifecycle and resources                                                                                                             | Trust boundary                                                                                         |
| ---------------- | -------- | ----------- | -------------------- | ---------------- | --------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------ |
| `Automation`     | defer    | THE-200     | `surface:automation` | none             | The native automation engine owns rule evaluation; a plugin trigger and authority model is not defined.                           | Any rejected contribution refuses the enabled plugin before startup; no adapter callback or adapter-specific resources are created. | No plugin grants or execution authority are inferred from the contribution.                            |
| `HarnessAdapter` | defer    | THE-200     | `surface:harness`    | none             | THE-117 established the harness seam, but the runtime registry remains closed to plugins.                                         | Any rejected contribution refuses the enabled plugin before startup; no adapter callback or harness/session resources are created.  | Plugin scope checks do not contain native subprocesses; future adapters need an explicit trust policy. |
| `ProgramAdapter` | defer    | THE-200     | `surface:program`    | none             | No plugin-facing program selection or lifecycle contract is defined.                                                              | Any rejected contribution refuses the enabled plugin before startup; no adapter callback or program process resources are created.  | `surface:program` grants no process-launch authority.                                                  |
| `CiProvider`     | defer    | THE-200     | `surface:provider`   | none             | The current CI selector is closed and cannot select dynamic plugin providers; the CI adapter has no production construction path. | Any rejected contribution refuses the enabled plugin before startup; no provider callback or CI resources are created.              | `surface:provider` grants no network access and does not contain plugin code.                          |
| `ForgeProvider`  | defer    | THE-200     | `surface:provider`   | none             | The current forge selector is closed and cannot select dynamic plugin providers.                                                  | Any rejected contribution refuses the enabled plugin before startup; no provider callback or forge resources are created.           | `surface:provider` grants no network access and does not contain plugin code.                          |

<!-- END GENERATED adapter-dispositions -->

These are compatibility dispositions, not runtime promises. The capability
names are vocabulary only for these rows; they authorize no scopes, callbacks,
cadence, or resource use. Adoption requires a separately owned implementation
issue, a lifecycle and resource contract, a trust review, and conformance
fixtures before changing a row to wired.

AppTab requires API 0.4.0 and a `surface`. An app-tab plugin is resident
third-party code; granting `background:sync` requires `trusted_native = true`.

WorktreeField requires API 0.5.0, a `surface`, and a `caps` object with a
`field` name matching `[a-z0-9_-]{1,32}`; `slot` defaults to `detail` and may
also be `badge`. Resident plugins update the field with `update` params of the
form `{"surface":"…","rows":[{"worktree":"…","text":"…","role":"Good"}]}`.
Each update replaces the complete field value set; an empty `rows` list clears
it. The host sanitises text to one line and at most 48 display columns.

The host verb matrix is also embedded as `x-thegn-host-verb-support`, and the
currently dispatchable catalog ids are in
`x-thegn-host-call-capabilities` (`merge.add` is deliberately absent). The
runtime implements `register`, `update`,
`invalidate`, `notify`, and `state.set` for both modes. `io`, `emit`, and
`host.value` are reserved; an id-bearing resident request receives an
`unsupported` error naming the reserved verb. One-shot output and notifications
have no reply channel. The host does not seed host values. `subscribe`,
`state.get`, and `host.call` require a resident reply/event channel. `host.call`
can reach only non-streaming, non-admin capabilities explicitly listed for the
plugin surface and backed by the generic control route spine; event streams use
the resident `on_event` bridge. In particular, `tools.run` is the current
`exec`-scoped call, while the CLI-first `launch.preset` is excluded.

The affected host verb support rows are:

| Verb         | State    | Authority                                           | Permitted modes |
| ------------ | -------- | --------------------------------------------------- | --------------- |
| `subscribe`  | wired    | accepted WorktreeField contribution with valid caps | resident        |
| `io`         | reserved | none                                                | —               |
| `emit`       | reserved | none                                                | —               |
| `host.value` | reserved | none                                                | —               |

The `subscribe` verb currently accepts only the host-to-plugin custom event
`thegn.worktree_scanned`, and only for a plugin with an accepted `WorktreeField`
contribution whose caps parse successfully. It is valid only for that resident
session and must be re-established after a restart. Its payload contains the
changed worktree path and branch.
Subscriptions do not create a plugin-to-host event channel: `emit` is reserved
until a host consumer exists, which prevents event feedback loops. Delivery is
coalesced per plugin and worktree in a bounded queue; if the queue is full or
closed the event is dropped, and a later changed scan can deliver fresh state.
Other event names fail with `unsupported`; an ineligible subscription fails
with `denied`.

`IoRequest::required_capability` is legacy vocabulary. It has no live
authorization role because `io` is refused before its payload or grants are
evaluated. Enabling I/O requires THE-536's bounded target and operation policy,
egress enforcement through resolution and redirects, budgets and cancellation,
and typed terminal outcomes for performed, denied, unsupported, timed-out, or
cancelled work. The `host.value` verb remains reserved until each value has
defined provenance, initialization, refresh, redaction, and absence behavior.

Plugin scopes and `control:<verb>` capabilities constrain calls made through
the host. The process itself is contained by the plugin sandbox
(`thegn_svc::plugin::sandbox`): on Linux every plugin without
`trusted_native = true` is launched through bwrap using the Lead's mount plan
(`thegn_core::lead_sandbox`); on macOS it runs under `sandbox-exec -p` with a
Seatbelt profile generated per plugin (`sandbox::sandbox_exec_profile`) from
the same mount plan. Both hide `$HOME`, thegn's own dirs, the harness homes and
the runtime/control dirs; the plugin's own directory and program come back
read-only and its state directory read-write. On Linux the rest of the host is
read-only and the plugin gets a private network namespace, PID namespace and
session. On macOS the profile denies by default and grants only those paths
plus read-only system paths (`sandbox::SANDBOX_EXEC_SYSTEM_PATHS`), keeps
signals inside the sandbox, and denies sockets. Plugin cwd and program paths
cannot overlap the hidden control or private directories. A directory plugin
may bind paths inside its own canonical `<config>/plugins/<id>` directory;
this does not expose other private directories. `fs:/abs/path` and
`fs:rw:/abs/path` capabilities grant more paths, and `network:any` enables
networking (IP only on macOS). Admission (`loader::native_trust_refusal`) and
launch (`sandbox::resolve_launch`) both refuse, naming the missing piece and
the `trusted_native = true` escape hatch, when the platform backend is
unavailable (bwrap missing or without namespaces, or a platform other than
Linux and macOS), or for a
capability the sandbox cannot enforce (`network:<host>`, `process:*`, or any
kind other than `surface`, `control`, `host`, `background`, `fs` and
`network`). A launch never falls back to an unsandboxed process.
`trusted_native = true` keeps the unsandboxed launch with the user's full OS
authority.
Each plugin also receives `THEGN_PLUGIN_STATE_DIR`, a private (owner-only)
directory under thegn's state directory (`plugins/<id>`), created before
launch; a plugin whose directory cannot be created safely is refused. Use this
directory for persistent state instead of XDG paths, which untrusted plugins do
not receive; it is the only writable path a sandboxed plugin has by default.

`state.set` keys are limited to 256 bytes, values to 64 KiB and depth 32;
each plugin can keep 256 keys and 1 MiB total state. A rejected state update
keeps the previous value and receives an `invalid` error such as
`plugin quota exceeded: <what> (<size> > <limit>)`.

**Gates:** `docs/api/plugin-api-<version>.json` (a wire change without an
`API_VERSION` bump fails `plugin_api_wire`), `plugin_host_calls_cover_catalog`
(a host verb must exist in the capability catalog), `config_example` if you
add config surface.
