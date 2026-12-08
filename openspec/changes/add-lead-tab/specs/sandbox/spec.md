# Sandbox

## ADDED Requirements

### Requirement: The Lead sandbox fails closed and hides the daemon

The Lead SHALL launch only inside a sandbox that masks the daemon socket and run
directories. If the sandbox is unavailable the launch MUST be refused and SHALL
NOT fall back to a host shell.

#### Scenario: No bwrap

- **WHEN** bwrap is missing
- **THEN** opening the Lead reports an error and starts no process

#### Scenario: Daemon socket probe

- **WHEN** the Lead's shell tries to connect to the daemon socket
- **THEN** the path is not present inside the sandbox

### Requirement: The admitted Lead cannot reach host-local services

The Lead SHALL run in an isolated network namespace. The launch MUST forward
only its scoped control listener through a loopback relay. Outbound HTTP and
HTTPS MUST use the host proxy, which resolves names on the host and refuses
port zero and any resolved loopback, unspecified, link-local, RFC1918,
carrier-grade NAT, or IPv6 unique-local address. It MUST dial only an address
from the checked DNS answer set. The Lead runtime directory SHALL be mounted
read-only at `/run/thegn-lead`; its control relay SHALL target only
`127.0.0.1:<listener_port>`. The launch MUST refuse the legacy shared-host
network setting.

#### Scenario: Isolated network admits only the broker path

- **WHEN** a Lead is admitted with the isolated network policy
- **THEN** host loopback services and abstract unix sockets are unreachable
- **AND** allowed HTTP(S) requests pass through the host's restricted proxy
- **AND** the scoped Lead listener remains reachable through its relay
- **AND** other host-local services are unreachable

#### Scenario: Proxy DNS answers include a restricted address

- **WHEN** any address resolved for an HTTP(S) proxy destination is restricted
- **THEN** the proxy refuses the request with 403 and closes the connection

#### Scenario: Control relay target is scoped

- **WHEN** the sandbox connects to its control loopback port
- **THEN** the host relay connects only to `127.0.0.1:<listener_port>`

#### Scenario: Shared host network is configured

- **WHEN** `[lead] network = "host"` is configured
- **THEN** the Lead launch is refused before creating sandbox state

### Requirement: The Lead cannot read thegn instance state from disk

The Lead sandbox SHALL mask the active thegn state and the separate dev
instance state and home. It MAY re-expose only the Lead's notes, private agent
home and private MCP files beneath those masks. Approved repository roots SHALL
remain readable read-only, including roots beneath a masked thegn home.

#### Scenario: Stable Lead runs beside the dev instance

- **WHEN** the stable Lead's sandbox is built while the dev instance has state
  under `$HOME/.thegn-devel/state/thegn`
- **THEN** the dev instance database, logs and saved pane scrollback are hidden
- **AND** approved repositories remain read-only and the Lead's own notes and
  private agent home remain available
