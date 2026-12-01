# Remote document capability matrix

This matrix describes the current document byte and change sources. It does
not claim that the Files preview or a browser page is wired to remote bytes.

| Source                                                  | Whole-file read                             | Ranges                    | Change notifications        | Paired reachability                                                               | Private access                                                                   |
| ------------------------------------------------------- | ------------------------------------------- | ------------------------- | --------------------------- | --------------------------------------------------------------------------------- | -------------------------------------------------------------------------------- |
| Local filesystem                                        | Yes                                         | Local seek                | Native filesystem watcher   | N/A                                                                               | User's local OS account                                                          |
| Resident bridge (paired or SSH)                         | Yes, in bounded chunks                      | Yes, up to 64 KiB per RPC | Recursive `fs.watch` stream | Available while the bridge is connected; automatic reconnect is not yet qualified | Selected bridge connection and its owning remote OS account                      |
| Provider file API (Sprites, Vercel, Fly, VPS, Machine0) | Yes, whole-file API; provider limit applies | No range API              | No document watch API       | Vendor API/exec reachability; no paired file subscription                         | Provider credentials and sandbox identity; some reads may wake a stopped sandbox |

Bridge reads are routed over the connected remote agent and reject a missing,
non-regular, or symlink target. A disconnected bridge returns an error; callers
must not retry against a local path with the same spelling. The returned
modification timestamp is only a change hint, not a unique file or placement
identity. Existing bridge watch events are coarse, coalesced path notifications.
They do not carry a document version, so consumers must re-read and discard
stale results.

Provider file APIs are manual-refresh-only for documents. Their whole-file
fallback is limited by the provider's existing transfer cap (256 MiB for the
shared `ProviderFiles` transfer path); this is a transport ceiling, not a
reasonable browser preview size. The current browser-preview and inline Files
surfaces still use local paths and do not consume these remote capabilities.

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
