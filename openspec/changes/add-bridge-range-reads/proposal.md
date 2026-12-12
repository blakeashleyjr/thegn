# Read and refresh documents from the owning remote worktree

The resident bridge binds a client to a remote worktree location and streams
filesystem notifications. Add bounded reads and connect them to document
previews so image, PDF, and static HTML assets come from the selected owner,
even when the client has a same-spelled local path. Authorize requests and
subscriptions against immutable placement identity and worktree generation.
Revoke stale browser access and document sessions when the host or generation
changes, reconnect subscriptions after link loss, and refresh previews from
owner notifications. Providers without notifications may expose a labeled
manual refresh only after the read path enforces an explicit preview cap.

## Scope

- Add `fs.read` for one regular file range, capped at 64 KiB, returning the
  offset, opened file length, modification timestamp, and raw bytes.
- Bind reads and watches to the selected worktree root, immutable placement
  identity, and generation. Reject out-of-root paths and invalidate stale
  replies, URLs, and notifications.
- Route Files image and PDF reads, browser range requests, and HTML assets to
  the selected bridge owner. Never fall back to a same-path local file.
- Re-establish authorized watches after link loss, refresh open documents on
  owner notifications, and revoke document sessions and release resources on
  teardown.
- Provide a labeled manual refresh for supported providers without
  notifications, with a preview size cap enforced by the read path.
- Qualify image, PDF, HTML assets, refresh, reconnect, replacement,
  generation invalidation, and teardown across isolated client/workspace
  namespaces. Record provider capability and qualification evidence.

## Out of scope

Provider range reads remain unsupported. Provider previews may use bounded
whole-file reads after the manual-refresh path is implemented and qualified.
