# Self-hosted iroh relay (optional)

thegn uses iroh's default public relays. Nothing here is needed to run thegn. These files let an owner run their
own relay on one public Linux host with systemd and a DNS name. The relay is not part of thegn's release artifacts;
it is the separate upstream `iroh-relay` binary.

- `config.toml.tmpl`: relay config template (LetsEncrypt TLS, QUIC address discovery).
- `render.py`: fills in the host name and ACME contact, validates them and checks the TOML parses.
- `iroh-relay.service`: hardened systemd unit (dynamic user, no new privileges, read-only root).
- `check.sh`: health probe, `GET https://<host>/healthz` with certificate verification.

## Before you start

- Python 3.11+ to render the config and curl to run the health probe.
- A DNS `A`/`AAAA` record for the relay host pointing at the machine.
- Open the firewall: TCP 443 (relay HTTPS and TLS-ALPN-01 certificate issuance/renewal), TCP 80 (captive portal),
  UDP 7842 (QUIC address discovery).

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

By default anyone may relay through the server. To require a shared bearer token, uncomment
`access.shared_token = []` in `/etc/iroh-relay/config.toml` and create the secret file before restarting. Upstream
applies the environment override and refuses to start if the secret is missing:

```sh
sudo sh -c 'umask 077; printf "IROH_RELAY_ACCESS_TOKEN=%s\n" "$(openssl rand -hex 32)" > /etc/iroh-relay/env'
sudo systemctl restart iroh-relay
```

Clients must then send `Authorization: Bearer <token>` (or `?token=` in the relay URL). Never commit the token.

## Troubleshooting

- Crash at start-up mentioning memory mappings: remove `MemoryDenyWriteExecute=yes` from the unit first.
- No certificate: check that public TCP 443 reaches the relay's TLS listener and the DNS record resolves to this host.
