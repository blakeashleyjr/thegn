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
accepted for a throwaway spike. The lockfile is the root `Cargo.lock` pruned by
cargo, so every version in it (iroh 1.6.0 included) matches the root;
`just test-mobile-tools` checks that. To regenerate it, copy the root
`Cargo.lock` to `mobile/spike/core/` and run
`cargo metadata --manifest-path mobile/spike/core/Cargo.toml` (never
`cargo update`). A workspace version bump needs the same regeneration, because
`release prepare` updates only the root lock. iroh's default features use the
`ring` crypto backend, so the Android build needs no cmake.

## API

All calls are async methods on `spike_core::Client`:

| Call                                                         | Route                                              |
| ------------------------------------------------------------ | -------------------------------------------------- |
| `Client::new(invitation_text, secret_key, token)`            | binds the endpoint; no dial yet                    |
| `Client::new_relay_only(invitation_text, secret_key, token)` | binds with IP transports disabled for relay checks |
| `pair(label) -> Paired { token, pairing_id, approved }`      | `POST /v1/pair {code, label}`                      |
| `me() -> Value`                                              | `GET /v1/me`                                       |
| `list_sessions() -> Vec<Value>`                              | `GET /v1/sessions`                                 |
| `snapshot_text(session) -> String`                           | `GET /v1/sessions/{s}/snapshot`, ANSI stripped     |
| `send_input(session, text, enter)`                           | `POST /v1/sessions/{s}/input {text, enter}`        |
| `path() -> Path::{Direct{addr}, Relay{url}, None}`           | from `Connection::paths()`                         |
| `network_change()`                                           | `Endpoint::network_change()`                       |
| `close()`                                                    | closes the connection and the endpoint             |

The library writes nothing to disk. The iroh secret key
(`secret_key_bytes()`) and the bearer token (`token()`) stay in memory and
are handed back for the caller to store. If the connection is gone, the next
call reconnects once; `last_reconnect()` reports how long that took. A `POST`
that failed after it may have been sent is never re-sent, so input is not
doubled.

## Invitation format

The parser follows the M-REL-5 wire contract. Input is capped at 4 KiB before
trimming, omitted `v` means v1, and v1 cannot contain relay URLs. V2 can contain
direct addresses, relay URLs, or both. Unknown and duplicate fields are
rejected, as are invalid field types.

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

`v`, `addresses`, `relay_urls` and `label` are optional. The invitation needs
at least one address or relay URL. The QR or text form is `thegn-invite:`
followed by the same JSON in base64url, with or without padding. Relay URLs
must use HTTPS, have a host, and contain no credentials, query or fragment.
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

Options: `--label L`, `--token T --key HEX` to reuse a stored identity,
`--relay-only` to disable IP transports, and `--print-secrets` to print the
token and key (hidden by default). The CLI pairs, prints `me`, lists sessions,
prints the first session's snapshot,
sends `echo spike-ok` with Enter, prints the snapshot again, and ends with
`path: direct <addr>`, `path: relay <url>` or `path: none`, plus
`reconnect: <ms>` if one happened.

For a relay smoke check, run a disposable shell session and start the dev
daemon with `serve --iroh-relay --no-pair-url`. Set `serve.iroh.relay` to
`custom` with a working URL in `serve.iroh.relay_urls`, or to `n0`. Mint an
invitation with read and write scope and no direct addresses:

```sh
thegn pair direct new --endpoint-id <peer-id> --relay-url <relay-url> \
  --scope read,write --out invite.json
cargo run --manifest-path mobile/spike/core/Cargo.toml --example spike-cli -- \
  invite.json --relay-only
```

The CLI should complete pair, `me`, session list, snapshot, input and the
follow-up snapshot, then report `path: relay <url>`. `--relay-only` removes IP
transports from the client endpoint; a relay-only invite by itself can still
upgrade to a direct path when IP transports are available. Keep the reported
path as the observed result.

The standalone package lists 391 packages in its lockfile. Repository
`cargo deny` and third-party-notices checks do not inspect this lockfile; that
is accepted for this throwaway spike and M-SHIP-6 deletes the package.
