# browser-preview Specification

## Purpose

TBD - created by archiving change add-browser-preview-loop. Update Purpose after archive.

## Requirements

### Requirement: Preview targets derive from discovered local services

thegn SHALL derive preview candidates from the existing detected-port and
forward state, select a deterministic active candidate, and update the preview
when that state changes without adding an idle poll.

#### Scenario: A development server becomes available

- **WHEN** the existing detector reports a preview-eligible local port
- **THEN** the preview surface exposes its loopback or forwarded URL without a
  second discovery loop

### Requirement: Preview opening delegates to existing placement seams

thegn SHALL open a selected preview in the user's external browser or, when a
terminal preview tool is configured, through the existing ordinary pane/tool
placement mechanisms. thegn MUST NOT embed a browser engine or read, copy, or
decrypt an installed browser's profile, cookies, history, sessions, or
credentials. An unusable `$BROWSER` value SHALL fall through to the OS opener;
an explicit `[forward] browser` remains final.

#### Scenario: Open in the user's browser

- **WHEN** the user invokes the preview open action for an active target
- **THEN** thegn delegates the URL to the existing external-open seam

#### Scenario: No browser identity is imported

- **WHEN** any preview surface is used
- **THEN** no installed-browser profile or OS-keychain material is accessed

#### Scenario: Malformed environment browser falls through

- **WHEN** `$BROWSER` contains an unusable command template
- **THEN** the parse error is logged under a static label and the OS opener is tried

#### Scenario: Placements without a supported transport are not presented as client loopback

- **WHEN** the selected worktree is on a placement with no supported private
  preview transport
- **THEN** open and copy report that the placement is unsupported and do not
  hand its loopback URL to the client's browser or clipboard

#### Scenario: SSH placements open through a private client-loopback forward

- **WHEN** the selected worktree runs on an ssh or mosh placement and the user
  opens or copies the preview
- **THEN** thegn starts (or reuses) one point-to-point `ssh -N -L` forward from
  `127.0.0.1` on the client to `127.0.0.1:<port>` on the workspace host, hands
  out only the client-loopback URL, and carries raw TCP so HTTP, WebSocket
  upgrades and HMR pass unmodified
- **AND** the forward uses no agent forwarding or shared control master, binds
  loopback only, and never enables public sharing
- **AND** the loopback `-L` supplied by thegn remains active under OpenSSH
  option processing with the options thegn supplies; SSH configuration files
  continue to apply, including any forwards they define, and an explicit
  `ClearAllForwardings yes` in user configuration may clear the generated
  forward
- **AND** a preview action is blocked while the selected worktree's placement
  is unresolved or does not match the selected preview

#### Scenario: Forward lifecycle is bound to the placement generation

- **WHEN** the forward child exits (restart or network loss), the placement is
  re-pointed to another target, another worktree asks for the same service, or
  the preview is stopped, disabled, deselected, or the worktree is left
- **THEN** the lookup is a miss, the stale child is killed, and the next open
  starts a fresh forward; user-owned `[forward]` forwards are never touched

#### Scenario: Unsupported providers are reported

- **WHEN** the placement is k8s, a managed provider or agent-only
- **THEN** open and copy report the placement as unsupported and start nothing

The local port prefers the remote port number so dev servers whose HMR client
derives its socket from the page URL keep matching their configured origin. When
that number is taken locally, configure the browser-facing HMR WebSocket port
separately (for Vite, `server.hmr.clientPort`) to the remapped local port if the
client derives another port. Vite's `server.allowedHosts` checks hostnames;
IP addresses are allowed by default, so the forwarded port does not belong in
that setting. Sites that forbid framing are opened top-level, the default.

- **FOLLOW-UP** k8s and provider transports, and a separate-network end-to-end
  HMR run, are not yet covered.

### Requirement: Live app opening preserves its own top-level session

thegn SHALL open the selected development app URL unchanged in an ordinary
top-level page of the external browser by default. App navigation, forms,
cookies, and the app's own hot-reload WebSocket SHALL remain the app's traffic;
thegn MUST NOT proxy or re-render app traffic for this path. Any future
embedded web surface SHALL also offer the ordinary-tab action and MUST NOT make
embedding the only way to open the app. Opening and copying SHALL use the
selected target's source and last known status before re-arming one bounded
probe, and SHALL distinguish a stopped target from one whose reachability is
not yet proven.

#### Scenario: Edit triggers the app's own hot reload

- **WHEN** the user edits a file served by a running development app and the
  app publishes an HMR update
- **THEN** the opened top-level app applies that update over its own WebSocket

#### Scenario: Open reports the last known target state

- **WHEN** the user opens or copies a selected preview target
- **THEN** the action reports the state the user saw, with a
  stopped target distinguished from an unproven one

### Requirement: Diagnostic preview fetch is bounded and credential-free

`preview.fetch` SHALL fetch an explicitly selected preview URL without ambient
cookies or browser identity, off the UI loop, with configured timeout and
response-size bounds. It SHALL require the `exec` scope because loopback
targets can expose services on the daemon host. Lead-confined callers SHALL
not be allowed to invoke it. Completion SHALL return through the normal async
result and waker path, and failure SHALL preserve UI responsiveness.

#### Scenario: Read-only callers cannot fetch daemon loopback services

- **WHEN** a caller with only the `read` scope requests a loopback URL
- **THEN** the control API rejects the request before dispatching it to the
  daemon fetch implementation

#### Scenario: Oversized response is bounded

- **WHEN** a preview response exceeds the configured maximum size
- **THEN** the fetch reads at most `max_body_bytes + 1` bytes to detect
  overflow, then returns the lossy UTF-8 rendering of the first
  `max_body_bytes` bytes with the reply's `truncated` flag set, and does not
  block the event loop

The size limit applies before UTF-8 conversion, which can expand the returned
string beyond `max_body_bytes`.

#### Scenario: Disabled preview is idle

- **WHEN** preview support is disabled and no relevant state changes
- **THEN** it performs no periodic preview work
