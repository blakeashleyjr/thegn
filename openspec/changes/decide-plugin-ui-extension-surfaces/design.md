# Design — plugin UI extension boundary decisions

## Evaluation inputs

## Common evaluation gate

For each surface record: user value, stable identity, negotiation/versioning,
required capabilities/scopes, host-versus-plugin state ownership, placement and
visibility config, render/input budget, failure degradation, accessibility/help,
compatibility, and an explicit reason to adopt, defer, or reject.

## SidebarTab questions

- Is the contribution a whole tab, bounded rows in an existing native tab, or a
  provider whose native host renderer owns the rows?
- Who owns selection, scrolling, row identity, hit actions, narrow layout, and
  user placement/order?
- How do disabled/crashed plugins disappear without corrupting sidebar mode?

Arbitrary retained UI or terminal byte output is never an option.

## Theme questions

- Does a plugin contribute immutable token data, a named theme provider, or
  executable runtime styling?
- How are complete token coverage, contrast audit, terminal capability degrade,
  name collisions, persistence, reload, and untrusted values handled?
- Can equivalent value be served by ordinary user theme files without executing
  a plugin? Prefer the data-only path unless runtime value is demonstrated.

Plugins never supply terminal escape sequences or bypass host token resolution.

## Key-zone questions

- Are plugins allowed only actions inside their own focused surface, or global
  chords? Default evaluation is surface-local only.
- The host owns chord conflict resolution, focus/zone attribution, which-key and
  help projections, dispatch, and user overrides.
- Plugin input maps to versioned plugin action ids, never arbitrary host actions.

## Inventory and evaluation

The inventory at this change's base has two reserved wire names,
`SidebarTab` and `Theme`, but no host runtime for either; their support rows
remain Reserved with `surface:sidebar` and `surface:theme`. Key zones have no
plugin vocabulary, support row, or capability. The loader negotiates the two
reserved names as unsupported; the host renders plugin `View`/`Span`/
`StyleRole` models with semantic styles and does not accept plugin terminal
output. There is no plugin config or contribution schema for these surfaces.
User themes are closed, validated TOML palettes, and configured drawer tools
are not plugin surfaces. The help page states this current boundary, and
there is no runtime contribution path or fixture contract for these surfaces.
The decisions below use those existing boundaries and leave all three
surfaces rejected by negotiation until their implementation changes land.

Each surface is evaluated for user value, ownership, identity and placement,
lifecycle, rendering and input, theme/sidebar limits, capabilities and
resource bounds, localization/accessibility, platforms, and fixtures. The
implementation changes must turn the bounds below into measured limits and
versioned wire contracts before negotiation can change.

## Decisions (owner, 2026-10-20)

| Surface    | Decision | Bounded shape                                                  | Negotiation now       |
| ---------- | -------- | -------------------------------------------------------------- | --------------------- |
| SidebarTab | Adopt    | Host-rendered, bounded plugin rows after native navigation     | Reserved; rejected    |
| Theme      | Adopt    | User-selected, data-only complete palette contribution         | Reserved; rejected    |
| Key zones  | Adopt    | Suggested chords for actions in a plugin's own focused surface | No contract; rejected |

The host support matrix in `docs/extending/plugin.md` is the current contract:
the two enum values remain Reserved and key zones remain absent. `thegn plugin
check` rejects the reserved points; this adoption records a future boundary and
does not make them usable in API 0.6.

## Proposed wire shapes and fixed bounds

These proposals belong to three separate implementation changes. They do not
change API 0.6 or runtime negotiation here. Identifiers are ASCII and
case-sensitive. Contribution and surface IDs use the existing 1–128-byte
routing grammar `[A-Za-z0-9._:/-]`, with separators `.`, `:`, `/`, and `-`
forbidden at either end; contribution and surface IDs additionally forbid `:`.
Separators divide non-empty segments, so adjacent separators are invalid;
underscores are ordinary identifier characters. The plugin namespace uses the
manifest's stable plugin ID. New
row and action-local IDs use `[a-z0-9][a-z0-9_-]{0,63}`. Duplicate
fully-qualified IDs are rejected; a plugin cannot claim native IDs or another
plugin's namespace.

- **Sidebar:** a `SidebarTab` manifest contribution declares `id`, `label`,
  `surface`, `cadence`, and an `actions` array of `{id, label}` declarations;
  its matching `surface:sidebar` grant is required. Mode is declared by the
  plugin manifest (`one_shot` or `resident`), not per contribution. The
  contribution ID is the stable section identity. Each row action references
  one of these declared action IDs. A snapshot is
  `{"schema":1,"surface":"<surface-id>","contribution":"<contribution-id>","rows":[{"id":"<slug>","label":"…","view":<View>,"badge":"…","action":"<action-slug>"}]}`.
  `view` uses the existing semantic `View` shape constrained to one effective
  row; `label` is required and capped at 128 UTF-8 bytes, `badge` is optional
  and capped at 32 bytes, and `action` is optional and one-shot rows must omit
  it.
  Row IDs become
  `plugin:<plugin-id>:<contribution-id>:<row-id>`; the exact ID stored in the
  user's sidebar order list is `plugin:<plugin-id>:<contribution-id>` (the
  section ID, without a row suffix). Action IDs become
  `<plugin-id>.<action-id>`, and must be declared by that plugin. A plugin may
  publish at most 32 rows, a 128-byte UTF-8 label and a 32-byte UTF-8 badge per
  row; a snapshot is capped at 16 KiB. Rows occupy one line and clip to
  available cell width. Narrow layouts hide badges before labels; rail mode
  omits plugin rows. Native navigation stays first. Plugin sections follow
  manifest order, with plugin ID ascending as a deterministic tie-breaker;
  rows follow snapshot order. A host-owned ordered list of
  fully-qualified contribution IDs may reorder plugin sections after native
  navigation; stale entries are ignored with a diagnostic. Plugins cannot
  persist sidebar mode.
- **Theme:** a `Theme` manifest contribution declares `id`, `label`, `surface`,
  and `cadence`; its matching `surface:theme` grant is required. Mode is
  declared by the plugin manifest. The manifest `contribution.id` is the
  stable theme slug and identity. A contribution is
  `{"schema":1,"surface":"<surface-id>","contribution":"<contribution-id>","theme":<UserTheme>}`, using the
  closed version-1 `UserTheme` shape (`version`, `meta`, `colors`, and `hues`)
  with unknown fields rejected. The host requires complete token coverage,
  applies local importer validation and the contrast audit, rejects terminal
  escape/control data, and caps the serialized contribution at 64 KiB. The
  host ID is `plugin:<plugin-id>:<contribution-id>`; `meta.name` is only the
  display name and the plugin ID is provenance. Two plugins or contributions
  may share a display name; names do not participate in identity, admission,
  collision checks, or saved selection. Collisions with local or built-in
  stable IDs are rejected. Arrival or update never changes the selected theme.
  If a configured plugin theme is unavailable at startup, keep the configured
  ID and temporarily render the default preset with an unavailable status;
  restore the configured theme if it becomes available. Only explicit user
  selection changes the saved choice. If an already-selected theme is removed
  or becomes incompatible in a running session, persist selection of the
  default preset and show a status message. Live reload consumes only a newly
  validated plugin snapshot; the host never writes plugin data into the local
  theme store.
- **Key zones:** a `KeyZone` manifest contribution declares `id`, `label`,
  `surface`, and an `actions` array of `{id, label, zone, chord}` declarations;
  the plugin manifest must declare resident mode and the matching
  `surface:keyzone` grant is required. A declaration is
  `{"schema":1,"surface":"<surface-id>","contribution":"<contribution-id>","actions":[{"id":"<action-slug>","label":"…","zone":"sidebar:<contribution-id>","chord":"<host-keybind-chord>"}]}`.
  Sidebar is the only adopted focus zone. `statusbar:<contribution-id>` is
  excluded because statusbar segments currently project only a label and view
  and have no focus lifecycle. The zone must name a declared `SidebarTab`
  contribution from the same plugin; therefore the key-zone issue depends on
  delivery of `add-plugin-sidebar-tab` before its sidebar-row fixture can run.
  Action IDs resolve as `<plugin-id>.<action-id>`; chords use
  the existing host keybind parser and formatter. A plugin may declare at
  most 32 actions and the declaration is capped at 8 KiB. User bindings take
  precedence, then native bindings, then plugin suggestions. Conflicting
  suggestions stay unbound. Remaining suggestions sort by plugin ID then
  action ID. A user override may bind a declared fully-qualified action ID and
  replaces its suggested chord only after the host rejects reserved chords.
  The reserved escape, focus/navigation, quit-kill, detach, and other safety
  chords are vetoed for both plugin suggestions and user overrides of plugin
  actions. Global and pane zones are not valid values.

Each surface requires `surface:sidebar` or `surface:theme`; key zones require
`surface:keyzone`. The additive wire variants are `ExtensionPoint::SidebarTab`
and `ExtensionPoint::Theme` (already reserved in API 0.6) plus
`ExtensionPoint::KeyZone` (new). Each child adds its `ExtensionPoint` to the
manifest schema and support matrix, and requires API 0.7.0 or later with
the same major version. A 0.6 or older host rejects a manifest requiring 0.7;
a 0.7 host refuses an unsupported contribution with a typed `unsupported`
result and preserves existing 0.6 behavior.
Each update repeats the declared `surface` and `contribution` IDs, which the
host matches to the manifest before accepting the payload. These grants authorize only their declared
contribution and imply no host-call scope, filesystem, network, or subprocess
authority. Use the existing process sandbox, execution timeout, message queue,
and dispatcher rate limits, applying the per-snapshot caps before retaining
contribution state. Malformed, over-limit, duplicate, conflicting,
or incompatible data yields a typed refusal, a plugin-scoped warning, and an
audit event without preventing other plugins or native UI from rendering.

The initial payload for a one-shot `SidebarTab` or `Theme` is one JSON object
on stdout with the fields above; one-shot plugins cannot declare actions on
sidebar rows, because their stdin is closed and they have no reply channel.
Resident plugins send an initial `update` notification immediately after
`activate`, and subsequent updates use the same fields in `params`: sidebar
uses `{"surface":"…","sidebar":{"contribution":"…","rows":[…]}}`,
theme uses `{"surface":"…","theme":{"contribution":"…","theme":…}}`,
and key zones use
`{"surface":"…","key_zones":{"contribution":"…","actions":[…]}}`.
The resident sidebar's `action` value names a manifest-declared action. On row
activation the host sends a reliable `on_event` request with
`{"kind":"SidebarAction","payload":{"surface":"…","contribution":"…","row_id":"…","action":"<plugin-id>.<action-id>"}}`;
the plugin replies through the normal result/error envelope. A resident-only
key chord sends the same event kind with `row_id` and `action`; for key-zone
dispatch, `row_id` is the selected row's stable local ID. One-shot rows are
informational and never activate. Key-zone declarations and updates are
resident-only because dispatch requires a live reply channel.

Initial contributions are validated before display. A resident update atomically
replaces the prior snapshot only after full validation; an invalid update is
refused and the last valid snapshot stays visible. On config reload, keep the
last valid snapshot visible while revalidating it against the new configuration
and grants; if it fails, remove it and its bindings. During plugin restart,
keep the last valid resident snapshot visible until the restarted process either
publishes a valid initial snapshot or exhausts restart attempts; then remove
the stale snapshot and bindings. No persisted contribution cache is replayed
across host restart. When a valid sidebar update removes the selected row,
select the nearest remaining row by prior order, or native navigation if none
remain, and restore focus there. Removing a key-zone action removes its binding
and help entry in the same atomic update. Theme startup fallback and persistent
user-choice changes follow the rules in the Theme section above. Plugin removal
removes its data and bindings immediately. Every supported platform uses the
same semantics.

All three surfaces adopt THE-51's plugin-owned plain-text contract: no API 0.6
locale negotiation; each user-visible string carries a readable default string
and the host treats it as literal text, never as a translation key. If the
plugin has no translation for its own locale, it sends that readable default.
A future locale negotiation protocol is a separate prerequisite only if plugins need
host-locale variants; it is not required to ship this default-text contract.
Before rendering or diagnostic output, the host rejects C0/C1 controls,
terminal escape, and Unicode bidirectional formatting/isolate controls
U+202A–U+202E, U+2066–U+2069, U+200E, and U+200F in sidebar labels,
badges, action labels, and theme `meta.name`/description. Diagnostics quote and
escape rejected values;
accepted text is otherwise preserved. The host never displays rejected text
unchanged. For accessibility, the host exposes the row label as its accessible
name and announces a badge as supplementary status; key help and key names
remain host-localized, while action labels use the same plugin-owned default.

### SidebarTab — adopt

- **User value and example:** A project review plugin can show a short,
  changing queue of review items with status badges and activate a declared
  plugin action for a selected item. A statusbar segment or a panel section
  cannot provide a navigable sidebar list with host-managed selection and
  focus restoration.
- **Ownership and placement:** The host owns the sidebar mode, section,
  geometry, selection, scrolling, hit targets, truncation, and focus
  restoration. The plugin supplies row data only. Rows appear in a dedicated
  plugin section after native navigation; they never replace or reorder
  native navigation. Persisted sidebar mode and placement remain host-owned.
- **Identity and ordering:** Each row has a stable, plugin-namespaced element
  id; each activation names a declared `<plugin-id>.<action>` id. The host
  assigns row order within the plugin section and applies any user ordering
  override after native navigation. Duplicate ids are rejected, and plugin
  ids cannot claim another plugin's namespace or native ids.
- **Lifecycle and cache:** Keep the last valid rows during resident restart and
  config revalidation; replace them only with a fully validated update. Invalid
  updates preserve the last valid rows. Remove rows and bindings after failed
  revalidation, exhausted restart, plugin removal, or API incompatibility. If a
  valid update removes the selected row, select the nearest remaining row, or
  native navigation when none remain, and restore focus there. Preserve sidebar
  mode and other plugins' rows.
- **Rendering and keyboard:** The host renders the existing semantic
  `View`/`Span`/`StyleRole` model, with an optional badge. No ANSI stream,
  arbitrary widget tree, or replacement chrome is accepted. Keyboard input
  changes host selection; activation emits only the row's declared action id.
  Escape, focus, and safety chords stay host-owned.
- **Theme boundary:** Row styles are semantic roles resolved by the host's
  currently selected theme. A sidebar contribution cannot add tokens, select
  a theme, or bypass host contrast and terminal-capability resolution.
- **Bounds and capability:** Require `surface:sidebar`; enforce the fixed row
  count and byte limits above, then adjust them only through a measured
  rendering and memory budget. Excess or malformed content receives a typed
  refusal and an audit event. Use the existing plugin queue, rate limits,
  resident/one-shot admission, sandbox posture, and audit machinery; this
  surface grants no subprocess, filesystem, or network authority by itself.
- **Localization and accessibility:** Use the THE-51 plain-text contract and
  required readable default; no API 0.6 locale negotiation. Apply the shared
  control and bidi rejection rules before accessible exposure. The host exposes
  semantic text and focus state to its accessibility path; plugins do not
  supply terminal control sequences.
- **Platforms and fixtures:** Keep the same row, ordering, and activation
  contract on every supported platform. The implementation change needs
  unit fixtures for valid/over-limit/duplicate rows and action ids, visual
  fixtures for narrow and wide sidebars, and an end-to-end fixture proving
  activation and crash/removal preserve sidebar mode and focus safely.

### Theme — adopt

- **User value and example:** A design-system plugin can offer a complete
  palette derived from a project's design tokens, with provenance, through
  the normal theme picker. This adds a selectable palette tied to plugin
  output; statusbar, panel, and palette-action seams cannot contribute a
  validated complete theme. Ordinary theme files remain the right choice for
  static palettes.
- **Ownership and placement:** The host owns theme selection, persistence,
  palette resolution, contrast auditing, terminal-capability degradation,
  and live reload. The plugin supplies immutable data and cannot apply a
  theme or change native chrome directly.
- **Identity and ordering:** A contribution is named
  `plugin:<plugin-id>:<contribution-id>`, where the stable manifest field
  `Contribution.id` supplies the slug. Display names may collide; identity,
  admission, and saved selection never use localized `meta.name`. The user's
  normal theme selection takes precedence over plugin arrival or update, and a
  plugin contribution is never auto-applied.
- **Lifecycle and cache:** Validate a complete contribution before exposing
  it. Preserve the latest valid palette through resident restart and config
  revalidation; invalid updates preserve that palette, while failed
  revalidation, exhausted restart, removal, or incompatible API version
  removes it. If a configured plugin theme is unavailable at startup, render
  the default temporarily while keeping the configured ID. If a selected
  theme disappears during a running session, change the saved selection to
  the default preset and show a status message.
- **Rendering and keyboard:** Contributions use the closed `UserTheme`
  palette shape and the existing token-resolution path. No executable
  styling, raw color escape sequences, partial palette, or alternate
  renderer is allowed. Selection and keyboard behavior stay in the host's
  normal theme flow.
- **Sidebar boundary:** A plugin theme appears only as a choice in the host's
  normal theme picker; it cannot add, remove, order, or style sidebar rows
  independently of the selected host palette.
- **Bounds and capability:** Require `surface:theme`; apply the theme
  importer's completeness and contrast rules, terminal-capability token
  degradation, and a size cap no larger than the existing 64 KiB theme-file
  limit. Invalid or oversized data receives a typed refusal and audit event.
  Use existing plugin queue, mode, sandbox, and audit machinery; this
  capability grants no process or I/O authority by itself. Show the
  contributing plugin as provenance in the picker and selected-theme
  status.
- **Localization and accessibility:** Use the THE-51 plain-text contract and
  required readable default; locale negotiation is not part of API 0.6.
  Apply the shared control and bidi rejection rules to metadata before display.
  Contrast and
  capability degradation are evaluated by the host and must remain legible
  across supported terminal color levels.
- **Platforms and fixtures:** Use the same palette validation and selection
  behavior on every supported platform. The implementation change needs
  unit fixtures for missing tokens, invalid contrast, oversized and
  colliding names, visual fixtures across terminal color capabilities, and
  an end-to-end fixture for user selection, reload, provenance, and removal
  fallback.

### Key zones — adopt

- **User value and example:** A plugin that owns a focused review sidebar can
  suggest `n`/`p` actions for next/previous review item while that surface is
  focused. A global palette action cannot express a chord active only in that
  plugin surface, and a statusbar action has no focused-surface key zone.
- **Ownership and placement:** The host keymap owns chord conflict
  resolution, focus and zone attribution, which-key/help projection,
  dispatch, and user overrides. The plugin declares versioned action ids and
  suggested chords only for its own focused sidebar rows. Ordering follows
  host keymap precedence and explicit user
  overrides; plugins cannot reorder or replace host bindings.
- **Identity and conflicts:** Actions use stable `<plugin-id>.<action>` ids
  and a versioned declaration. Suggested chords are scoped to the declaring
  plugin surface. Duplicate action ids are rejected. A chord that conflicts
  with a host or user binding remains unbound and is reported; it never
  shadows that binding. Conflicts are compared after chord normalization by
  the host keymap resolver within the same active zone. Reserved escape,
  focus/navigation, quit-kill, detach, and safety chords are vetoed before
  conflict resolution for both suggestions and user overrides of plugin
  action IDs.
- **Lifecycle and cache:** The host validates declarations at plugin load
  and config reload, and caches them only for the current plugin/API
  version. A valid update atomically replaces the declaration; an invalid
  update preserves the prior declaration. Keep bindings during resident
  restart and config revalidation, then remove them after failed revalidation,
  exhausted restart, plugin removal, or incompatible API version. Removing a
  binding also removes its help projection without changing host or user
  bindings.
- **Rendering and keyboard:** The host renders key hints in its existing
  help and which-key surfaces. Dispatch sends only a declared semantic
  plugin action/event. No unrestricted interception of pane or global
  keystrokes is permitted; escape, focus, and safety chords can never be
  bound by a plugin.
- **Theme boundary:** Key hints use host-rendered semantic roles and the
  active host theme. A plugin cannot provide colors, tokens, or terminal
  styling through a key-zone declaration.
- **Sidebar boundary:** A sidebar key zone may operate only while its own
  plugin rows are focused; it cannot replace native navigation, change
  sidebar geometry, or act on another plugin's rows.
- **Bounds and capability:** Require a distinct key-zone capability, named by
  the implementation change. Apply existing
  plugin queue, rate, mode, sandbox, and audit limits; invalid declarations
  and conflicts receive typed refusals and audit events. The capability
  grants no subprocess or I/O authority by itself.
- **Localization and accessibility:** Use the THE-51 plain-text contract and
  required readable default for action labels, with no API 0.6 locale
  negotiation. Apply the shared control and bidi rejection rules. Help and
  which-key output are host-localized; plugins provide semantic labels, not
  terminal sequences.
- **Platforms and fixtures:** Keep conflict, focus, and dispatch semantics
  consistent on every supported platform. The implementation change needs
  unit fixtures for versioning, invalid ids, reserved chords, host/user
  conflicts, and overrides; visual fixtures for help/which-key projection;
  and an end-to-end fixture proving a chord works only while its owning
  surface is focused and is removed on plugin failure/removal.

## Proposed wire and schema changes

These are planned additions for three separate implementation changes; this
decision change makes none of them.

- **SidebarTab:** manifest declarations use the existing `SidebarTab`
  extension-point variant, an ASCII contribution `id`, display `label`,
  declared `surface`, an on-demand or interval cadence, and an `actions` list
  of stable `{id, label}` entries. Plugin-level mode is `one_shot` or
  `resident`. Require `surface:sidebar`. A one-shot's stdout initial
  object is `{"schema":1,"surface":"…","contribution":"…","rows":[…]}`;
  resident initial and later notifications use the `update` method with
  `params.surface` and `params.sidebar = {contribution, rows}`. Both validate
  against the declared IDs and fixed caps above. Only resident rows may name
  actions. Activation is a reliable `on_event` request with
  `kind = "SidebarAction"` and payload fields `surface`, `contribution`,
  `row_id`, and the fully qualified `action`; the plugin answers via the
  standard result/error response. One-shot rows are read-only because stdin is
  closed. Host APIs older than 0.7 reject the required API version; API 0.7+
  peers without this manifest point refuse it as unsupported.
- **Theme:** manifest declarations use the reserved `Theme` extension-point
  variant with `id`, `label`, `surface`, and cadence; plugin-level mode
  determines whether the initial snapshot is one-shot or resident; require
  `surface:theme`. A one-shot stdout object and resident `update` notification
  carry `schema`, `surface`, `contribution`, and the complete `theme` object
  described above. Theme identity is always `plugin:<plugin-id>:<contribution-id>`;
  `meta.name` is display-only. Use API 0.7+ negotiation. An older host rejects
  API 0.7 and a newer host that lacks the point refuses/skips only that point.
- **Key zones:** add `ExtensionPoint::KeyZone`; declarations require resident
  mode, `surface:keyzone`, a `surface`, and a declared same-plugin SidebarTab
  dependency. The initial and replacement `update` notification carries
  `params.surface` and `params.key_zones = {contribution, actions}`, where each
  action has `id`, readable `label`, `zone = "sidebar:<contribution-id>"`, and
  normalized host chord text. There is no one-shot mode. The host advertises
  the point only at API 0.7+, and the feature depends on delivery of
  `add-plugin-sidebar-tab`; older hosts reject API 0.7 and newer hosts that do
  not implement `KeyZone` reject that contribution as unsupported.

Each child change must specify typed negotiation refusals and bind its
declared modes/cadences to existing queue and audit limits. Until each child
lands with runtime negotiation, documentation, snapshots, and tests together,
`SidebarTab` and `Theme` remain Reserved and key zones remain absent; all are
rejected by negotiation.

The sandbox policy remains the existing plugin launch policy on every
platform: Linux uses its configured bwrap isolation and macOS uses its
Seatbelt profile; if the required backend is unavailable, untrusted launch is
refused. Other platforms without a supported backend also refuse untrusted
launch. A user may explicitly grant `trusted_native = true`, which bypasses
the sandbox and gives the process the user's full OS authority; surface grants
do not imply that trust grant. This policy applies equally to these proposed
surfaces.

## Output

This record answers the THE-107 questions and publishes the owner decision.
Adopted surfaces receive separate OpenSpec implementation changes; deferred
and rejected surfaces remain negotiation failures. Nothing here duplicates
THE-108 PanelSection behavior. No public documentation may claim that the
whole UI is plugin-editable.
