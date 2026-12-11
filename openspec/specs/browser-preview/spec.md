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
credentials.

#### Scenario: Open in the user's browser

- **WHEN** the user invokes the preview open action for an active target
- **THEN** thegn delegates the URL to the existing external-open seam

#### Scenario: No browser identity is imported

- **WHEN** any preview surface is used
- **THEN** no installed-browser profile or OS-keychain material is accessed

#### Scenario: Remote loopback is not presented as client loopback

- **WHEN** the selected worktree is on a remote placement without a
  client-reachable private preview forward
- **THEN** open and copy report that the placement is unsupported and do not
  hand its loopback URL to the client's browser or clipboard

thegn SHALL allow open/copy only while an authorized private forward bound to
the selected placement generation is live.

### Requirement: Private forwards are fenced to a placement generation

thegn SHALL bind each private forward to its worktree and placement generation.
Lookup and stop operations SHALL require both values to match, and expiry SHALL
remove only the matching lease. Preview-owned forwards SHALL be cleaned up with
their preview lifecycle while user-owned forwards remain available. Placements
without a forwarding adapter SHALL return a typed unsupported result.

#### Scenario: A stale generation cannot use or stop a restarted forward

- **WHEN** a worktree restarts on a new placement generation
- **THEN** lookups and stop requests from the old generation do not match the
  new forward

#### Scenario: An absent or expired forward is unavailable

- **WHEN** a forward is missing or its expiry deadline has passed
- **THEN** it is not returned by lookup and expiry removes only that lease

#### Scenario: Preview cleanup preserves a user-owned forward

- **WHEN** a preview generation ends
- **THEN** its preview-owned forwards stop and user-owned forwards remain

#### Scenario: A placement has no forwarding adapter

- **WHEN** a private forward is requested for an unsupported placement
- **THEN** the request returns a typed unsupported status without opening a
  client listener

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
response-size bounds. Completion SHALL return through the normal async result
and waker path, and failure SHALL preserve UI responsiveness.

#### Scenario: Oversized response is bounded

- **WHEN** a preview response exceeds the configured maximum size
- **THEN** the fetch stops at the bound and reports a stable error without
  blocking the event loop

#### Scenario: Disabled preview is idle

- **WHEN** preview support is disabled and no relevant state changes
- **THEN** it performs no periodic preview work
