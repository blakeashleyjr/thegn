## 1. Shared contract foundations

- [x] 1.1 Implement strict YAML inputs, terminal result types, structural JSON Schema export and the portable feature set. Exercise defaults, rejected combinations and the RFC's sharded example.
- [x] 1.2 Pin canonical REAPI directory bytes, digest and executable-bit behavior with a golden fixture.
- [ ] 1.2b Add verified filesystem object storage with atomic publication, deduplication and reference-aware collection.
- [x] 1.3 Implement pure lease transitions and a portable expiry, reassignment and commit-replay vector.
- [x] 1.4 Specify the guest Hello envelope, bounded reader/writer and current/previous protocol/spec negotiation with a golden frame.

## 2. Verify the contract at its consumers

- [ ] 2.1 Replay the lease vector through durable SQLite transactions including concurrent claims, cancel versus commit, restart, artifact visibility and idempotent accounting.
- [ ] 2.2 Exercise a captured dirty worktree with the local executor, verified launch admission and immutable input root.
- [x] 2.3a Add durable attempt identity, authenticated assignment, protocol message types, field-specific negotiation errors and golden assignment framing.
- [ ] 2.3b Add golden vectors for the remaining message variants; implement and prove assignment/cancel/output/result over a real endpoint with bounded backpressure, heartbeat progress, pipe/PTY cursor reconnect or explicit gap, file/cache integrity, durable same-receipt commit replay after acknowledgement loss, and local guest binary black-box qualification. The framing test's synthetic endpoint is only a wire retry vector; it does not implement production receipt persistence.
