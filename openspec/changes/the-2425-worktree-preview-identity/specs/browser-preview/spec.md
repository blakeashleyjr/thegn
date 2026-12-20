## ADDED Requirements

### Requirement: Browser file previews bind to an immutable worktree file

The browser file-preview action SHALL be available from the selected regular
file in Files and from the palette only when Files has a selected regular file.
Both entry points SHALL capture the same identity: placement, worktree,
worktree generation, canonical relative path, source revision and content
revision. The stable session identity SHALL consist of placement, worktree,
worktree generation and canonical relative path; the source/content revision
pair SHALL bind each separate byte grant. Every read, asset request and update
SHALL be authorized against the stable session, its current revision grant
and selected worktree root. A same-named path in another worktree MUST NOT
satisfy the request.

#### Scenario: Open the selected file from Files or the palette

- **WHEN** the user invokes browser preview from either entry point
- **THEN** the viewer opens the selected file from the currently selected
  worktree and displays the captured source and content revisions

#### Scenario: The TUI switches worktrees while a file preview is open

- **WHEN** the active worktree changes
- **THEN** the old file grant, watcher and event connection are revoked, the
  browser session becomes expired, and no bytes from the new worktree are
  served until the user explicitly opens a file there

#### Scenario: An ordinary edit advances the live document revision

- **WHEN** the same owner observes an edit to the selected file or a supported
  document-derived asset while placement, worktree generation and path remain
  unchanged
- **THEN** it fences outstanding reads under the old revision, issues a new
  revision-bound grant within the existing authorized session, and emits the
  revision only after the grant can serve it

#### Scenario: A stale update or read crosses a revision change

- **WHEN** an old event arrives late or a range/asset read crosses a revision
  change
- **THEN** the owner rejects or discards it and the viewer obtains bytes only
  under a newly authorized revision grant

#### Scenario: A temporarily unavailable owner reconnects

- **WHEN** an owner outage interrupts a still-authorized session before its
  idle or absolute expiry
- **THEN** the viewer retains only already delivered bytes as stale content,
  reauthenticates and revalidates the same owner, placement, generation and
  path on reconnect, then resumes with a fresh revision grant
- **AND** a changed owner or identity expires the session and requires explicit
  reopen

#### Scenario: A watchless owner is manually refreshed

- **WHEN** a read-only provider has bounded reads but no change notifications
  and the user requests refresh
- **THEN** the owner samples the current revision and issues its new revision
  grant within the existing session after identity and authorization checks

### Requirement: File grants isolate the browser viewer from document content

The viewer SHALL be served from the exact trusted control listener origin:
loopback for local use and the configured HTTPS origin for paired use. Grant
minting SHALL perform the existing approved-pairing, expiry, revocation,
device-policy, `read`-scope, admitted-worktree and Lead-confinement checks. A
grant SHALL bind to the authorizing pairing/device, admitted worktree and
stable document session. Revocation or expiry SHALL deny reads immediately
and tear down its event stream within five seconds. Local minting SHALL honor
the existing `local_admin = false` policy. The paired bearer MUST NOT be sent
to the browser document, included in a URL or cookie, or accepted as a file
grant. The grant MUST NOT authorize control API calls, arbitrary URL fetches,
writes or other worktrees. `preview.fetch` remains `exec` scoped and MUST NOT
serve document bytes.

For a local TUI open, the host SHALL issue a one-time fragment ticket through
its owner-checked local control connection; the ticket is origin- and
session-identity-bound and has the same reduced authority as a paired-derived
grant. Paired bootstrap SHALL first mint an origin-, pairing-, device-,
worktree- and session-bound one-time ticket using the paired bearer, then
exchange it once. Both tickets SHALL expire after 30 seconds. Missing,
expired, malformed, mismatched or reused tickets SHALL fail closed. The
trusted viewer SHALL remove either bootstrap ticket from browser history
before exchanging it once for the file grant.

Untrusted HTML SHALL be rendered as static content in an iframe with an empty
sandbox attribute, without scripts, `allow-same-origin`, forms, popups,
downloads or top navigation. A restrictive CSP SHALL deny network connections
and navigation. The trusted viewer SHALL resolve supported relative assets
under the captured root using its file grant and rewrite bounded inert assets
as `data:` URLs; external, absolute and escaped assets SHALL be omitted. The
app's discovered service target SHALL remain a distinct top-level application
origin and SHALL receive no viewer credentials. The viewer SHALL not relax the
control API's CORS policy.

#### Scenario: Trusted viewer, opaque document and private app coexist on local loopback

- **WHEN** the viewer is served at `http://127.0.0.1:43127`, an app at
  `http://127.0.0.1:5173`, and an untrusted HTML file is previewed
- **THEN** the viewer bootstraps its file grant, the document frame has an
  opaque origin, and the app remains a separate top-level target without
  access to the grant or control bearer

#### Scenario: Trusted viewer and private app coexist on paired deployment

- **WHEN** the viewer is served at `https://preview.example.test`, a paired
  private app is reachable at `http://127.0.0.1:5173`, and an untrusted HTML
  file is previewed
- **THEN** only the exact trusted HTTPS origin bootstraps, the document frame
  has an opaque origin, and no CORS grant is added for the app or document

#### Scenario: Untrusted document attempts to escape its file grant

- **WHEN** a document includes scripts, a credentialed app URL, a `../` asset,
  a form submission, popup or top-level navigation
- **THEN** active content is removed, CSP and sandboxing prevent network or
  navigation, and root-bound grant validation denies the escaped asset

### Requirement: Browser preview resources are bounded and revoked

Browser file preview SHALL enforce the following durable limits. It SHALL
serve only no-follow regular files below the captured worktree root. Range
reads SHALL be single ranges no larger than 64 KiB. Text decoding SHALL happen
after the byte cap and replace malformed UTF-8. Document and binary limits
SHALL be enforced before allocation or decoding. Expiry SHALL be scheduled
through the event loop's shared earliest-deadline calculation, with no
detached sleeper for replaceable preview state.

| Resource                          |                                                     Limit |
| --------------------------------- | --------------------------------------------------------: |
| HTML/text document                |                                        1 MiB source bytes |
| One raster asset                  |                                       16 MiB source bytes |
| Aggregate per document session    |                                                    32 MiB |
| One range read                    |                                                    64 KiB |
| Derived relative assets           |                                                       128 |
| Decoded raster                    |                             16 megapixels and 64 MiB RGBA |
| Active file watchers              |                             1 per document, 32 per daemon |
| Event connections                 |                              1 per document, 4 per daemon |
| Buffered events                   | 32 per document; overflow sends one resync-required event |
| Watch event rate                  |       Coalesce 100 ms; at most 10 updates/second/document |
| Grant lifetime                    |                         5 minute idle, 30 minute absolute |
| Ticket lifetime                   |                          30 seconds, one exchange attempt |
| Outstanding tickets               |         16 per daemon, 4 per pairing, 1 per local session |
| Outstanding grants                |         32 per daemon, 4 per pairing, 1 per local session |
| Concurrent range/asset reads      |                                4 per grant, 16 per daemon |
| Watchless manual-refresh sessions |                                              8 per daemon |
| Event idle                        |     60 seconds or three missed heartbeat acknowledgements |

Admission SHALL reserve per-session and daemon-wide counters before resource
creation and release partial reservations on failure. Successful byte
responses count against the aggregate budget before delivery. Only PNG, JPEG,
GIF, WebP and AVIF raster images may be decoded; font, audio, video, SVG, PDF
and other decoder formats SHALL be refused. Idle expiry resets only on a
successful authorized range/asset response or authenticated heartbeat
acknowledgement. Browser close may be unobservable; the idle and absolute TTLs
are mandatory cleanup backstops. Expiry atomically denies reads, ends streams,
cancels queued reads, drops watches/events/tickets/grants and releases
accounting. The same cleanup SHALL occur on close, worktree switch, placement
replacement, file removal, capability disable and daemon shutdown.

#### Scenario: A byte, decode, range or asset cap is exceeded

- **WHEN** a file or its assets exceed a configured hard limit
- **THEN** the viewer reports a bounded limit state and does not claim that a
  partial document is complete

#### Scenario: Preview expiry or teardown occurs

- **WHEN** the grant expires, the worktree changes, the placement is replaced,
  the file changes or disappears, preview capability is disabled, or the
  daemon shuts down
- **THEN** grants, watchers, connections and buffered events are released and
  subsequent reads fail closed

#### Scenario: Admission or aggregate resource limit is reached

- **WHEN** a ticket, grant, watch, stream, concurrent read or aggregate byte
  budget would exceed its per-session or daemon limit
- **THEN** admission is rejected with a bounded limit response and all partial
  reservations are released

#### Scenario: Browser close is not observed

- **WHEN** a browser tab closes without a close notification
- **THEN** the grant idle or absolute deadline releases its ticket, grant,
  watcher, event stream, buffered events and accounting

### Requirement: File grants authorize only the selected document and derived assets

The owner SHALL bind each revision grant to the selected canonical document
and the explicitly supported relative assets derived from that document. It
SHALL resolve asset paths relative to the document directory, canonicalize
them on the owning read path, open no-follow regular files, and verify root,
placement, worktree generation, session and exact revision before and after
each range or asset read. A sibling file inside the worktree root is not
authorized unless it belongs to the derived asset set. Document or asset
changes SHALL invalidate outstanding revision grants before new bytes are
returned.

#### Scenario: An unrelated in-root sibling is requested as an asset

- **WHEN** a grant for one document requests a sibling path not referenced by
  the supported document asset set
- **THEN** the owner denies the request even though the file is below the root

#### Scenario: Asset resolution escapes the worktree or has a stale revision

- **WHEN** an asset uses traversal, a symlink escape, an absolute URL, or a
  revision different from the current document/asset set
- **THEN** canonicalization or revision checks deny the read and return no
  escaped or stale bytes

### Requirement: Untrusted HTML rendering cannot initiate resource loads

The viewer SHALL parse HTML with scripting and resource loading disabled and
MUST NOT insert source markup into trusted-viewer DOM. It SHALL emit only
allowlisted structural/text elements and safe attributes, drop source styles,
scripts, handlers, active embeds and navigation, and use only viewer-generated
layout styles. Only bounded PNG, JPEG, GIF, WebP and AVIF data URLs may be
rendered as resources. The opaque frame SHALL use `sandbox=""` and a CSP that
denies connections, forms, navigation, and all resources except those inert
data images and viewer-generated presentation styles.

#### Scenario: Hostile markup attempts resource loading or navigation

- **WHEN** a document contains remote styles, imports, `src`, `srcset`, scripts,
  event handlers, forms, links, SVG, embeds, or navigation directives
- **THEN** the parser performs no loads, generated output retains no such
  behavior, and the frame network log contains no document-origin requests

### Requirement: Browser service previews preserve discovered target semantics

The service action SHALL use the selected worktree's deterministic active
discovered preview candidate and open its URL unchanged in an ordinary
top-level browser tab. It SHALL not use the file grant, frame the app, or proxy
its navigation, cookies, forms, assets or hot-reload traffic. Open and copy
feedback SHALL report the candidate's last known status before rearming its
bounded probe. A worktree switch SHALL make subsequent actions resolve the new
worktree's candidate.

#### Scenario: Open a discovered development service

- **WHEN** the user opens an active service preview
- **THEN** the browser navigates top-level to that candidate's unchanged URL
  and the app retains its own browser session and hot-reload traffic

### Requirement: Browser file-preview capability can be disabled independently

An independent browser-file-preview capability switch SHALL disable file-grant
bootstrap, viewer file routes, watchers and browser events while retaining
Files terminal previews, service discovery and top-level app opening. Global
preview disable SHALL disable both browser file and service preview actions.
Until the independent switch is implemented, browser file preview MUST default
off.

#### Scenario: Browser file preview is disabled

- **WHEN** the independent browser-file-preview capability is off
- **THEN** no file grant, viewer listener, watcher or browser event is created,
  and service discovery and top-level app opening remain available

### Requirement: Capability and placement fixtures define access and release

The browser file-preview capability SHALL be available only when the owner
provides stable placement/worktree-generation/content identity, bounded
no-follow reads, and a qualified browser origin. Local range-and-watch owners
MAY refresh automatically. Resident bridge owners MAY do so only when their
read and watch paths are generation-fenced. Read-only owners without watch MAY
offer bounded manual refresh, including a bounded whole-file provider tier;
owners without an enforced pre-allocation size cap SHALL refuse browser
preview. Unsupported providers, placements and browsers SHALL allocate no
preview resources. The independent browser-file-preview switch SHALL disable
only file preview routes/resources on the shared control origin; global preview
disable SHALL disable both browser file and service actions. Existing service
opening SHALL preserve the configured opener and forward lifecycle. For a
paired private service, the browser-facing URL SHALL be the client-loopback
forward; the remote service address SHALL remain owner-side and MUST NOT be
handed to the client's browser.

#### Scenario: Local owner supports range reads and watch

- **WHEN** the selected local owner provides stable identity, bounded reads
  and a qualified watcher
- **THEN** the file opens and ordinary edits advance the live revision grant

#### Scenario: Resident bridge reconnects or is replaced

- **WHEN** a generation-fenced bridge loses connection and later reconnects
- **THEN** the session is temporarily unavailable until the same owner and
  generation are revalidated; a replaced owner revokes the session

#### Scenario: Read-only owner lacks watch but has a bounded whole-file read

- **WHEN** the owner enforces the preview-size limit before allocating bytes
- **THEN** the browser action is available with explicit manual refresh and
  the watchless-session limit
- **WHEN** the owner cannot enforce that cap
- **THEN** browser preview is refused without allocating a grant or watcher

#### Scenario: Unsupported provider or browser is selected

- **WHEN** placement transport or browser origin is not qualified
- **THEN** browser file preview is unavailable, no preview resources are
  allocated, and existing terminal preview and supported service opening stay
  available

#### Scenario: Independent or global preview capability is disabled

- **WHEN** browser-file-preview is off
- **THEN** file routes and file resources are disabled while the shared control
  listener and service discovery/opening remain available
- **WHEN** global preview is off
- **THEN** file and service preview actions are disabled and their owned
  resources are released through existing lifecycle rules

#### Scenario: Paired private service uses a browser-facing forward

- **WHEN** the selected service is on a paired placement with a private forward
- **THEN** open/copy use only the client-loopback forwarded URL and existing
  configured opener and generation-bound forward teardown remain in effect
