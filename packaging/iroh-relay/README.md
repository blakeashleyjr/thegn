# Self-hosted iroh relay (optional)

thegn uses iroh's default public relays. Nothing here is needed to run thegn. These files let an owner run their
own relay on one public Linux host with systemd and a DNS name. The relay is not part of thegn's release artifacts;
it is the separate upstream `iroh-relay` binary.

- `config.toml.tmpl`: relay config template (LetsEncrypt TLS, QUIC address discovery).
- `render.py`: fills in the host name and ACME contact, validates them and checks the TOML parses.
- `iroh-relay.service`: hardened systemd unit (dynamic user, no new privileges, read-only root).
- `check.sh`: health probe, `GET https://<host>/healthz` with certificate verification.

## Before you start

- A DNS `A`/`AAAA` record for the relay host pointing at the machine.
- Open the firewall: TCP 80 (ACME HTTP-01 challenge and captive-portal probe; LetsEncrypt needs it reachable),
  TCP 443 (relay over HTTPS), UDP 7842 (QUIC address discovery).

## Install the relay binary

The relay must be the same version as the `iroh-relay` crate in thegn's `Cargo.lock` (currently 1.6.0). A packaging
test fails when `Cargo.lock` moves and this pin does not.

```sh
cargo install iroh-relay --version =1.6.0 --locked --features server --root "$HOME/.local"
sudo install -m 0755 "$HOME/.local/bin/iroh-relay" /usr/local/bin/iroh-relay
```

## Deploy

Run from a thegn checkout on the relay host, with your host name and contact email:

```sh
sudo python3 packaging/iroh-relay/render.py --hostname relay.example.com --contact you@example.com --output /etc/iroh-relay/config.toml
sudo install -m 0644 packaging/iroh-relay/iroh-relay.service /etc/systemd/system/iroh-relay.service
sudo systemctl daemon-reload && sudo systemctl enable --now iroh-relay
```

`render.py` validates its input before it writes anything, so a typo cannot leave a half-written config. Certificates and ACME state live in `/var/lib/iroh-relay/certs`. Logs: `journalctl -u iroh-relay`.

## Verify

From a network outside the home LAN:

```sh
packaging/iroh-relay/check.sh https://relay.example.com
```

It prints `ok: <url>` and exits 0 when the relay answers `/healthz` with a valid certificate. Otherwise it prints
`down: <url>: <reason>` and exits 1.

## Optional: restrict who can relay

By default anyone may relay through the server. To require a shared bearer token, set `access.shared_token` in
`/etc/iroh-relay/config.toml` (see the comment in the template) and put the real token in `/etc/iroh-relay/env`
instead of the config:

```sh
sudo install -m 0600 /dev/stdin /etc/iroh-relay/env <<<'IROH_RELAY_ACCESS_TOKEN=<long random token>'
sudo systemctl restart iroh-relay
```

Clients must then send `Authorization: Bearer <token>` (or `?token=` in the relay URL). Never commit the token.

## Troubleshooting

- Crash at start-up mentioning memory mappings: remove `MemoryDenyWriteExecute=yes` from the unit first.
- No certificate: check that TCP 80 is reachable from the internet and the DNS record resolves to this host.
