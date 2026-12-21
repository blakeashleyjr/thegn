# Mobile spike (THE-3156, M-SPK-1)

Throwaway. `core/` proves that iroh 1.6 works from a phone-shaped client: one
endpoint, one connection, one bi-stream carrying HTTP/1.1 with keep-alive and
untyped JSON, direct or through a relay. M-SHIP-6 deletes this directory.

## What is here

- `core/`: the standalone package `thegn-mobile-spike-core` (library
  `spike_core`). It has its own `Cargo.lock` and an empty `[workspace]` table,
  and the root `Cargo.toml` excludes `mobile/`, so the root workspace never
  builds it.
- `core/examples/spike-cli.rs`: a desktop driver for the same API.

Because the lockfile is separate, the repo's `cargo deny` and
third-party-notices checks do not see this package's dependencies. That is
accepted for a throwaway spike. The lockfile was pruned from the root
`Cargo.lock`, so every version in it (iroh 1.6.0 included) matches the root.
iroh's default features use the `ring` crypto backend, so the Android build
needs no cmake.

## API

All calls are async methods on `spike_core::Client`:

| Call                                                    | Route                                          |
| ------------------------------------------------------- | ---------------------------------------------- |
| `Client::new(invitation_text, secret_key, token)`       | binds the endpoint; no dial yet                |
| `pair(label) -> Paired { token, pairing_id, approved }` | `POST /v1/pair {code, label}`                  |
| `me() -> Value`                                         | `GET /v1/me`                                   |
| `list_sessions() -> Vec<Value>`                         | `GET /v1/sessions`                             |
| `snapshot_text(session) -> String`                      | `GET /v1/sessions/{s}/snapshot`, ANSI stripped |
| `send_input(session, text, enter)`                      | `POST /v1/sessions/{s}/input {text, enter}`    |
| `path() -> Path::{Direct{addr}, Relay{url}, None}`      | from `Connection::paths()`                     |
| `network_change()`                                      | `Endpoint::network_change()`                   |
| `close()`                                               | closes the connection and the endpoint         |

The library writes nothing to disk. The iroh secret key
(`secret_key_bytes()`) and the bearer token (`token()`) stay in memory and
are handed back for the caller to store. If the connection is gone, the next
call reconnects once; `last_reconnect()` reports how long that took. A `POST`
that failed after it may have been sent is never re-sent, so input is not
doubled.

## Invitation format (provisional)

M-REL-5 is not on this branch, so the spike defines a provisional v2 schema.
Match it to M-REL-5 when that lands; the parsing is all in
`parse_invitation`.

```json
{
  "v": 2,
  "endpoint_id": "<id>",
  "addresses": ["192.0.2.1:4433"],
  "relay_urls": ["https://relay.example/"],
  "code": "<code>",
  "label": "<label>"
}
```

`v`, `addresses`, `relay_urls` and `label` are optional, and unknown fields
are ignored. The invitation needs at least one address or relay URL. The QR
or text form is `thegn-invite:` followed by the same JSON in base64url, with
or without padding. Relay URLs carrying credentials or a query are refused.
When the invitation has relay URLs, the endpoint uses a custom relay map of
exactly those URLs; otherwise relay is disabled. Address lookup is always
cleared.

## Tests and builds

The Mac runs these (`just mobile-remote host=<mac> step=<step> ...`):

- `step=rust-check mobile/spike/core/Cargo.toml`: `cargo ndk -t arm64-v8a check`.
- `step=rust-test mobile/spike/core/Cargo.toml`: the unit tests on the host target.

## Manual check with spike-cli

```sh
cargo run --manifest-path mobile/spike/core/Cargo.toml --example spike-cli -- invite.json
```

Options: `--label L`, `--token T --key HEX` to reuse a stored identity, and
`--print-secrets` to print the token and key (hidden by default). The CLI
pairs, prints `me`, lists sessions, prints the first session's snapshot,
sends `echo spike-ok` with Enter, prints the snapshot again, and ends with
`path: direct <addr>`, `path: relay <url>` or `path: none`, plus
`reconnect: <ms>` if one happened.

`pair direct new` cannot mint a relay-only invitation yet. To get one, start
the dev daemon with `serve --iroh-relay`, run `pair direct new` with any
placeholder `--address` (one is required), then edit the JSON by hand: set
`"addresses": []` and add `"relay_urls": ["<url printed by serve --iroh-relay>"]`.
