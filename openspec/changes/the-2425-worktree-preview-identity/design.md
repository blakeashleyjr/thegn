# Design: worktree-bound browser file previews

## Decisions

### Two preview products, two identities

The Files flow starts from the selected row in the Files section. The palette
flow is enabled only when that same section has a selected regular file. Both
resolve the selected worktree at invocation time and carry the same stable
session identity plus the current revision pair:

The stable document session identity is
`(placement_id, worktree_id, worktree_generation, canonical_relative_path)`.
It identifies which selected document the tab belongs to and remains stable
across ordinary edits and reconnects. Each byte authorization is separately
bound to a revision pair:
`(source_revision, content_revision)`. `source_revision` is the repository
base revision when available (otherwise an explicit absent value), and
`content_revision` is the owner/provider's opaque version of the selected
file's bytes and metadata. A same-named file in another worktree is a
different document. A provider that cannot produce stable placement,
generation and content identities cannot enable live browser preview.

An edit does not silently extend an old byte grant. The session owner observes
the new revision, fences and drains requests using the old revision, and, if
the session is still authorized and the same placement/worktree generation
and canonical path still identify the selected file, atomically issues a new
revision grant. The owner emits the new revision only after that grant is
available. An old or delayed event cannot authorize a read: every range and
asset request carries the revision grant and the owner checks the session
generation and exact current revision before and after the read. If the read
crosses a revision change, it is discarded and retried under the new grant.
Asset-only edits also advance the content revision for that asset set and
require a new revision grant. Worktree switch, placement replacement,
generation change, path replacement/deletion, capability disable, session
close, or loss of the authorizing pairing revokes the stable session and
requires explicit reopen. A content edit within the same authorized session
does not require another user gesture.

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
- `expired`: the session idle/absolute TTL passed, its authorizing pairing was
  revoked or expired, the provider revoked it, or its stable identity no longer
  matches. No further bytes are served; reopening creates a new session.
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

The paired bearer is accepted only by the existing paired authentication
path at the exact trusted control/viewer origin. Grant minting requires the
normal pairing checks to pass: approved, unrevoked and unexpired pairing;
permitted device binding/policy; sufficient `read` scope; and any Lead
confinement for the admitted worktree. A scope check alone is insufficient.
The admitted worktree must be in the pairing's allowed target set. The grant
is bound to that pairing id, device identity/policy, admitted worktree and
stable document session, so revocation, expiry or a changed admission denies
reads immediately and tears down its event stream within five seconds.
Local minting uses the same read admission and the existing `local_admin =
false` policy; it does not promote the local caller or bypass a policy check.

The grant is a fresh random capability for one exact revision and its
explicitly supported document-derived assets. It cannot call control API
operations, fetch arbitrary URLs, write files, or reach another worktree.
`preview.fetch` remains `exec`-scoped and is not used for document bytes.
The bearer is never placed in HTML, a URL, an event, or a document frame.
Paired bootstrap uses an authenticated request to mint a one-time ticket bound
to the pairing, exact origin, admitted worktree and stable session; exchange
consumes it once and produces a grant only if the pairing checks still pass.
Local bootstrap uses an owner-checked local control request and the same
single-use, exact-origin exchange. Missing, expired, mismatched, malformed or
reused tickets fail closed without revealing whether a path exists. Preview
routes check exact `Origin` and reject absent or foreign origins; the ordinary
paired-client CORS allowlist and behavior are not changed.

For a local TUI open, the host mints a one-time preview ticket through its
owner-checked local control connection; the ticket is bound to the viewer
origin and stable session identity and has the same reduced authority as the
paired-derived grant. For a paired browser client, an authenticated request
using the existing bearer first mints a one-time ticket after all normal
pairing and worktree-confinement checks pass. Both bootstrap paths place only
the one-time ticket in the fragment; the viewer removes it before any request
and exchanges it once. No bearer is put in the browser URL.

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

The durable authorization boundary is the selected canonical document plus
the document-derived relative assets explicitly supported by the renderer.
The host canonicalizes each candidate asset on the owning read path, opens it
as a no-follow regular file, verifies it remains below the captured worktree
root, and verifies that it belongs to the referenced asset set. A grant for
`docs/guide.html` does not authorize `docs/secret.txt` merely because that
sibling is inside the root. Asset paths resolve relative to the document
directory; absolute paths, schemes, credentials, traversal, symlink escape,
and cross-origin references are rejected. The host checks placement,
worktree generation, session identity and exact content revision before and
after every range and asset read. A document or asset edit advances the
revision for the set and invalidates old grants; a late read is discarded.

For a live session, the event carries the stable session identity and a
monotonic owner revision sequence. On an accepted revision event, the viewer
stops outstanding reads, discards their responses, and requests the new
revision grant from the owner. If an event is missed or sequence gaps occur,
the owner sends `resync-required`; the viewer performs a bounded revision
resync. A stale event can never select a revision or grant. During temporary
owner outage the previously delivered bytes remain visible as stale, labeled
content. The session remains authorized only until its ordinary TTL or pairing
authorization expires. On reconnect the client reauthenticates the pairing
and asks the same owner to revalidate placement, generation and path; only
then may it obtain a fresh revision grant. If the owner or identity changed,
the session expires and requires explicit reopen. A watchless provider uses
the same session and grant flow for an explicit manual refresh; refresh
samples the current revision and mints a new grant after owner validation.

### Inert HTML rendering contract

HTML parsing runs with resource loading and scripting disabled. Source markup
is never assigned to trusted-viewer `innerHTML` or inserted as trusted DOM
nodes. The viewer builds fresh output from an allowlist of structural and text
tags and safe presentation attributes. It drops scripts, event handlers,
custom elements, forms, frames, objects, embeds, SVG, MathML, meta refresh,
base elements, link preload/import, navigation attributes, and source `style`
elements or attributes. Links become inert text and only viewer-generated
layout CSS is retained. Only relative `img`/`source` references may be resolved.
Supported displayed assets are PNG, JPEG, GIF, WebP and AVIF raster images;
fonts, audio, video, SVG, PDF and other decoder formats are explicitly refused.
The raster path validates and decodes within the listed limits before creating
data URLs. The opaque frame uses `default-src 'none'`, `img-src data:`,
viewer-generated inline presentation styles, `connect-src 'none'`,
`form-action 'none'`, `base-uri 'none'`, `object-src 'none'` and
`navigate-to 'none'`, together with `sandbox=""`. The viewer verifies that
generated markup has no other resource or navigation URL. Qualification
records blocked network attempts through parse, asset conversion, frame load,
and navigation attempts.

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

| Resource                             |                                                             Limit |
| ------------------------------------ | ----------------------------------------------------------------: |
| HTML or text document                |                  1 MiB source bytes, capped before UTF-8 decoding |
| One image/PDF asset                  |                                               16 MiB source bytes |
| Aggregate bytes per document session |                                                            32 MiB |
| One range read                       |                                                            64 KiB |
| Relative asset count                 |                                                               128 |
| Decoded raster                       |                              16 megapixels and 64 MiB RGBA output |
| Active file watchers                 |                                     1 per document, 32 per daemon |
| Browser event connections            |                                      1 per document, 4 per daemon |
| Buffered document events             |                      32; overflow sends one resync-required event |
| Watch update delivery                |           coalesce for 100 ms, at most 10 updates/second/document |
| File grant idle / absolute lifetime  |                                            5 minutes / 30 minutes |
| Event connection idle timeout        |             60 seconds or three missed heartbeat acknowledgements |
| Outstanding bootstrap tickets        |         16 per daemon, 4 per paired identity, 1 per local session |
| Bootstrap ticket lifetime            |                                  30 seconds; one exchange attempt |
| Outstanding file grants              |         32 per daemon, 4 per paired identity, 1 per local session |
| Concurrent range/asset reads         | 4 per grant, 16 per daemon; excess receives bounded busy response |
| Watchless manual-refresh sessions    |           8 per daemon, with the same grant, byte and idle limits |

Exceeding a limit returns a bounded, typed unavailable/limit state, never a
partial success labeled complete. Watch notifications carry identity and new
revision only; the viewer requests fresh bounded ranges. No detached sleeper
is used for expiry: deadlines participate in the host event loop's shared
earliest-deadline calculation. Session close, expiry, worktree switch,
placement replacement, file removal, capability disable and daemon shutdown
revoke the session and close its watchers/connections. A content or asset
revision change invalidates and drains only that revision's grants and reads;
the still-authorized stable session and its watcher/event channel continue
while the owner issues the next revision grant.

Admission reserves count and byte budget atomically before ticket, grant,
watch, stream or read creation. Per-session and daemon-wide counters are both
charged, and failed admission releases partial reservations. Responses are
charged to the aggregate session budget before delivery. Grant idle expiry
resets only after a successful authorized range/asset response or authenticated
heartbeat acknowledgement, not on failed requests or events. Browser close
cannot be reliably observed, so idle and absolute TTLs are the cleanup
backstop. Tickets expire after 30 seconds regardless of activity. No detached
sleeper is used for expiry: deadlines participate in the host event loop's
shared earliest-deadline calculation. Expiry atomically denies reads,
terminates streams, cancels queued reads, drops watches, buffered events,
tickets and grants, and releases all accounting. A temporary owner outage
retains only previously delivered bytes; reconnect reauthenticates and
revalidates the same owner/session. If that check fails, the session expires.
Watchless sessions use explicit manual refresh under the same ticket, grant,
byte and TTL limits.

### Capability matrix and alternatives

| Target                 | Required capability                                                                                                     | If unavailable                                                                                                                   |
| ---------------------- | ----------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------- |
| Local worktree         | Stable worktree identity, bounded no-follow range reads, revision identity, local file watch                            | Keep terminal Files preview; do not open browser file preview                                                                    |
| Paired/remote worktree | Bridge `fs.read` (64 KiB range), stable placement/generation identity, revision identity; bridge watch for live refresh | With read only, allow labeled manual refresh; without bounded read, refuse browser preview and never use a same-path client file |
| Browser                | JavaScript for viewer bootstrap, sandboxed iframe, CSP, range requests; qualified loopback/HTTPS origins                | Disable browser file preview and retain the terminal Files preview                                                               |
| Development service    | Existing discovered target and supported private transport                                                              | Show unavailable state and do not give client browser a remote host loopback URL                                                 |

Target fixture matrix:

| Fixture                                                                   | Access and refresh                                                                                      | Disable/release behavior                                                                                                |
| ------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------- |
| Local owner and client with range reads and watch                         | Open selected file; edits acquire a new revision grant within the existing session                      | Worktree switch, close, TTL or capability disable releases session resources                                            |
| Resident bridge owner in an isolated client namespace                     | Read only owner bytes through a generation-fenced grant; live refresh only with qualified watch         | Link loss marks content stale/unavailable; reconnect revalidates same owner/generation; replacement revokes old session |
| Read-only owner without watch, including bounded whole-file provider tier | Permit only when owner caps before allocation; refresh is explicit and mints a new revision grant       | Manual sessions count against their cap and TTL; absent bounded read refuses open                                       |
| Unsupported provider or placement                                         | No browser access and no same-path client-local fallback                                                | Allocate no ticket, grant, watcher or event stream                                                                      |
| Supported browser fixture                                                 | Enable after opaque sandbox, CSP, bootstrap and range proof for that origin                             | Unsupported browser disables file action while service opening stays available                                          |
| Independent browser-file-preview switch off                               | No browser file bootstrap or preview routes/resources; terminal Files preview and service action remain | Shared control listener and unrelated control routes stay active                                                        |
| Global preview switch off                                                 | Disable both file and service preview actions                                                           | Release browser resources and stop preview-owned resources per existing service lifecycle                               |
| Paired service on a private forward                                       | Open/copy the client-loopback browser-facing forwarded URL; remote service address stays owner-side     | Preserve configured opener and existing generation-bound forward teardown                                               |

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
