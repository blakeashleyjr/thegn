# Control wire v1 — golden frames

These files pin the binary layout of every control event frame
(`thegn_proto::control_wire::EventFrame`) at `PROTO_VERSION = 1`. The daemon's
codec and every client library decode them; the `thegn-proto` test
`attach_stream::tests::wire_fixtures` checks that each valid file decodes to
its expected frame and re-encodes **byte for byte**.

Regenerate after an intended change, then review the diff:

```sh
THEGN_UPDATE_SNAPSHOTS=1 cargo test -p thegn-proto wire_fixtures
```

A change that moves the bytes of an existing frame must, in the same commit,
either bump `PROTO_VERSION` (an incompatible change) or advertise a new
`Hello.features` entry (an additive one) — older clients read these files too.

## Frame layout

Every frame is

```text
[tag: u8][len: u32 big-endian][payload: len bytes]
```

`len` is at most 1 MiB (`MAX_WIRE_PAYLOAD`). Over WebSocket, one binary
message carries exactly one frame; over a raw byte stream, frames are simply
concatenated.

| tag | kind            | payload                                                                                                                              |
| --- | --------------- | ------------------------------------------------------------------------------------------------------------------------------------ |
| 0   | `hello`         | JSON `{"proto"[,"proto_min","proto_max"],"server","scopes"[,"features"][,"limits"]}`                                                 |
| 1   | `snapshot`      | pane payload; header `{"session","seq","cols","rows"}`                                                                               |
| 2   | `delta`         | pane payload; header `{"session","seq"}`                                                                                             |
| 3   | `activity`      | UTF-8 JSON text, opaque to the wire                                                                                                  |
| 4   | `lease`         | JSON `{"session","kind"[,"expires_at"]}`; kind is lowercase                                                                          |
| 5   | `pairing`       | JSON `{"pairing_id","label","scope","state"}`; state is lowercase                                                                    |
| 6   | `sessions`      | empty                                                                                                                                |
| 7   | `exit`          | JSON `{"session"[,"code"]}`                                                                                                          |
| 8   | `lagged`        | JSON `{"missed"}`                                                                                                                    |
| 9   | `notice`        | opt-in Lead feed; `[kind: u8 (0 notification, 1 dispatch, 2 automation_run)][opaque JSON text]`; only to subscribers naming its kind |
| 10  | `session_model` | layout session model JSON (layout stream)                                                                                            |
| 11  | `layout_delta`  | layout delta JSON (layout stream)                                                                                                    |
| 12  | `focus_changed` | focus change JSON (layout stream)                                                                                                    |
| 13  | `view_snapshot` | view payload; header `{"topic","epoch","incarnation","rev","schema"[,"stale"[,"stale_since_ms"]]}`                                   |
| 14  | `view_delta`    | view payload; header `{"topic","epoch","incarnation","base_rev","rev"}`                                                              |
| 15  | `view_gone`     | JSON `{"topic","epoch","incarnation"}`                                                                                               |
| 16  | `input_ack`     | JSON `{"seq"}`; attach only for clients advertising `input-ack.v1`                                                                   |

`limits` in `hello` is an optional object of the caps the daemon enforces
(`paste_bytes`, `attach_streams_per_pairing`, ...). It is omitted when empty, a
missing field means "not advertised" (never "unlimited"), and a reader ignores
unknown fields and values of the wrong type.

A **pane payload** is

```text
[header-len: u16 big-endian][header: compact JSON][raw terminal bytes]
```

so terminal output travels unescaped. A **view payload** has the same shape, but
the bytes after the header are the topic's UTF-8 JSON body (see "View stream" in
`docs/superpowers/specs/control-api.md`); tags 10-12 appear only on `GET /v1/views`.
`epoch` and `incarnation` default to `0` when absent from a header; `stale` is
omitted when false. JSON is compact (no whitespace) with
fields in the order shown; optional fields in brackets are omitted when absent.
`hello.features` is omitted when empty, which keeps a featureless `Hello`
identical to the original v1 bytes, and a decoder treats it as empty when
absent.

## Stream contract

The first frame of every attach and event stream is `hello`. On an attach
stream, a `snapshot` at sequence N is the baseline: a `delta` with sequence
`<= N` is stale and is discarded, `N + 1` applies, and anything further ahead
is a gap (reconnect for a resnapshot). `lagged` means deltas are dropped until
the next `snapshot`. A transport that closes without an `exit` frame is a
transport error, never a session exit.

## Files

Valid frames, one per file (`*.bin` is exactly one frame):

| file                      | frame                                                                                                  |
| ------------------------- | ------------------------------------------------------------------------------------------------------ |
| `hello.bin`               | `Hello`, proto 1, scopes read+write, no features                                                       |
| `hello-features.bin`      | `Hello` advertising `example-feature`                                                                  |
| `hello-ranged.bin`        | `Hello` advertising a protocol range (`proto_min`/`proto_max`, additive; a legacy greeting omits both) |
| `snapshot.bin`            | `PaneSnapshot` for `s1` at seq 10, 80×24                                                               |
| `delta.bin`               | `PaneDelta` for `s1` at seq 11 (includes NUL and 0xFF)                                                 |
| `activity.bin`            | `Activity` with a session-tagged JSON body                                                             |
| `lease.bin`               | `Lease` opened, with an expiry                                                                         |
| `pairing.bin`             | `Pairing` approved                                                                                     |
| `sessions.bin`            | `Sessions` (empty payload)                                                                             |
| `exit.bin`                | `SessionExit` for `s1`, code 0                                                                         |
| `lagged.bin`              | `Lagged`, 3 missed                                                                                     |
| `view-snapshot.bin`       | `ViewSnapshot` of a `panel:` topic at rev 7                                                            |
| `view-snapshot-stale.bin` | `ViewSnapshot` of `sessions` at rev 0, `stale` (persisted copy)                                        |
| `view-delta.bin`          | `ViewDelta` of `status`, rev 7 to 8                                                                    |
| `view-gone.bin`           | `ViewGone` for a `panel:` topic                                                                        |
| `input-ack.bin`           | `InputAck` for input sequence 42                                                                       |
| `notice.bin`              | `Notice` of kind `dispatch` with a small JSON object                                                   |

Skew cases (`*.stream` is several concatenated frames):

| file                        | expected client outcome                                      |
| --------------------------- | ------------------------------------------------------------ |
| `skew-unknown-tag.bin`      | decode error: unknown tag 200                                |
| `skew-truncated.bin`        | `delta.bin` minus its last 4 bytes: truncated-frame error    |
| `skew-missing-hello.stream` | snapshot then delta with no `hello`: missing-hello error     |
| `skew-stale-delta.stream`   | hello, snapshot@10, delta@10 (discarded), delta@11 (applied) |
