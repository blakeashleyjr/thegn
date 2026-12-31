# Server operations

## ADDED Requirements

### Requirement: Isolated health probe listener

`[serve] health_bind` SHALL be an optional numeric IP:port string, empty by
default and validated by `config validate` and serve startup. When non-empty,
`thegn serve` SHALL bind a separate listener serving only `GET /health` and
`GET /ready`; every other path, including control API, browser bundle, pairing,
and gRPC routes, SHALL be absent from that listener. The listener SHALL start
before Iroh relay setup so it can report a relay that is down at boot, and SHALL
stop on the serve shutdown token.

`GET /health` SHALL report liveness. `GET /ready` SHALL return HTTP 503 unless
the state database answers a query, the control listeners have finished
starting, the Iroh control listener (when enabled, in direct or relay mode) has
not stopped, the daemon is accepting sessions and not shutting down, and every
configured Iroh relay is connected; an unconfigured or disabled relay is not a
readiness failure. The probe listener SHALL never grant access to privileged
control handlers or pairing credentials.

#### Scenario: Health listener serves only its two routes

- **WHEN** a client requests `/health` or `/ready` from the configured
  `health_bind` listener
- **THEN** the listener answers those two paths
- **WHEN** a client requests `/`, `/pair`, `/v1/pair`, `/v1/me`, or another
  control path from that listener
- **THEN** the listener returns not found without reaching the control API

#### Scenario: Readiness reflects each dependency

- **WHEN** the state database query fails, the daemon is not accepting
  sessions, or a configured Iroh relay is disconnected
- **THEN** `/ready` returns HTTP 503 with that dependency marked not ready
- **WHEN** the database and daemon are ready and the relay is ready or not
  configured
- **THEN** `/ready` returns HTTP 200

#### Scenario: Not ready while the control listeners start

- **WHEN** the health listener is up but a control listener is still starting,
  for example while the Iroh identity is being read
- **THEN** `/health` returns HTTP 200 and `/ready` returns HTTP 503 with the
  daemon marked not ready

#### Scenario: Not ready after the Iroh control listener stops

- **WHEN** the Iroh endpoint closes while serve is not shutting down, in direct
  or relay mode
- **THEN** serve logs a warning, `/health` returns HTTP 200 and `/ready` returns
  HTTP 503 with the daemon marked not ready and a reason naming the listener
- **AND** serve does not rebind the listener
- **WHEN** serve shuts down normally
- **THEN** no stopped-listener warning is logged

### Requirement: Host-neutral server operating contract

The server deployment SHALL keep persistent state on `/data` with `HOME` and
`XDG_STATE_HOME` set to `/data`, create a fresh private mode-0700
`XDG_RUNTIME_DIR` per start, and run `thegn serve` as uid 1000 under
restart-always supervision that forwards SIGTERM and preserves a non-zero
failure exit status. Server configuration SHALL set
`[daemon] idle_exit_secs = 0`. The documented first-boot runbook SHALL cover
configuration, repository clones on the volume,
`thegn env create sprites --token-env`, spend caps, and the secrets checklist
with a host-selectable sealed-store key source. The upgrade runbook SHALL
upgrade the server before clients and SHALL require no running agents until
RT-48.

#### Scenario: Server restart and upgrade

- **WHEN** an operator upgrades the server image
- **THEN** the documented procedure stops agents first, replaces and verifies
  the server before upgrading clients, and resumes agents only afterwards

### Requirement: Fly server recipe

`packaging/fly-server/fly.toml` SHALL declare no services or HTTP service and
no public IP allocations, a 40 GB `/data` volume with `snapshot_retention = 14`,
an always-restart policy, top-level HTTP checks over 6PN for `/health` and
`/ready`, and the Fly secret as the first sealed-store key source. The recipe
SHALL enable exactly one remote listener, the Iroh relay listener, through a
seed config that the server image copies to `/data` only when no config exists
there, and SHALL select the dev channel while relay mode is dev-only. The
control backend SHALL stay on loopback. The runbook SHALL document pairing a
client over that listener. CI SHALL run `fly config validate` against the
recipe.

#### Scenario: Validate the Fly recipe

- **WHEN** CI validates `packaging/fly-server/fly.toml`
- **THEN** `fly config validate` accepts the recipe

#### Scenario: First boot on an empty volume

- **WHEN** the machine boots the recipe with no config on `/data`
- **THEN** the seed config is written there and `serve` starts the relay listener

#### Scenario: Existing config

- **WHEN** `/data/.config/thegn/config.toml` already exists
- **THEN** the image leaves it unchanged

#### Scenario: Pair a client on another network

- **WHEN** an operator follows the runbook against a machine with no public IPs
- **THEN** `thegn pair direct me <name>` succeeds from a client on another
  network through the relay
