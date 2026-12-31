# Native Client

## ADDED Requirements

### Requirement: The terminal UI can connect to a scoped remote daemon

The terminal UI SHALL accept `--connect <origin>` and `THEGN_CONNECT` as
remote daemon origins, with the command-line value taking precedence. It SHALL
authenticate with `THEGN_CONNECT_TOKEN` or the protected file named by
`THEGN_CONNECT_TOKEN_FILE`. An explicit remote origin MUST NOT fall back to a
local daemon or in-process service when authentication or connection fails.

#### Scenario: A scoped token connects the terminal UI

- **WHEN** the user starts the terminal UI with a reachable origin and a token
  scoped for its requested operations
- **THEN** the TUI uses that remote daemon through the control API

#### Scenario: Remote authentication fails

- **WHEN** the origin is explicit and its token is missing, invalid or lacks a
  required scope
- **THEN** the TUI reports the failure and does not connect to a local service

#### Scenario: No remote selection is provided

- **WHEN** neither `--connect` nor `THEGN_CONNECT` names an origin or peer,
  and the `THEGN_CONTROL_ADDR` + `THEGN_CONTROL_TOKEN` alias is unset
- **THEN** the TUI follows its configured local daemon or in-process route

### Requirement: The terminal UI resolves one remote selection for panes and views

The terminal UI SHALL resolve its remote selection once per process, before the
terminal enters the alternate screen, with this precedence: `--connect`, then
`THEGN_CONNECT`, then the `THEGN_CONTROL_ADDR` + `THEGN_CONTROL_TOKEN` alias.
The value `peer:NAME` SHALL select the direct Iroh peer profile `NAME` saved by
`thegn pair direct redeem`, using the profile's endpoint and token. A profile
whose token reference is not keyring- or file-backed (for example `env:`) MUST
be refused. Panes and the view stream MUST use the same resolved selection.

#### Scenario: A saved Iroh peer is selected

- **WHEN** the user starts `thegn --connect peer:NAME` and a valid profile
  `NAME` exists
- **THEN** panes and the view stream both reach that peer over Iroh

#### Scenario: A peer profile cannot be used

- **WHEN** the profile is missing, malformed, or stores an `env:` token
  reference, or the build lacks the Iroh transport
- **THEN** thegn exits before the UI opens with an error naming the peer and
  the fix

#### Scenario: A remote service lacks the view features

- **WHEN** the selected remote service does not advertise `views.v1` or
  `sidebar.v1`
- **THEN** the TUI refuses the view stream with a message naming each missing
  feature and the thegn version the server needs
- **AND** it checks again on a 30 second timer, so it connects once the server
  offers the features

### Requirement: The terminal UI reports an ended view stream

While any view topic is wanted, the terminal UI SHALL show a status-bar banner
whenever its view stream has ended, and SHALL clear it when a new stream is
connected. A configuration diagnostic MUST stay visible beside that banner. A
lost transport or a sequence gap MUST reconnect at once and say so. A clean end
MUST be retried on a 30 second timer, and the retry MUST be cancelled when no
view topic is wanted any more. A protocol failure, or a policy close other than
a revocation, MUST show its own message and MUST NOT be retried on the timer. A
close for a revoked or expired credential MUST NOT be retried automatically,
neither on the timer nor by a configuration reload.

#### Scenario: The service closes the stream

- **WHEN** the service ends the view stream with a normal or going-away close
- **THEN** the TUI keeps the last data, shows that the views are disconnected,
  and retries on the timer

#### Scenario: The connection is lost

- **WHEN** the view stream's transport drops
- **THEN** the TUI shows that it is reconnecting before the first attempt ends

#### Scenario: The credential is revoked

- **WHEN** the service closes the view stream because the pairing was revoked or
  expired
- **THEN** the TUI says that access was revoked and to re-pair
- **AND** a later configuration reload neither reconnects nor replaces that
  message

#### Scenario: The peer breaks the stream contract

- **WHEN** the view stream ends because the peer sent an invalid frame, such as
  a second greeting
- **THEN** the TUI says that the views stopped and to restart
- **AND** it does not reconnect on the timer

#### Scenario: The configuration is degraded during an outage

- **WHEN** a configuration reload fails while the view stream is down
- **THEN** the status bar shows both the view message and the configuration
  diagnostic
- **AND** recovery of the view stream removes only the view message

### Requirement: The graphical client is a paired thin client

The graphical client SHALL reach a thegn instance only through the control
API, authenticated by the existing pairing and scoped-token flow. It MUST NOT
open the state database, spawn or own a PTY, or run git against the user's
repositories. On desktop it MAY start the local daemon the same way the TUI
does. The TUI and CLI MUST work with no graphical client installed.

#### Scenario: A phone shows a session

- **WHEN** a mobile client pairs with a serving instance
- **THEN** it lists and attaches sessions and draws chrome using only control
  API calls and streams

#### Scenario: The graphical client is absent

- **WHEN** no graphical client is installed or running
- **THEN** the TUI, the CLI and the daemon behave exactly as before

### Requirement: The graphical client keeps the TUI's structure

The graphical client SHALL present the same zones as the TUI — masthead, tab
bar, pin strip, sidebar, panel with its sections, status bar and overlays — and
SHALL dispatch the same action ids through the shared action registry and the
user's resolved keymap. Zone content SHALL be built by the shared builders and
laid out by the client in pixels with its own text measurement.

#### Scenario: A rebound key works in both frontends

- **WHEN** a user rebinds an action in config
- **THEN** the chord triggers that action in the TUI and in the graphical client

#### Scenario: A panel section shows the same rows

- **WHEN** the TUI and the graphical client show the same worktree's Changes
  section
- **THEN** both list the same rows in the same order, differing only in layout
  and typography

### Requirement: GUI cast export confirms and retains its replay target

The native graphical client SHALL ask for explicit confirmation before writing
a cast export, with Cancel focused by default. A confirmation opened for a
replay SHALL retain that replay's identity and write only while the same replay
is still open when confirmed. A changed or closed replay SHALL fail cleanly
without writing. With no replay open, confirmation SHALL export the history
captured from the selected pane when the action was invoked. A successful export SHALL write an owner-only asciicast v2
copy beside the GUI recordings and report its destination and duration.

#### Scenario: Export a replay that is still open

- **WHEN** the user confirms export while the replay shown in the confirmation
  is still open
- **THEN** the native writer saves a valid, replayable copy and reports its path

#### Scenario: The replay changes or closes before confirmation

- **WHEN** the user confirms after the target replay changed or closed
- **THEN** export fails cleanly and writes no file

#### Scenario: Cancel export

- **WHEN** the user cancels the export confirmation
- **THEN** the destination remains untouched

### Requirement: Native frontends share key sequence decoding

The native host and graphical client SHALL use the shared sequence decoder
for keymap prefix advancement, completion and failure reset. Each frontend MAY
filter bindings according to its context before lookup, but an equivalent
reserved chord or user rebind SHALL resolve to the same action in both
frontends. Embedded TUI mode SHALL route key events to the hosted TUI before
native GUI keymap dispatch, except for its configured leader chord, which
leaves TUI mode.

#### Scenario: A reserved chord and a replacement rebind resolve alike

- **WHEN** a reserved chord is pressed and then replaced by a user keybind
- **THEN** both native frontends resolve the reserved action before the rebind
  and resolve only the replacement action after the rebind

#### Scenario: Embedded TUI keeps its own chords

- **WHEN** embedded TUI mode receives a chord known to the native GUI keymap
- **THEN** the chord is encoded and forwarded to the hosted TUI
- **AND** pressing the configured leader leaves TUI mode without forwarding it

### Requirement: The graphical client is idle when nothing changes

The graphical client's event loop SHALL block with no timeout when there is no
input, no pane output and no view delta, and MUST NOT present a frame while the
render decision is `Skip`. Pane output alone MUST update only that pane's
drawing. Animation and cursor-blink timers MUST run only while a visible
element owns a deadline.

#### Scenario: A quiet window

- **WHEN** a window is attached to an idle session for ten seconds
- **THEN** the client performs no loop iteration and presents no frame

#### Scenario: Output in one pane

- **WHEN** one pane receives output and nothing else changes
- **THEN** the client rewrites that pane's dirty rows only and rebuilds no zone

### Requirement: Rendering is GPU-accelerated and paced to the display

The graphical client SHALL draw every zone and pane on the GPU and SHALL pace
frames to the refresh rate of the monitor the window is on, re-reading that
rate when the window moves to another monitor. It MUST NOT assume a 60 Hz
display: the per-frame budget SHALL be derived from the actual refresh
interval. Wakes that arrive within one refresh interval MUST be coalesced into
a single frame, and an input event MUST request a frame without waiting for a
pacing timer. The client SHALL choose its presentation mode from the surface's
reported capabilities so that variable-refresh displays are driven without
tearing, and SHALL keep at most one queued frame of latency. The client MUST
NOT fall back to software rendering silently.

#### Scenario: A burst of output on a 120 Hz display

- **WHEN** a pane receives many output chunks within one 8.3 ms refresh interval
- **THEN** the client presents one frame for that interval, not one per chunk

#### Scenario: The window moves to a faster monitor

- **WHEN** the window is dragged from a 60 Hz monitor to a 144 Hz monitor
- **THEN** subsequent animation and scrolling are paced at 144 Hz

#### Scenario: A hidden window

- **WHEN** the window is minimised or fully occluded
- **THEN** the client presents no frames until it is visible again

#### Scenario: No hardware adapter

- **WHEN** only a software adapter is available
- **THEN** the client reports that it is running without GPU acceleration

### Requirement: Frame cost is bounded by what changed

A frame's GPU work SHALL be proportional to what changed, not to what is
visible. An unchanged scene MUST upload nothing. Pane output MUST upload only
that pane's dirty rows. Scrolling a list or pane MUST NOT re-upload the
instances that merely moved. Text MUST NOT be shaped or rasterised on a frame
whose glyphs are already cached. These properties SHALL be asserted by tests on
deterministic counters (draw calls, bytes uploaded, frames presented), with
wall-clock benchmarks kept advisory.

#### Scenario: One dirty row

- **WHEN** one row of a 200-column, 50-row pane changes
- **THEN** the bytes uploaded for that frame correspond to one row, not the grid

#### Scenario: Re-presenting an unchanged scene

- **WHEN** a frame is requested and no display list changed
- **THEN** no buffer or atlas upload occurs

### Requirement: The graphical client encodes terminal input itself

The graphical client SHALL translate keyboard, paste and mouse input into the
byte sequences the attached program expects, honouring the emulator's current
modes: application cursor keys and keypad, modifyOtherKeys, effective kitty
keyboard flags, bracketed paste, mouse tracking and encoding, focus reporting
and alternate scroll. Terminal snapshots SHALL carry the exact modifyOtherKeys
level and the other modes, then replay both enabled and disabled states so a
reconnect or resync replaces stale input state. Text composed through an input
method SHALL be delivered as committed text.

#### Scenario: Snapshot restores input modes

- **WHEN** the client applies a first-attach or screen-only terminal snapshot
- **THEN** it restores the pane's mouse tracking and encoding, focus reporting,
  application keypad, alternate scroll, effective kitty keyboard flags and
  exact modifyOtherKeys level, alongside application cursor and bracketed paste
- **AND** explicit disabled modes clear state left by a prior screen

#### Scenario: Arrow keys in application-cursor mode

- **WHEN** the attached program has enabled application cursor keys and the
  user presses an arrow key
- **THEN** the client sends the application-mode sequence

#### Scenario: Paste into a program with bracketed paste

- **WHEN** the user pastes while bracketed paste is enabled
- **THEN** the client sends one paste message and the daemon wraps the text in
  the bracketed-paste markers

### Requirement: Held keys autorepeat except on confirmations

The graphical client SHALL deliver a held key's autorepeats like any other
press, so terminal panes and text fields receive every one. An autorepeat MUST
NOT answer a question that a single press answers: the pairing question, a
dialog's button, toggle or choice, a Connections access control, a pull request
link, or the replacement confirmation.
An autorepeat of Escape MUST NOT cancel a dialog, the pairing question, a pending
access-control confirmation or the replacement confirmation.
The question SHALL stay open, unchanged, until a fresh press answers it.

#### Scenario: A key held over a terminal pane

- **WHEN** the user holds Backspace while a terminal pane is focused
- **THEN** the press and each autorepeat send input to the attached program

#### Scenario: Enter held on a Connections access control

- **WHEN** the user holds Enter on an access control
- **THEN** the first press shows the confirmation and its autorepeats neither
  apply nor withdraw it
- **AND** a second, separate press of Enter applies it once

#### Scenario: Escape held over a question

- **WHEN** an autorepeat of Escape reaches a pending confirmation
- **THEN** the confirmation stays open
- **AND** a fresh press of Escape cancels it

### Requirement: The graphical client supports editor input modes

The graphical client SHALL support Normal, Vim normal, Vim insert and Emacs
input modes through its desktop keyboard path. Mode selectors and mode-local
bindings SHALL update the active mode without forwarding their keys to the
focused PTY. The visible accessibility status SHALL announce the current mode
as a live status. Escape SHALL cancel a pending mode sequence without
triggering a standalone mode binding; a standalone Escape in Vim normal SHALL
switch to Normal, and in Vim insert SHALL switch to Vim normal. Committed IME
text SHALL continue to reach the focused PTY as text while an editor mode is
active.

#### Scenario: Switching editor modes from the desktop keyboard

- **WHEN** the user selects Vim normal, Vim insert, Normal or Emacs through a
  desktop key binding
- **THEN** the active mode and live accessibility status show the selected
  mode
- **AND** the selector key is not sent to the PTY

#### Scenario: Cancelling a Vim normal prefix

- **WHEN** the user presses `g` and then Escape in Vim normal mode
- **THEN** the pending prefix is cleared, Vim normal remains active and neither
  key is sent to the PTY

#### Scenario: Committing IME text in an editor mode

- **WHEN** the user commits composed text while an editor mode is active
- **THEN** the committed text is sent to the focused PTY as text

### Requirement: The graphical client has separate chords for selection and pane copy

By default the graphical client SHALL bind Ctrl+Shift+C to copying the current
selection and Ctrl+Alt+C to `copy-pane`, which copies the focused pane's
visible screen whether or not text is selected. Both chords SHALL be reserved:
they run in an interactive pane and are not sent to its program.

#### Scenario: Copy the whole pane from an interactive pane

- **WHEN** the user presses Ctrl+Alt+C while an interactive pane has focus
- **THEN** the pane's visible screen is copied to the clipboard
- **AND** the chord is not sent to the PTY

### Requirement: The Android shell uses the system clipboard

On Android the graphical client SHALL read and write the operating system's
clipboard for paste and copy, off the event loop. The touch accessory row SHALL
offer a Paste key that behaves as the ordinary paste action. A read or write
that fails SHALL be reported to the user as a notice.

#### Scenario: Paste text copied in another app

- **WHEN** the user copies text in another app, returns to an interactive pane
  and taps Paste in the accessory row
- **THEN** the text is pasted into the focused pane
- **AND** it is bracketed when the pane's program enabled bracketed paste

#### Scenario: Copy a pane selection to another app

- **WHEN** the user copies a pane selection
- **THEN** the text is on the system clipboard and pastes into another app

### Requirement: The Android shell keeps clear of the system bars and keyboard

On Android the graphical client SHALL lay out every zone, layer and hit region
inside the part of its window that the system bars, the display cutout and the
soft keyboard leave uncovered, and SHALL lay out again when that part changes,
including while the client is otherwise idle.
When the soft keyboard leaves the focused pane less than one terminal row, the
client SHALL show only that pane and the touch key row until the keyboard closes.
A dialog taller than the uncovered part SHALL scroll so that its focused control
is visible.
On platforms that report no insets the layout SHALL use the whole window.

#### Scenario: The soft keyboard opens over a pane

- **WHEN** the soft keyboard opens while an interactive pane has focus
- **THEN** the pane, its cursor and the touch key row are above the keyboard
- **AND** the masthead is below the status bar

#### Scenario: The user dismisses the keyboard

- **WHEN** the user dismisses the soft keyboard
- **THEN** the pane takes back the rows the keyboard covered

#### Scenario: The keyboard leaves a short strip in landscape

- **WHEN** the soft keyboard leaves no room for the chrome and a terminal row
- **THEN** the cursor's whole cell and the touch key row are above the keyboard
- **AND** the chrome and the other panes return when the keyboard closes

#### Scenario: A dialog is taller than the space above the keyboard

- **WHEN** a text field of the dialog has focus
- **THEN** that field is whole and clickable above the keyboard

### Requirement: A short touch window gives its height to the terminal

On a touch device showing only the center zone, when fewer than 12 terminal rows
would fit, the graphical client SHALL hide chrome in this order until they do:
the status bar, the pane header (only when one pane is on screen), the tab bar,
the masthead. The touch key row SHALL stay. Hidden chrome SHALL return when space
returns, at a larger height than the one it was hidden at, and growing the window
SHALL NOT hide more chrome. While the masthead is hidden the touch key row SHALL
offer a key that opens the command palette. A pane without the key row SHALL
keep the masthead and its pane header. Other devices, and windows showing
a side zone beside the panes, SHALL keep all chrome.

#### Scenario: A phone in landscape with the keyboard open

- **WHEN** an 800x160 logical px touch window shows one interactive pane
- **THEN** at least 4 terminal rows and the touch key row are visible
- **AND** the key row's More key opens the command palette

#### Scenario: Space returns

- **WHEN** the window grows until 13 rows fit beside all the chrome
- **THEN** the status bar, pane header, tab bar and masthead are shown again

### Requirement: The GUI selects and persists a local monospace family

The GUI SHALL offer locally discovered monospace families through the
`switch-font` palette action, apply the selected family to terminal text, and
persist the selection in that client's configuration. A family change SHALL
refresh cell and decoration metrics and redraw existing rows while preserving
pane emulators, scrollback, and selections. The bundled DejaVu Sans Mono face
SHALL remain selectable and visibly identified as bundled when system
discovery yields no usable additional family. A saved family that is not
available on the current host SHALL be rejected and the client SHALL use the
bundled fallback.

#### Scenario: Select a locally discovered family

- **WHEN** a user opens `switch-font` and selects a discovered family
- **THEN** the local renderer uses that family, recomputes cell metrics,
  redraws existing rows, retains pane state, and saves the choice in client
  configuration

#### Scenario: The saved family is unavailable

- **WHEN** a saved family is absent from the local font database
- **THEN** the client rejects it, uses DejaVu Sans Mono, and leaves terminal
  panes usable

#### Scenario: No additional family is available

- **WHEN** the host has no additional usable monospace family
- **THEN** the picker still offers DejaVu Sans Mono
- **AND** the picker identifies DejaVu Sans Mono as the bundled option

### Requirement: New sessions use programs the daemon's machine has

The graphical client SHALL read `$SHELL` and `$EDITOR` from its own environment
only when the daemon is reached over a local socket. For `--connect`, a
forwarded socket and the browser it MUST NOT send either value. It SHALL ask
such a daemon for its own programs (`launch.open` ids `shell` and
`tool:editor`) when the daemon advertises `launch.v1` and the session has a
worktree, and SHALL open `/bin/sh` or `vi` otherwise, when the token lacks the
exec scope, or when the daemon has no `editor` tool. An open requested before
the daemon's greeting SHALL wait for it. Any other launch failure, including a
policy refusal, an unregistered worktree and a lost reply whose replay is
refused, MUST be reported, not retried as a plain open. A local
`$EDITOR` SHALL be split into arguments by shell quoting rules, without
expansion.

#### Scenario: The client's shell does not exist on the server

- **WHEN** a client with `SHELL` and `EDITOR` set opens a shell or an editor
  over `--connect` or a forwarded socket
- **THEN** no request carries either path

#### Scenario: A shell is opened before the daemon greets

- **WHEN** a shell is opened for a worktree over `--connect` before the greeting
  arrives, and the greeting lists `launch.v1`
- **THEN** the shell opens through `launch.open`
- **AND** no plain open is sent

#### Scenario: The daemon refuses a launch by policy

- **WHEN** `launch.open` is refused by a device policy, or because the worktree
  is not registered
- **THEN** the client reports the refusal
- **AND** no plain open follows

#### Scenario: A local editor with arguments

- **WHEN** `EDITOR` is `code -w` and the daemon is on a local socket
- **THEN** the editor session's argv is `code` and `-w`

### Requirement: The graphical client survives disconnection and skew

The graphical client SHALL treat a lost connection, an expired token, a denied
scope and a daemon of a different version as ordinary states. On reconnect it
MUST resynchronize panes from a fresh snapshot and views from fresh topic
snapshots. It MUST refuse a non-loopback plaintext origin and say why.
The desktop client MUST accept an `https://` or `wss://` origin for both HTTP
and WebSocket traffic, MUST verify the server certificate against trusted roots
and the origin's host before it sends any HTTP request or WebSocket upgrade, and
MUST NOT offer a way to skip that verification. A native build without TLS MUST
refuse such an origin.
The shared client MUST replay only sequenced typed input whose original age is
within the input TTL measured by a clock that advances while the machine is
suspended, using the same sequence so the daemon applies it at most once. Paste
and resize messages MUST remain transient across reconnects.
Expired typed input MUST be reported as discarded, and input whose application
cannot be confirmed MUST be reported as ambiguous. Mutations marked `by-key`
may be retried only when the daemon advertises `idempotency.v1`, using one key
for that logical operation; unkeyed mutations MUST NOT be retried.
On the native TCP, local IPC and Iroh transports, a refused WebSocket upgrade
MUST be reported with the daemon's status, stable error code and message, as an
ordinary call is. Reading its body MUST be bounded in size and by the connect
deadline, and an incomplete body MUST NOT supply a stable error code. The
browser WebSocket API hides the refused response, so the browser transport
reports a connect failure instead.

#### Scenario: A revoked token opens a stream

- **WHEN** the daemon refuses an event or view socket with `unauthorized` over
  the native TCP, local IPC or Iroh transport
- **THEN** the client reports the token as rejected and stops retrying

#### Scenario: A token awaiting approval opens the event stream

- **WHEN** the daemon refuses the event socket with `pending_approval` over the
  native TCP, local IPC or Iroh transport
- **THEN** the client shows that it is waiting for approval and keeps retrying

#### Scenario: A refused upgrade has an unusable body

- **WHEN** the body of an upgrade refused over the native TCP, local IPC or Iroh
  transport is oversized, stalled, cut short or not JSON
- **THEN** the client still reports the HTTP status, without a stable error code

#### Scenario: A phone returns from the background

- **WHEN** the operating system closed the client's sockets while it was in the
  background and the user returns to it
- **THEN** the client reconnects and repaints every visible pane and zone from
  snapshots without user action

#### Scenario: A remote address without TLS

- **WHEN** a user points the client at a non-loopback plaintext address
- **THEN** the client refuses to connect and names the supported topologies

#### Scenario: A TLS-terminated daemon

- **WHEN** a user points the desktop client at an `https://` origin whose
  certificate is trusted and names that host
- **THEN** the client connects over TLS without a plaintext opt-in

#### Scenario: A certificate that does not verify

- **WHEN** the server's certificate is untrusted or names another host
- **THEN** the client refuses the connection and never sends the bearer token

#### Scenario: A TLS peer closes without a close_notify

- **WHEN** the server closes TCP after its HTTP reply without a TLS
  `close_notify`
- **THEN** the client accepts the reply only when its `Content-Length` or chunked
  framing, or a status that has no body, shows that it is complete

#### Scenario: A lost input acknowledgement

- **WHEN** a typed input frame is applied but its acknowledgement is lost
- **THEN** the client resends the same sequence within the input TTL and the
  daemon applies the input once

#### Scenario: Input expires before reconnect

- **WHEN** typed input is older than the TTL before the connection returns
- **THEN** the client discards it and tells the user that typed input was lost

#### Scenario: Input expires while the client is suspended

- **WHEN** the client resumes after typed input has been queued or sent without
  acknowledgement for longer than the input TTL
- **THEN** the client discards that input instead of replaying it and reports
  that typed input was lost

#### Scenario: Paste and resize cross a reconnect

- **WHEN** paste or resize is queued as a connection is lost
- **THEN** neither queued frame is replayed on the replacement connection

#### Scenario: A keyed mutation loses its response

- **WHEN** the daemon advertises `idempotency.v1` and a `by-key` mutation loses
  its response
- **THEN** the client may retry once with the same key, or reports an ambiguous
  outcome if the replay cannot establish the result

### Requirement: The graphical client exposes an accessibility tree

On platforms with an accessibility API the graphical client SHALL publish an
accessibility tree whose nodes correspond to shared element ids: the sidebar as
a tree, tabs as a tab list, hit targets as buttons, and each pane's visible
lines as text.

#### Scenario: A screen reader lands on the sidebar

- **WHEN** a screen reader moves focus into the sidebar
- **THEN** it reads the selected worktree's name and its position in the tree

### Qualification status: THE-2496

The native GUI's Apple-silicon qualification on `build-host-1` is unverified. The
native-host operator must complete task 9.3 in `tasks.md` and record the build
revision, isolated-daemon setup, screenshots, individual results, failures and
unresolved cases in the issue handoff before this qualification is considered
complete.

### Requirement: Connections shows verified tracker account health

The native Connections view SHALL show the result of an explicit, bounded
owner-side check for the exact configured provider account and worktree. It
MUST show the client, account, check time and one of healthy, authentication
failure, permission denial, network failure or unknown; results older than the
freshness window MUST be marked stale. Reading binding or account inventory
MUST NOT contact a provider. Credentials MUST remain on the owner, and the
owner MUST apply the selected worktree's effective account configuration.

#### Scenario: Two Linear accounts have independent outcomes

- **WHEN** the owner checks two configured Linear accounts and one returns HTTP
  401 while the other returns HTTP 403
- **THEN** the Connections view identifies the exact checked account and shows
  authentication failure for the first and permission denial for the second

#### Scenario: Inventory remains passive

- **WHEN** the client reads the Connections account inventory
- **THEN** no tracker request is made until the user explicitly checks an
  account

### Requirement: A saved layout is restored against the daemon's session list

A desktop or browser client SHALL apply its saved layout only after the
connected daemon has greeted it and sent a live session list. Panes whose
sessions the list does not name, and panes that never had a session, SHALL be
dropped, with one notice giving the number dropped. A drawer without a listed
session SHALL come back closed, and so SHALL a restored drawer whose first
attach fails. Restoring SHALL NOT start or end a session. Until a live session
list has arrived the client SHALL NOT overwrite the saved copy. When panes or
pins were opened before that list arrived, the client SHALL skip the saved
layout and its current layout SHALL become eligible to save.

#### Scenario: The daemon restarted

- **WHEN** a layout of three panes is restored and the daemon lists one of
  their sessions
- **THEN** one pane is attached and one notice says two were removed

#### Scenario: Restoring against a remote daemon

- **WHEN** a layout with unknown sessions and an empty pane is restored
  against a remote daemon
- **THEN** no session is opened

#### Scenario: A listed drawer session cannot be attached

- **WHEN** a restored drawer's session is listed and its attach then fails
- **THEN** the drawer is closed and no session is opened or ended

#### Scenario: Panes were opened while the list was pending

- **WHEN** a live session list arrives after the user has opened panes or pins
- **THEN** the saved layout is not applied and the current layout is saved

#### Scenario: The session list never arrives

- **WHEN** the session list is pending or fails and the client exits
- **THEN** the saved layout is unchanged and the next run can restore it

### Requirement: A worktree file drawer is shared session state

Each worktree group SHALL carry the drawer's visibility, selected occupant and
daemon pane-session identity in the shared session model. `SetDrawer` SHALL
open or hide the worktree drawer while preserving the selected occupant when
none is supplied. Hiding SHALL preserve its live pane session for reopen. A
frontend's keyboard focus on the drawer SHALL remain client-local. Attaching a
second frontend to the same worktree SHALL attach it to the existing drawer
session; detaching one frontend SHALL leave the session available to its other
attachments.

#### Scenario: Two frontends share a drawer

- **WHEN** a desktop and TUI attach to the same worktree with its drawer open
- **THEN** both attach to the same daemon pane session, and detaching either
  frontend leaves the other attached

#### Scenario: Hide and reopen a drawer

- **WHEN** a frontend hides and reopens the worktree drawer
- **THEN** the drawer keeps its selected occupant and daemon pane session
- **AND** keyboard focus remains local to the frontend that moved focus

### Requirement: The Android client survives a second activity

The Android client SHALL stop its shell and let Android complete the destroy
when its activity is destroyed. An activity that starts in a process whose
shell has stopped SHALL be restarted in a new process. An activity SHALL NOT
end the process while another activity's shell is running in it, and a repeated
launch SHALL reuse the running activity. Starting the entry point in a process
that already has a logger SHALL NOT panic. Orientation, screen size, smallest
screen size, screen layout, density, font and locale changes SHALL be handled
without recreating the activity.

#### Scenario: Android destroys the activity in the background

- **WHEN** the user leaves the app, Android destroys its activity, and the user
  opens the app again
- **THEN** the app starts in a new process and shows its window

#### Scenario: The app is launched while it is running

- **WHEN** the launcher or another app starts the activity again
- **THEN** the running activity comes to the front and keeps its state

#### Scenario: The app enters split screen

- **WHEN** the user moves the app into split screen
- **THEN** the same activity resizes and keeps its state
