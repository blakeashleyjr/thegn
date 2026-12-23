# THE-3721 RT-30 server operations, health probe, and Fly recipe

## Why

The host-neutral server image from RT-29 needs an operating contract, an
isolated probe listener, and a first deploy recipe before a server can run
unattended. Operators need readiness that reflects the real database, daemon,
and relay state, and a Fly recipe that exposes no public services or IPs while
keeping the volume and supervision explicit.

## What Changes

- Add `[serve] health_bind`, an optional second listener serving only
  `GET /health` and `GET /ready`; readiness reflects the state database, daemon
  admission, and configured Iroh relay state, isolated from every control and
  pairing route.
- Document the host-neutral server operating contract, first-boot runbook,
  secrets checklist with the host-selectable sealed-store key source, and the
  server-first upgrade procedure with no running agents until RT-48.
- Add `packaging/fly-server/fly.toml` with no services or public IPs, a 40 GB
  `/data` volume with 14-day snapshots, always-restart supervision, top-level
  6PN health checks, and the Fly secret key source.
- Validate the Fly recipe with `fly config validate` in CI.

## Impact

- Roadmap C12, C13, and fly-server-plan A5 (RT-30), building on the RT-29
  `the-3710-server-image` requirements without changing the image artifact
  contract.
- Affected spec capability: `server-operations` (new).
- Adds one config key, `serve.health_bind`, with the config example,
  env-overlay ratchet disposition, validation, and logic tests.
