# THE-3213 observer attach is read-only and read-scoped

## Why

An observer attach was not read-only. The HTTP WebSocket and gRPC attach
handlers required the write-scoped `sessions.attach` row for every attach, and
the WebSocket pump forwarded input and resize from any client, observer or not.
A read-scoped viewer could not watch a session, and an observer holding write
could still type into and resize the PTY.

## What changes

- `thegn_core::control::required_attach_scope(observer)` returns `read` for an
  observer and the `sessions.attach` row (`write`) for an interactive attach.
  The verb row stays `write`: it is the catalog's ceiling and the audit scope.
- HTTP WebSocket attach and gRPC `Attach` check the scope through that
  function. Iroh serves the same HTTP router and needs no change.
- The WebSocket pump refuses an observer's text input, binary stdin and resize
  with a `no_scope` error frame, audits only the first refusal per stream, and
  keeps the stream open. Interactive attach is unchanged.
- gRPC carries no upstream on `Attach` (input and resize are the separate
  write-scoped RPCs), so only the scope check changes there.

Out of scope: re-auth of live streams (THE-3124) and input acks.
