- [x] Add a 64 KiB `fs.read` range RPC over the resident bridge.
- [x] Use no-follow regular-file opens and return remote file length and
      modification time with exact binary bytes.
- [x] Add bridge round-trip coverage for binary ranges, request limits, and
      symlink refusal.
- [x] Record provider capability tiers and explicit remaining qualification in
      `docs/remote-document-capabilities.md`.
- [ ] Bind UI read and watch requests to immutable placement identity and
      worktree generation; invalidate on host replacement or generation change.
- [ ] Integrate remote bytes with image, PDF, and browser HTML-with-assets
      rendering; keep stale local paths out of the request path.
- [ ] Qualify link loss/reconnect, teardown/revocation, and automatic refresh
      across isolated client/workspace namespaces. Offer labeled manual refresh for
      providers without notifications.
