# Fix reverse-tunnel connection admission and deadline cleanup

## Why

HUNT-svc-41 found three reverse-tunnel defects (THE-3346):

- Each connection timed out its enqueue onto the shared 32-slot outbound sink
  after `reverse_write_stall_secs`. On a slow but progressing transport with
  many busy connections, a healthy connection could wait that long for a slot
  and was closed and counted as `write_stall` although the tunnel never
  stalled.
- After an idle, lifetime or write-stall deadline, a connection kept its
  inbound channel open until its Close frame was queued and its local stream
  shut down. Peer data for it could fill that channel and block the shared
  read loop for every connection on the tunnel.
- The sandbox endpoint always used the built-in cap of 256 connections and an
  unclamped semaphore, ignoring `forward.reverse_max_connections`.

## What Changes

- Connections no longer time out their enqueue onto the shared sink. The sink
  task's write timeout remains the only shared-tunnel stall detector; when it
  fires, the tunnel run ends and every waiting enqueue fails.
- A connection closes its inbound channel as soon as its deadline loop exits,
  so the read loop's send for that id fails immediately.
- The host passes a non-default `forward.reverse_max_connections` to
  `bridge-revtunnel --max-connections`, and the sandbox clamps the cap to
  Tokio's permit limit like the host.

## Impact

`thegn-svc` revtunnel, `thegn-host` reverse-tunnel supervisor and the hidden
`bridge-revtunnel` command. An older in-sandbox bridge that lacks
`--max-connections` is only affected when the cap is configured away from its
default; the resident bridge is shipped from the same build as the host.
