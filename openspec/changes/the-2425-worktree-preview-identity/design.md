# Design: worktree-bound browser file previews

## Decisions

### Two preview products, two identities

The Files flow starts from the selected row in the Files section. The palette
flow is enabled only when that same section has a selected regular file. Both
resolve the selected worktree at invocation time and carry the same immutable
identity:

`(placement_id, worktree_id, worktree_generation, canonical_relative_path, source_revision, content_revision)`

`source_revision` is the repository base revision when available (otherwise
an explicit absent value). `content_revision` is the host/provider's opaque
version of the opened file bytes and metadata. A read, watcher event or browser
request is accepted only while both revisions and the placement/worktree
generation still match. A same-named file in another worktree is a different
document. A provider that cannot produce stable placement and content
identities cannot enable browser preview.

The current preview discovery remains the sole source of a development app
target: the selected worktree's deterministic active candidate, including its
discovered source, port/forward and last known status. File previews never
inherit that URL as a document base. The app action opens that candidate's URL
unchanged in a normal top-level browser tab; it does not create a file grant or
route app requests through the preview viewer.

### Lifecycle

- `opening`: identity is captured, the viewer is bootstrapped and the initial
  bounded read is pending.
- `live`: the exact revision is readable and the browser has its file grant.
- `temporarily unavailable`: a supported provider is disconnected, a bounded
  read failed transiently, or a watcher has not yet reconnected. The viewer
  retains only already delivered bytes and offers a labeled retry; it must not
  substitute a same-path local file.
- `expired`: the grant TTL passed, the provider revoked it, or the identity no
  longer matches. No further bytes are served; reopening creates a new grant.
- `closed`: the user closed the tab/session, capability was disabled, the file
  was deleted, or the worktree was left. All grants, watchers and event
  connections are revoked.

Switching the TUI to another worktree closes its active file preview and
revokes its resources immediately. An already-open browser tab becomes
`expired` and can display only a generic expired message; it cannot silently
follow the TUI or resolve the old relative path in the new worktree. Returning
to the original worktree requires an explicit reopen. A service tab keeps its
original discovered URL because app navigation belongs to the app, but later
open/copy actions resolve the newly selected worktree's current candidate.

### Authentication, origins and browser proof

The paired bearer is accepted only at the trusted control/viewer origin. The
existing `read` scope is sufficient to request a file grant. The grant is a
fresh random capability with read access to one canonical file revision and
its same-root relative assets; it cannot call control API operations, fetch
arbitrary URLs, write files, or reach another worktree. `preview.fetch` remains
`exec`-scoped and is not used for document bytes. The bearer is never placed in
HTML, a URL, an event, or a document frame.

For a local TUI open, the host mints a one-time preview ticket through its
owner-checked local control connection; the ticket is bound to the viewer
origin and captured file identity and has the same reduced authority as the
paired-derived grant. For a paired browser client, the authenticated
read-scoped viewer exchanges its existing bearer directly at the trusted
origin. Both bootstrap paths place only the one-time ticket in the fragment;
the viewer removes it before any request and exchanges it once. No bearer is
put in the browser URL.

The viewer is served from the exact control listener origin: an explicit
loopback origin on local use, and the configured HTTPS origin on a paired
deployment. The viewer uses a restrictive CSP and no cross-origin allowance.
Its one-time bootstrap value is delivered in the URL fragment, removed with
history replacement before network activity, and exchanged once for the
file-level grant. The grant is held by the trusted viewer and sent in an
authorization header; it is not a cookie or query parameter.

Updates use one same-origin `fetch` streaming response with bounded
`text/event-stream` records, not native `EventSource` (which cannot attach the
grant authorization header) or WebSocket. Records contain only the captured
identity, a new content revision, or `resync-required`; file bytes are read
through the bounded range path. The server sends a numbered heartbeat every
20 seconds, which the viewer acknowledges with a same-origin POST carrying the
grant authorization header. A closed stream or three missed acknowledgements
means temporarily unavailable while a supported provider reconnects; a
revoked grant means expired. The client reconnects only while the grant is
live.

Untrusted HTML is rendered as static content in a separate
`iframe sandbox=""` without scripts, `allow-same-origin`, forms, popups,
downloads, top navigation or permissions. The browser therefore gives it an
opaque origin. The trusted viewer parses the capped document, removes scripts
and active embeds, resolves supported relative image/font/media assets against
the captured worktree root with the file grant in an authorization header, and
rewrites those bytes as bounded `data:` URLs. The frame CSP permits only those
inert `data:` assets and inline presentation styles; it denies connections,
forms and navigation. External, absolute, escaped or unsupported assets are
omitted with a bounded unavailable marker. The iframe never receives either
bearer or a grant URL. The viewer and app target may share an IP address on
loopback or a paired host while remaining distinct origins by scheme/port; the
app target receives no viewer credential and is never a document asset origin.

Concrete browser proof cases:

1. On local loopback, serve the viewer at `http://127.0.0.1:43127`, a private
   app at `http://127.0.0.1:5173`, and a hostile HTML fixture as the file.
   Confirm the viewer can load the file grant, the frame reports origin `null`,
   and the fixture cannot read the parent's DOM, grant, or app response.
2. Repeat with the viewer/control listener at `https://preview.example.test`
   and the private paired app at `http://127.0.0.1:5173`. Confirm only the
   exact trusted HTTPS origin can bootstrap, the opaque document cannot call
   the control API, and no CORS headers grant the app or fixture origin access.
3. In both cases, include script, object/embed, external URL, credentialed app
   URL, and `../` asset attempts in the fixture. Confirm active content is
   removed, external/escaped assets are omitted, the frame makes no network
   requests, and no paired bearer, file grant or out-of-root bytes are exposed.

These are security invariants and target browser fixtures, not evidence of an
executed browser run. Qualify current Chromium and Firefox stable before
implementation ships; record versions and failures. Other browser engines are
best-effort until qualified.

### Bytes, updates and resource limits

The viewer reads raw bytes through the owner selected by placement identity.
It decodes UTF-8 only for text/HTML after the byte cap, replacing malformed
sequences. Binary viewers receive bytes. HTTP range requests are single,
explicit byte ranges capped at 64 KiB per request; reject multi-range and
unsatisfiable ranges. Reads are no-follow regular-file reads below the selected
worktree root. Relative asset resolution rejects absolute URLs, schemes,
credentials, traversal, symlink escape and cross-origin references.
The trusted viewer performs each relative-asset request using the grant header,
then embeds only supported, capped responses as `data:` URLs; the opaque frame
does not make native asset requests to the viewer or daemon.

Default hard limits for the browser preview contract are:

| Resource | Limit |
| --- | ---: |
| HTML or text document | 1 MiB source bytes, capped before UTF-8 decoding |
| One image/PDF asset | 16 MiB source bytes |
| Aggregate bytes per document session | 32 MiB |
| One range read | 64 KiB |
| Relative asset count | 128 |
| Decoded raster | 16 megapixels and 64 MiB RGBA output |
| Active file watchers | 1 per document, 32 per daemon |
| Browser event connections | 1 per document, 4 per daemon |
| Buffered document events | 32; overflow sends one resync-required event |
| Watch update delivery | coalesce for 100 ms, at most 10 updates/second/document |
| File grant idle / absolute lifetime | 5 minutes / 30 minutes |
| Event connection idle timeout | 60 seconds or three missed heartbeat acknowledgements |

Exceeding a limit returns a bounded, typed unavailable/limit state, never a
partial success labeled complete. Watch notifications carry identity and new
revision only; the viewer requests fresh bounded ranges. No detached sleeper
is used for expiry: deadlines participate in the host event loop's shared
earliest-deadline calculation. Session close, expiry, worktree switch,
placement replacement, content revision change, file removal, capability
disable and daemon shutdown revoke grants and close watchers/connections.

### Capability matrix and alternatives

| Target | Required capability | If unavailable |
| --- | --- | --- |
| Local worktree | Stable worktree identity, bounded no-follow range reads, revision identity, local file watch | Keep terminal Files preview; do not open browser file preview |
| Paired/remote worktree | Bridge `fs.read` (64 KiB range), stable placement/generation identity, revision identity; bridge watch for live refresh | With read only, allow labeled manual refresh; without bounded read, refuse browser preview and never use a same-path client file |
| Browser | JavaScript for viewer bootstrap, sandboxed iframe, CSP, range requests; qualified loopback/HTTPS origins | Disable browser file preview and retain the terminal Files preview |
| Development service | Existing discovered target and supported private transport | Show unavailable state and do not give client browser a remote host loopback URL |

The remote provider capability is prospective and remains owned by THE-2436
and its provider follow-ups. This change defines the consumer contract; it does
not claim remote browser preview is already implementable. A separate
`browser_file_preview` disable switch is required so operators can retain
service discovery and top-level app opening while disabling file grants,
viewer listeners, watchers and browser events. Global preview disable also
disables both browser preview products. Until that independent switch exists,
the implementation must default browser file preview off.

Rejected alternatives: putting the paired bearer in the viewer URL or cookie
would expose the full paired scope to history, logs, extensions or document
requests; serving file HTML as trusted-origin HTML would let it read the grant
and control API; using the app's origin would mix unrelated application state
with file authorization; falling back to the client filesystem would preview
the wrong worktree; embedding the app in the document frame would alter app
cookies and navigation semantics.

## Open questions and limits

- Confirm the selected browsers' exact support for opaque sandbox origins,
  strict CSP, loopback origins and range behavior during qualification.
- The prospective remote provider must expose revision identity and watch
  semantics; THE-2436 currently defines reads but leaves generation binding,
  integration and qualification incomplete.
- Verify that the configured paired HTTPS listener can serve viewer assets on
  the same exact origin without weakening its existing CORS policy.
- The referenced product and qualification briefs were not available from the
  connected document source in this lane; limits and alternative choices above
  are explicit proposed defaults pending product review.
