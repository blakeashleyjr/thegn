# Idempotency keys for session input

## Why

A client that loses the reply to `sessions.input` cannot know whether the daemon wrote its bytes. Resending can
therefore duplicate terminal input. An optional idempotency key lets an HTTP client retry within a bounded
window and receive the original response without dispatching again.

## What Changes

- HTTP `POST /v1/sessions/{s}/input` accepts an optional `Idempotency-Key` header, scoped to pairing, session
  and key, with a ten-minute in-memory retention window and a 1,000-key daemon-wide cap.
- A request is replayed for the same HTTP request body, including a completed API error. A changed body returns
  conflict; concurrent duplicates wait for the first result. Cancellation releases the pending reservation.
- A replay on the Lead listener performs a non-writing session authorization check before returning its cached
  result.
- Requests without a key retain their current behavior. The key is an HTTP-only feature; gRPC, CLI and MCP
  callers do not send it. Local Unix peers share the local pairing's key space.

## Impact

- **Scope:** `thegn-svc` HTTP control adapter and shared in-memory cache; `thegn-host` shares one cache across
  its HTTP listeners.
- **Compatibility:** additive optional HTTP header; no request schema or other transport changes.
- **Persistence:** process memory only; restarting the daemon forgets cached keys.
