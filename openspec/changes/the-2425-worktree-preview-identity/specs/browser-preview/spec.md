## ADDED Requirements

### Requirement: Browser file previews bind to an immutable worktree file

The browser file-preview action SHALL be available from the selected regular
file in Files and from the palette only when Files has a selected regular file.
Both entry points SHALL capture the same identity: placement, worktree,
worktree generation, canonical relative path, source revision and content
revision. Every read, asset request and update SHALL be authorized against that
identity and the selected worktree root. A same-named path in another worktree
MUST NOT satisfy the request.

#### Scenario: Open the selected file from Files or the palette

- **WHEN** the user invokes browser preview from either entry point
- **THEN** the viewer opens the selected file from the currently selected
  worktree and displays the captured source and content revisions

#### Scenario: The TUI switches worktrees while a file preview is open

- **WHEN** the active worktree changes
- **THEN** the old file grant, watcher and event connection are revoked, the
  browser session becomes expired, and no bytes from the new worktree are
  served until the user explicitly opens a file there

#### Scenario: A provider replaces the selected file revision

- **WHEN** a read or watcher update observes a different content revision,
  placement or worktree generation
- **THEN** the prior grant expires and the viewer requires an explicit reopen
  against the new identity

### Requirement: File grants isolate the browser viewer from document content

The viewer SHALL be served from the exact trusted control listener origin:
loopback for local use and the configured HTTPS origin for paired use. A
paired bearer with `read` scope MAY bootstrap a random short-lived grant scoped
to one immutable file revision and its relative assets. The paired bearer MUST
NOT be sent to the browser document, included in a URL or cookie, or accepted
as a file grant. The grant MUST NOT authorize control API calls, arbitrary URL
fetches, writes or other worktrees. `preview.fetch` remains `exec` scoped and
MUST NOT serve document bytes.

For a local TUI open, the host SHALL issue a one-time fragment ticket through
its owner-checked local control connection; the ticket is origin- and
file-identity-bound and has the same reduced authority as a paired-derived
grant. The trusted viewer SHALL remove either bootstrap ticket from browser
history before exchanging it once for the file grant.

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

Browser file preview SHALL enforce the hard limits and cleanup rules in the
active THE-2425 design. It SHALL serve only no-follow regular files below the
captured worktree root. Range reads SHALL be single ranges no larger than 64
KiB. Text decoding SHALL happen after the byte cap and replace malformed UTF-8.
Document and binary limits SHALL be enforced before allocation or decoding.
Expiry SHALL be scheduled through the event loop's shared earliest-deadline
calculation, with no detached sleeper for replaceable preview state.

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
