# Tasks — THE-3721 (RT-30)

## Implementation

- [x] Add `[serve] health_bind` with validation, example documentation, and the
      env-overlay ratchet disposition.
- [x] Start an isolated health listener on serve startup and stop it on
      shutdown, serving only `GET /health` and `GET /ready`.
- [x] Drive `/ready` from the state database, daemon admission, and configured
      Iroh relay state.
- [x] Add route-isolation and per-dependency readiness tests.
- [x] Document the host-neutral server operating contract, first-boot runbook,
      spend caps, secrets checklist, and server-first upgrade procedure.
- [x] Add the Fly recipe with no services or IPs, a 40 GB `/data` volume,
      snapshot retention 14, always-restart supervision, and 6PN checks.
- [x] Wire `fly config validate` into CI.

## Verification

- [ ] Run the health-listener route and readiness tests in the central test
      gate.
- [ ] Run `fly config validate` against `packaging/fly-server/fly.toml` in CI.
