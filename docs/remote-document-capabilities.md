# Remote document capability matrix

This matrix separates host-side bridge reachability from private browser access.
It records transport capabilities and qualification status independently.

| Source                                                  | Whole-file read                                  | Ranges                    | Change notifications        | Paired reachability                                                   | Private access                                                                     | Identity and refresh                                                                                                      |
| ------------------------------------------------------- | ------------------------------------------------ | ------------------------- | --------------------------- | --------------------------------------------------------------------- | ---------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------- |
| Local filesystem                                        | Yes                                              | Local seek                | Native filesystem watcher   | N/A                                                                   | User's local OS account                                                            | Local path; native watcher can refresh local previews                                                                       |
| Resident bridge (paired or SSH)                         | Yes, in bounded chunks                           | Yes, up to 64 KiB per RPC | Recursive `fs.watch` stream | Available to the host process while its bridge connection is active  | **Unavailable to the private browser**; preview routes do not yet consume the bridge | Bridge registry is placement-keyed, but document requests are not generation-fenced or integrated with previews            |
| Provider file API (Sprites, Vercel, Fly, VPS, Machine0) | Yes, whole-file API; provider limit applies       | No range API              | No document watch API       | Vendor API/exec reachability; no paired file subscription             | **Document previews unavailable** until labeled manual refresh is wired with an enforced preview-size cap                 |

Bridge `fs.read` requests are transport-reachable by the host process over the
connected remote agent. The RPC accepts agent filesystem paths directly and
currently rejects missing, non-regular, and final-component symlink targets.
This does not make the bytes reachable through a private browser preview. A
disconnected bridge returns an error; callers must not retry against a local
path with the same spelling. The returned modification timestamp is only a
change hint, not a unique file or placement identity. The bridge registry key
distinguishes the selected SSH host/path or provider sandbox, but document read
and watch APIs do not bind requests to a worktree generation. Existing bridge
watch events are coarse, coalesced path notifications without document
versions. On teardown, the supervisor and registry drop their references, but
an outstanding `Arc` can keep the client alive. Reconnect, stale-result
invalidation, and teardown revocation are not qualified.

Provider file APIs have whole-file transport reachability, but document
previews are unavailable because no preview entry point offers manual refresh
or enforces a preview-size cap. The `ProviderFiles` trait exposes whole-file
reads and provider implementations enforce their own transfer limits; recursive
download additionally rejects files above 64 MiB. The Sprites file endpoint
has a 256 MiB transfer cap. These are transport ceilings, not reasonable
browser preview sizes. The Files surface still constructs a host-local path,
and the private browser action reports remote placements unavailable. Neither
surface currently consumes remote provider reads or bridge notifications.

The current support tier is transport-only for the resident bridge and
unavailable for private browser access and provider document previews. No
isolated client/workspace qualification has been recorded. Automatic refresh,
link-loss reconnect, stale-generation rejection, host-replacement invalidation,
and teardown revocation remain unproven.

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
