# THE-3706 fix-pass handoff

The fix-up is uncommitted on `tg/the-3706`; the baseline commit is `e43c9f8c60c73d5a62d7ec73a9f98c0a27a143d7`. The primary owns the fix-up commit. Changed source/spec paths are `crates/thegn-svc/src/control/iroh.rs`, `crates/thegn-svc/src/control/tests.rs`, and `openspec/specs/control-plane/spec.md`.

Added/updated test coverage:

- `bidi_capacity_is_per_connection_and_refuses_stream_sixty_five` exercises started QUIC streams, per-connection stream admission, independent capacity on a second connection, peer identity, and capacity restoration.
- `connection_deadlines_release_slots_without_expiring_active_streams` covers first-stream expiry, a live stream surviving multiple idle intervals, idle close after the final stream drops, and connection-slot reuse.
- `router_serves_websockets_and_http_siblings_on_one_connection` sends two WebSockets and 50 HTTP requests through Axum on one Iroh connection, checks response status, peer identity, 50 ms request deadlines, and WebSocket usability after HTTP streams close.
- `accept_parks_once_the_endpoint_is_closed` is preserved.

The required ratchet command completed with no `ERROR` output. Builds and tests remain deferred because the lane forbids them; the 50 ms timing and Iroh loopback behavior are not runtime-verified. The handoff directory printed by `python3 scripts/delivery_state.py context THE-3706` was `/home/blake/.local/state/thegn/worktrees/f890319ba9faf0f3ec824076923d810aee3379dd44c27937c96296d4d25b83f8/pipeline/THE-3706/`, but its parent is read-only, so this checked-in handoff is the fallback.

No AgentMemory write/search tool is available in this session. After the primary commits, add the final commit and changed source paths to AgentMemory under `project=thegn`.
