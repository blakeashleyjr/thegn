# Client protocol conformance

The conformance suite is one scripted client session whose transcript must be the same over every transport.
It lives in `crates/thegn-client/tests/conformance/mod.rs` and runs against the real control router with a scripted daemon behind it.

## What the script checks

The script drives a client through these steps and records what it observed, one line each:

1. A plain request (`list_sessions`).
2. The `Hello` greeting arrives first, with the protocol version, the supported range (`proto_min..=proto_max`), the server label and the `input-ack.v1` feature.
3. Attach: the snapshot, then a delta.
4. A burst of ten sequenced input chunks.
   The first acknowledgment is lost and the connection is then severed mid-burst.
5. The reconnect resnapshots (`Reconnecting`, then a new `Hello` and snapshot); a delta at or behind the new snapshot is discarded, not delivered.
6. Every byte of the burst reaches the program exactly once and in order, with no duplicate after the replay.
7. A keyed mutation (`Idempotency-Key`) retried after a lost response runs once.
8. An unkeyed mutation with a lost response is surfaced to the caller and never retried by the client.
9. An unknown session is refused before the greeting.

## The five transports

| Transport  | How the client reaches the daemon                                                    |
| ---------- | ------------------------------------------------------------------------------------ |
| in-process | The native transport over in-memory duplex streams; no socket.                       |
| unix       | The daemon's unix socket (peer uid, no token).                                       |
| tcp        | Loopback TCP with a bearer token (`Endpoint::Tcp`).                                  |
| web origin | Loopback TCP named by an `http://host:port` origin and a bearer token (`Web`).       |
| iroh       | A direct Iroh QUIC connection, with a device-bound token (`--features iroh`).        |

With `--features iroh-test-relay` the suite also runs Iroh through an in-process relay, dialed relay-only.
The test `every_transport_produces_the_same_transcript` runs the script over each transport and fails if any transcript differs from the first.

## Running it

```sh
cargo nextest run -p thegn-client --features iroh-test-relay --test attach_integration conformance::
```

CI runs it as part of the `binary(attach_integration)` selection of the `check-features` CI job (`just check-features`, which enables `iroh-test-relay`).
Each run prints the transcript for every transport.

## Running it against another client implementation

The script is a sequence of calls on the `thegn_client::Client` surface, and a transport is anything that implements `thegn_client::Transport` (request, websocket, sleep).
To check a different carrier or a re-implementation of the transport:

1. Implement `Transport` for it, or add a variant to `Via` in `crates/thegn-client/tests/via/mod.rs` that serves the router over your carrier and returns your transport from `Served::transport()`.
2. Add the variant to `every_transport()`.
3. Run the command above.

The script needs the test harness's scripted daemon (fixed session `s1`, snapshots 5 and 20, the stale delta 19 and delta 21, the `/v1/notify` push counter) and its fault injection (lost acknowledgment, severed connection, dropped response).
A real `thegn serve` daemon provides none of that, so a client in another language cannot yet replay the script against one and match the transcript.
Packaging the scripted daemon as a runnable fixture is the follow-up that would allow it.

The wire contract the lines pin is documented in `docs/api/control-v1.json` and the wire fixtures under `test/wire-fixtures/v1/`.

## Not yet covered

The pairing exchange, views resubscription and scope refusal are checked by their own tests (`views_integration.rs`, the control-router tests) but are not yet steps of this script.
