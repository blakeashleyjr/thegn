# Iroh relay hosting

Owner decision (2026-12-12): thegn uses iroh's default relays, which number 0 (n0) runs. Self-hosting
a relay is an optional override. Nobody has to provide a host or a DNS name for the default.

A relay forwards end-to-end encrypted QUIC packets between two iroh endpoints when they cannot reach
each other directly. Iroh tries a direct path first and uses the relay only as a fallback. A relay
also helps with address discovery (QUIC address discovery tells an endpoint its public address).

Sources: thegn at the commit that adds this file, `iroh` 1.6.0 and `iroh-relay` 1.6.0 (the versions
in `Cargo.lock`). Claims marked _unverified_ were not checked against source.

## What thegn uses today, by transport

| Transport                               | Code                                                                                                                 | Relay                                                                                                   | Address lookup                                               |
| --------------------------------------- | -------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------ |
| Direct control (`thegn pair direct`)    | `crates/thegn-svc/src/control/iroh.rs` `bind_direct`, `crates/thegn-svc/src/control/client.rs` `iroh_control_stream` | None. Both sides use `presets::Minimal` with `RelayMode::Disabled`. The client refuses relay addresses. | None (`clear_address_lookup()`). Concrete IP addresses only. |
| Call-home reach (sandbox to compositor) | `crates/thegn-svc/src/iroh_reach.rs` `IrohHome::bind`                                                                | n0 (`presets::N0`).                                                                                     | n0 pkarr publish and resolve, plus n0 DNS lookup.            |
| Phone pairing (`thegn pair new`)        | `crates/thegn-host/src/cmd/pair.rs`                                                                                  | Not iroh. Bearer-token HTTP.                                                                            | Not applicable.                                              |

Points to note:

- Phones do not use an iroh relay today. Phone pairing is bearer-token HTTP, and the iroh direct
  control path refuses relay addresses.
- The only relayed path is call-home. `crates/thegn-svc/tests/iroh_fly_live.rs` is a live test of it
  against the real n0 relays.
- **There is no relay config key.** No `relay = "n0"` key exists, and the n0 preset is hard-coded at
  `iroh_reach.rs` (`Endpoint::builder(iroh::endpoint::presets::N0)`). A key such as
  `[iroh] relay = "n0" | "disabled" | "<url>"` is planned as a follow-up (see the end of this page).
  Until it lands, a self-hosted relay cannot be selected without a code change.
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

- **Relays:** the endpoint ids of both peers, the client IP addresses that connect to the relay, when
  connections open and close, and how many bytes pass through. They forward only encrypted QUIC
  packets. The TLS keys are held by the endpoints, so the relay cannot read the content.
- **Address lookup (`dns.iroh.link`):** the published record for the home endpoint id. By default
  the publisher uses `AddrFilter::relay_only()` (`pkarr.rs`, "only relay addresses are published by
  default"), so the record holds the endpoint id and its home relay URL, not its IP addresses. Thegn
  does not change that filter. Lookups also tell n0 which endpoint ids are being looked up, and from
  which IP address.

**n0's terms of service, privacy policy and data retention were not verified by this programme.**
Read them before you rely on the default for anything sensitive.

### If n0 is down

Only connections that need the relay path fail. Connections that already found a direct path keep
working, and direct control never uses a relay. A new call-home connection between two peers behind
NAT may fail to start while n0 relays or lookup are unreachable.

## Optional: a self-hosted relay

Self-hosting removes n0 from the path. It needs the planned relay config key first.

### Placement

| Aspect                      | (a) VPS with public IP and DNS name                           | (b) Home host, port-forward and dynamic DNS             | (c) Home host behind Tailscale Funnel                             |
| --------------------------- | ------------------------------------------------------------- | ------------------------------------------------------- | ----------------------------------------------------------------- |
| TLS certificate             | Let's Encrypt on the VPS (`cert_mode = "LetsEncrypt"`)        | Let's Encrypt on the home host via the DDNS name        | Funnel terminates TLS with its own certificate (_unverified_)     |
| UDP 7842 for QUIC discovery | Yes                                                           | Yes, if the router forwards UDP                         | No. Funnel carries TCP 443 only (_unverified_).                   |
| Monthly cost                | About US$4-6 for a small VPS (_approximate, unverified_)      | No extra cost beyond a DDNS name (_unverified_)         | No extra cost on Tailscale's free plan (_unverified_)             |
| Exposure                    | The VPS IP only. The home IP stays private.                   | The home IP is public in DNS.                           | The home IP stays private. Tailscale sees the traffic metadata.   |
| What the relay sees         | Endpoint ids, client IPs, timing, byte volume. Never content. | Same                                                    | Same, plus Tailscale sees connection metadata.                    |
| If it is down               | Relay path fails. Direct paths still work.                    | Relay path fails, including when the home host is down. | Relay path fails, including when the home host or Funnel is down. |

**Recommendation: (a), a small VPS.** It is the only option that runs QUIC address discovery and does
not expose the home IP. A home relay also fails exactly when the home host does, which is when a
remote client most needs a fallback.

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
accept_conn_limit = 10.0
accept_conn_burst = 20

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
- The `[limits]` numbers above are examples, not tuned values.

### Firewall

| Port | Protocol | Purpose                                               | Open to                    |
| ---- | -------- | ----------------------------------------------------- | -------------------------- |
| 80   | TCP      | HTTP: Let's Encrypt challenges and the captive portal | Anyone                     |
| 443  | TCP      | Relay over HTTPS                                      | Anyone                     |
| 7842 | UDP      | QUIC address discovery (`DEFAULT_RELAY_QUIC_PORT`)    | Anyone                     |
| 9090 | TCP      | Metrics                                               | Nobody (bind to localhost) |

### Access control

**Recommendation: an open relay (`access = "everyone"`) with `[limits]`.** Reasons:

- The relay only ever sees ciphertext, so an unknown client cannot read thegn traffic.
- A client's endpoint id is not known until it connects, and the relay runs on another machine.
- `thegn pair list --json` prints no endpoint ids (`pairing_id`, `kind`, `scopes`, `label`,
  `parent_id` and timestamps only). Only `thegn pair direct new --endpoint-id` takes an iroh id,
  and that id is the daemon's.
- `access` is read once at startup (`main.rs`, `relay_config.access = cfg.access...`). Changing an
  allowlist needs a relay restart. `cert_mode = "Reloading"` reloads certificates only.

The cost of an open relay is that anyone can use its bandwidth. The rate limits cap that.

Alternatives, if the relay must be closed:

- **Allowlist plus a sync step:** `access.allowlist = ["<endpoint id>", ...]`. Needs code: pairing
  would have to record each client's iroh endpoint id, expose it in `pair list --json`, and an export
  command would rewrite the list and restart the relay. See follow-up 2.
- **HTTP callback:** `access.http = { url = "...", bearer_token = "..." }`. The relay POSTs with an
  `X-Iroh-Endpoint-Id` header and admits the endpoint only on `200` with body `true`. The daemon sits
  behind NAT, so the URL would need its own reachable endpoint.
- **Shared token:** `access.shared_token = ["..."]` (or the `IROH_RELAY_ACCESS_TOKEN` environment
  variable). The iroh client can send it: `RelayConfig::with_auth_token` and
  `RelayMap::with_auth_token` set an `Authorization: Bearer` header
  (`iroh-relay-1.6.0/src/client.rs`, `relay_map.rs`). Thegn would need code to set it, and the token
  would have to reach every sandbox.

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

1. Add a relay config key (`[iroh] relay = "n0" | "disabled" | "<url>"`) and use it in
   `iroh_reach.rs` instead of the hard-coded `presets::N0`. Needs code.
2. Only if an allowlist is ever wanted: record the redeeming client's iroh endpoint id at pairing,
   show it in `pair list --json`, and add an allowlist export command. Needs code.

## Unverified

- n0's terms of service, privacy policy and data retention.
- VPS, DDNS and Tailscale prices.
- Tailscale Funnel's protocol limits (TCP 443 only, no UDP) and its TLS handling.
- The relay settings of the sandbox-side `thegn-agent` dialer.
