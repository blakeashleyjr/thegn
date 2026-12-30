# Iroh relay hosting

Owner decision (2026-12-12): thegn uses iroh's default relays, which number 0 (n0) runs. Self-hosting
a relay is an optional override. Nobody has to provide a host or a DNS name for the default.

A relay forwards end-to-end encrypted QUIC packets between two iroh endpoints. An endpoint
registers with its home relay; peers commonly establish a connection through that relay first, then
try to establish a direct path. Once direct connectivity succeeds, application traffic no longer
uses the relay. The relay can still see endpoint registration even when traffic later goes direct.
A relay can also help with address discovery (QUIC address discovery tells an endpoint its public
address).

Sources: thegn at the commit that adds this file, `iroh` 1.6.0 and `iroh-relay` 1.6.0 (the versions
in `Cargo.lock`). Claims marked _unverified_ were not checked against source.

## What thegn uses today, by transport

| Transport                               | Code                                                                                                                 | Relay                                                                                                   | Address lookup                                               |
| --------------------------------------- | -------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------ |
| Direct control (`thegn pair direct`)    | `crates/thegn-svc/src/control/iroh.rs` `bind_direct`, `crates/thegn-svc/src/control/client.rs` `iroh_control_stream` | None. Both sides use `presets::Minimal` with `RelayMode::Disabled`. The client refuses relay addresses. | None (`clear_address_lookup()`). Concrete IP addresses only. |
| Call-home reach (sandbox to compositor) | `crates/thegn-svc/src/iroh_reach.rs` `IrohHome::bind`                                                                | n0 (`presets::N0`).                                                                                     | n0 pkarr publish and resolve, plus n0 DNS lookup.            |
| Relayed control (`serve --iroh-relay`)  | `crates/thegn-svc/src/control/iroh.rs` `bind_control`                                                                | The relays that `[serve.iroh]` selects.                                                                 | None (`clear_address_lookup()`).                             |
| Phone pairing (`thegn pair phone`)      | `crates/thegn-host/src/cmd/pair.rs`                                                                                  | Same as the control listener it pairs with.                                                             | None. The invitation carries the paths.                      |

Points to note:

- Phones pair over iroh. `thegn pair phone` prints an invitation with the control listener's endpoint
  id, direct addresses and relay URLs. A phone code cannot be redeemed over HTTP.
- A phone uses a relay only when its invitation lists one: from `thegn serve --iroh-relay` (dev
  channel only) or from `--relay-url`.
- The call-home listener is opt-in. The host must be built with the `iroh`
  feature and started with `THEGN_IROH=1` (`crates/thegn-host/src/iroh_home.rs`). The end-to-end
  Fly call-home path also needs a sandbox image containing the `tg-agent` dialer. The current Fly
  image boots `sshd` and does not include `tg-agent`; the ignored live test requires a suitable image
  through `FLY_IMAGE` (`crates/thegn-svc/tests/iroh_fly_live.rs`).
- **Call-home has no relay config key.** `[serve.iroh] relay` and `relay_urls` select relays for the
  control listener only. For call-home the n0 preset is hard-coded at
  `iroh_reach.rs` (`Endpoint::builder(iroh::endpoint::presets::N0)`). A key such as
  `[iroh] relay = "n0" | "disabled" | "<url>"` is planned as a follow-up (see the end of this page).
  Until it lands, a self-hosted relay cannot be selected for call-home without a code change.
- The sandbox-side dialer (`thegn-agent`) is not in this workspace. Its relay settings are
  _unverified_.

## The default: n0's relays

`presets::N0` (`iroh-1.6.0/src/endpoint/presets.rs`) sets three things:

1. The default relay map (`iroh-1.6.0/src/defaults.rs`, module `prod`):
   - `use1-1.relay.n0.iroh.link` (North America east)
   - `usw1-1.relay.n0.iroh.link` (North America west)
   - `euc1-1.relay.n0.iroh.link` (Europe)
   - `aps1-1.relay.n0.iroh.link` (Asia-Pacific)
2. `PkarrPublisher::n0_dns()`, which publishes a signed record to `https://dns.iroh.link/pkarr`
   (`N0_DNS_PKARR_RELAY_PROD` in `iroh-1.6.0/src/address_lookup/pkarr.rs`).
3. `PkarrResolver::n0_dns()` and `DnsAddressLookup::n0_dns()`, which look up other endpoints through
   the same n0 service.

`presets::N0DisableRelay` also exists: n0 address lookup with relays off. Thegn does not use it.

### What n0 can see

When call-home uses n0, n0's servers can see:

- **Relays:** endpoint ids, registration and connection timing, and byte volume. The source IPs of
  relay connections are visible to the relay. It forwards encrypted QUIC packets; endpoint keys are
  held by the peers, so the relay cannot read their content.
- **Address lookup (`dns.iroh.link`):** the published record for the home endpoint id. By default
  the publisher uses `AddrFilter::relay_only()` (`pkarr.rs`, "only relay addresses are published by
  default"), so the signed record identifies the endpoint and its address fields hold the home
  relay URL, not direct IP addresses. Thegn does not change that filter. Separately, n0 can see the
  source IP on HTTPS publish and resolve requests. For conventional recursive DNS lookups, the
  authoritative server typically sees the resolver's IP address.

**n0's terms of service, privacy policy and data retention were not verified by this programme.**
Read them before you rely on the default for anything sensitive.

### If n0 is down

Only connections that need the relay path fail. Connections that already found a direct path keep
working, and `thegn serve --iroh-direct` never uses a relay. A new call-home connection between two
peers behind NAT may fail to start while n0 relays or lookup are unreachable.

## Optional: a self-hosted relay

Changing only the relay map does not remove n0 from address lookup: `presets::N0` configures pkarr
publication and pkarr/DNS lookup separately from its relay map. n0 can still receive the signed
record, including a custom relay URL, and serve lookup traffic. Removing those dependencies also
requires a different lookup or address-distribution path for both peers. The selector override below
is planned and does not exist yet.

### Placement

| Aspect                      | (a) VPS with public IP and DNS name                                                | (b) Home host with port-forward and DDNS                                | (c) Home host behind Tailscale Funnel                                                                                                                |
| --------------------------- | ---------------------------------------------------------------------------------- | ----------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------- |
| TLS certificate             | Let's Encrypt on the VPS (`cert_mode = "LetsEncrypt"`)                             | Let's Encrypt on the home host via DDNS                                 | HTTPS terminates on the home node's `tailscaled` using its automatic certificate. Raw TCP passes TLS through; TLS-terminated TCP ends TLS at Funnel. |
| UDP 7842 for QUIC discovery | Yes                                                                                | Yes, if the router forwards UDP                                         | No. Funnel listens on TCP 443, 8443 or 10000, not UDP.                                                                                               |
| Monthly cost                | About US$4-6 for a small VPS (_approximate, unverified_)                           | No extra cost beyond DDNS (_unverified_)                                | No extra cost on Tailscale's free plan (_unverified_)                                                                                                |
| Exposure                    | The VPS's public relay DNS and listener. Direct connections expose peer addresses. | The home IP is public in DNS. Direct connections expose peer addresses. | Home IP stays private from public relay DNS/listener. Direct connections expose peer addresses; Tailscale sees Funnel metadata.                      |
| What the relay sees         | Endpoint ids, client IPs, timing, byte volume. Never content.                      | Same                                                                    | Same, plus Tailscale sees connection metadata.                                                                                                       |
| If relay process is down    | Relay path fails. Direct paths still work.                                         | Relay path fails. Direct paths still work.                              | Relay path fails. Direct paths still work.                                                                                                           |
| If home endpoint is down    | The relay cannot route clients to an offline endpoint.                             | The endpoint is unreachable.                                            | The endpoint or Funnel is unreachable.                                                                                                               |

Funnel's [requirements and limitations](https://tailscale.com/docs/features/tailscale-funnel#requirements-and-limitations)
list its public ports. The [Funnel CLI reference](https://tailscale.com/docs/reference/tailscale-cli/funnel)
covers HTTPS termination, raw TCP forwarding and TLS-terminated TCP forwarding.

**Recommendation: (a), a small VPS.** It is the only option that runs QUIC address discovery and does
not publish the home IP in the relay's public DNS or listener. Direct connections can still expose
the addresses used by peers. A home relay process can remain up while the home endpoint is offline,
but it cannot route a client to that offline endpoint.

### Example config

`iroh-relay` reads a TOML file passed with `--config-path`. Field names below are from
`iroh-relay-1.6.0/src/main.rs` (`Config`, `TlsConfig`, `Limits`, `AccessConfig`). Replace
`relay.example.com` and the contact address.

```toml
# /etc/iroh-relay.toml
enable_relay = true
http_bind_addr = "[::]:80"
enable_quic_addr_discovery = true

# Open relay with rate limits (see "Access control" below).
access = "everyone"

enable_metrics = true
metrics_bind_addr = "127.0.0.1:9090"

[tls]
hostname = "relay.example.com"
cert_mode = "LetsEncrypt"
cert_dir = "/var/lib/iroh-relay/certs"
contact = "admin@example.com"
# https_bind_addr defaults to port 443 and quic_bind_addr to UDP 7842.

[limits]
# The client receive limit applies per client connection. Aggregate bandwidth
# and connection admission rate are not capped by this example.

[limits.client.rx]
bytes_per_second = 1048576
max_burst_bytes = 4194304
```

Run it with:

```sh
iroh-relay --config-path /etc/iroh-relay.toml
```

Notes on the fields:

- `cert_mode` takes `"Manual"`, `"LetsEncrypt"` or `"Reloading"`. The enum has no serde rename, so
  the spelling is the variant name. `Manual` reads `manual_cert_path` and `manual_key_path`
  (default `<cert_dir>/default.crt` and `<cert_dir>/default.key`).
- `enable_quic_addr_discovery` defaults to `false` and requires a `[tls]` section.
- `prod_tls` defaults to `true` (Let's Encrypt production). Leave it.
- `metrics_bind_addr` defaults to `http_bind_addr` with port 9090, which is public. Bind it to
  localhost as above.
- `relay_urls` defaults to `https://` URLs derived from `tls.hostname`.
- The `[limits.client.rx]` values above are examples, not tuned values. They limit incoming bytes
  per client connection. Aggregate bandwidth and connection admission rate remain uncapped here;
  `accept_conn_limit` and `accept_conn_burst` are accepted but unimplemented by iroh-relay 1.6.0.

### Firewall

| Port | Protocol | Purpose                                                 | Open to                    |
| ---- | -------- | ------------------------------------------------------- | -------------------------- |
| 80   | TCP      | HTTP captive portal                                     | Anyone                     |
| 443  | TCP      | Relay over HTTPS and TLS-ALPN-01 certificate validation | Anyone                     |
| 7842 | UDP      | QUIC address discovery (`DEFAULT_RELAY_QUIC_PORT`)      | Anyone                     |
| 9090 | TCP      | Metrics                                                 | Nobody (bind to localhost) |

The built-in [ACME integration](https://github.com/n0-computer/tokio-rustls-acme)
uses TLS-ALPN-01 on the TLS listener. Port 80 serves the captive portal in TLS mode.

### Access control

**Recommendation: an open relay (`access = "everyone"`) with `[limits.client.rx]`.** Reasons:

- The relay only ever sees ciphertext, so an unknown client cannot read thegn traffic.
- A client's endpoint id is not known until it connects, and the relay runs on another machine.
- `thegn pair list --json` shows a client endpoint id (`bound_peer`) for phone tokens only. The
  `--endpoint-id` of `thegn pair direct new` and `thegn pair phone` is the daemon's.
- `access` is read once at startup (`main.rs`, `relay_config.access = cfg.access...`). Changing an
  allowlist needs a relay restart. `cert_mode = "Reloading"` reloads certificates only.

The cost of an open relay is that anyone can use its bandwidth. The per-client receive limit can
reduce incoming bandwidth per connection, but this example does not cap aggregate bandwidth or
connection admission rate.

Alternatives, if the relay must be closed:

- **Allowlist plus a sync step:** `access.allowlist = ["<endpoint id>", ...]`. Needs code: pairing
  would have to record each client's iroh endpoint id, expose it in `pair list --json`, and an export
  command would rewrite the list and restart the relay. See follow-up 2.
- **HTTP callback:** `access.http = { url = "...", bearer_token = "..." }`. The relay POSTs with an
  `X-Iroh-Endpoint-Id` header and admits the endpoint only on `200` with body `true`. The daemon sits
  behind NAT, so the URL would need its own reachable endpoint.
- **Shared token:** set `access.shared_token = ["placeholder"]` (or the equivalent TOML table
  shown below) to select shared-token mode. `IROH_RELAY_ACCESS_TOKEN` replaces the configured token
  only inside that mode; setting the variable while `access = "everyone"` remains in force does not
  enable token access. The iroh client can send it: `RelayConfig::with_auth_token` and
  `RelayMap::with_auth_token` set an `Authorization: Bearer` header
  (`iroh-relay-1.6.0/src/client.rs`, `relay_map.rs`). Thegn would need code to set it, and the token
  would have to reach every sandbox.

  ```toml
  access.shared_token = ["placeholder"]
  ```

### Owner checklist (self-hosting only)

Not needed for the default. If you self-host:

- [ ] A VPS with a public IPv4 (and IPv6 if available).
- [ ] A DNS A (and AAAA) record, for example `relay.example.com`, pointing at it.
- [ ] Ports 80/TCP, 443/TCP and 7842/UDP open. Port 9090 closed.
- [ ] The TLS key stays on the VPS. Let's Encrypt issues it there into `cert_dir`. Decide who has
      shell access to that host.
- [ ] A contact address for Let's Encrypt.
- [ ] The relay config key (follow-up 1) merged, and thegn pointed at the relay URL.

## Follow-ups

1. Add a relay selector (`[iroh] relay = "n0" | "disabled" | "<url>"`) and wire it into
   `iroh_reach.rs`. This follow-up is not filed yet; it must preserve the distinction between the
   relay map and address lookup, since changing the relay map alone leaves the n0 publisher and
   resolvers enabled. The selector should affect only the opt-in call-home endpoint. Enroll the
   daemon and each sandbox endpoint that will actually use the relay; the control
   listener, which phones pair with, already has its own `[serve.iroh]` selector. Needs code.
2. Only if an allowlist is ever wanted: record each redeeming call-home client's iroh endpoint id,
   expose those ids in the appropriate endpoint inventory, and add an allowlist export command.
   Phone tokens already record theirs as `bound_peer`. Needs code.

## Unverified

- n0's terms of service, privacy policy and data retention.
- VPS, DDNS and Tailscale prices.
- Funnel's TLS termination behavior and protocol/port limits (see the linked Tailscale docs).
- The relay settings of the sandbox-side `thegn-agent` dialer.
