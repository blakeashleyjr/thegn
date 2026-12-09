# Remote document capability matrix

This matrix describes the current document byte and change sources. It does
not claim that the Files preview or a browser page is wired to remote bytes.

| Source                                                  | Whole-file read                             | Ranges                    | Change notifications        | Paired reachability                                                               | Private access                                                                   | Identity and refresh                                                                                                      |
| ------------------------------------------------------- | ------------------------------------------- | ------------------------- | --------------------------- | --------------------------------------------------------------------------------- | -------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------- |
| Local filesystem                                        | Yes                                         | Local seek                | Native filesystem watcher   | N/A                                                                               | User's local OS account                                                          | Local path; native watcher can refresh local previews                                                                       |
| Resident bridge (paired or SSH)                         | Yes, in bounded chunks                      | Yes, up to 64 KiB per RPC | Recursive `fs.watch` stream | Available while the bridge is connected; automatic reconnect is not yet qualified | Selected bridge connection and its owning remote OS account                      | Bridge registry is placement-keyed, but document requests are not generation-fenced or integrated with previews            |
| Provider file API (Sprites, Vercel, Fly, VPS, Machine0) | Yes, whole-file API; provider limit applies | No range API              | No document watch API       | Vendor API/exec reachability; no paired file subscription                         | Provider credentials and sandbox identity; some reads may wake a stopped sandbox | Provider identity is required for file API calls; no document request API or automatic refresh integration                 |

Bridge `fs.read` requests are routed over the connected remote agent and reject
a missing, non-regular, or symlink target. A disconnected bridge returns an
error; callers must not retry against a local path with the same spelling. The
returned modification timestamp is only a change hint, not a unique file or
placement identity. The bridge registry key distinguishes the selected SSH
host/path or provider sandbox, but the document read and watch APIs do not
currently bind a request to a worktree generation. Existing bridge watch events
are coarse, coalesced path notifications. They do not carry a document version,
so consumers must re-read and discard stale results. The connected client is
dropped on worktree teardown; automatic reconnect after link loss has not been
qualified.

Provider file APIs are manual-refresh-only for documents. The `ProviderFiles`
trait exposes whole-file reads and provider implementations enforce their own
transfer limits; recursive download additionally rejects files above 64 MiB.
The Sprites file endpoint has a 256 MiB transfer cap. These are transport
ceilings, not reasonable browser preview sizes. The current browser-preview and
inline Files surfaces still use local paths and do not consume these remote
capabilities, so neither provider reads nor bridge notifications currently
refresh those surfaces.

## Follow-ups

- Bind a document preview request and its subscription to an immutable
  placement identity and worktree generation. Reject host replacement,
  generation changes, late replies, and notifications for an old selection.
- Connect bridge and provider reads to the Files preview. Route image and PDF
  bytes through the existing off-loop renderer; expose a labeled manual refresh
  for providers without notifications.
- Serve selected remote HTML and its nested binary assets to the user's browser
  from the selected owner, with same-path local decoys excluded.
- Qualify paired and SSH flows across isolated client/workspace namespaces for
  images, PDFs, HTML assets, link loss/reconnect, revocation on teardown, and
  automatic refresh. Record per-provider evidence and support tiers.
