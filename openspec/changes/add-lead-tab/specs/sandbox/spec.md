# Sandbox

## ADDED Requirements

### Requirement: The Lead sandbox fails closed and hides the daemon

The Lead SHALL launch only inside a sandbox that masks the daemon socket and run
directories. If the sandbox is unavailable the launch MUST be refused and SHALL
NOT fall back to a host shell.

#### Scenario: Linux bwrap is unavailable

- **WHEN** Linux bwrap is unavailable
- **THEN** opening the Lead reports an error and starts no process

#### Scenario: macOS Seatbelt is unavailable

- **WHEN** macOS `/usr/bin/sandbox-exec` is unavailable
- **THEN** opening the Lead reports an error and starts no process

#### Scenario: macOS Seatbelt masks and re-exposes paths

- **WHEN** a Lead launches under macOS Seatbelt
- **THEN** the whole host is readable and writes are denied by default
- **AND** the masked state paths and files are denied
- **AND** the notes dir, private harness home and readable MCP files are
  re-exposed with their declared access
- **AND** only the host-generated per-Lead Seatbelt temp directory may be
  re-exposed beneath masked state, after clean-path, home, repository and mask
  overlap checks
- **AND** masked paths, including paths beneath `/tmp`, report permission
  denied rather than appearing as empty directories

#### Scenario: Seatbelt temp grant cannot reopen a protected path

- **WHEN** the private Seatbelt temp grant is equal to or overlaps `$HOME`, a
  guarded repository, a control mask, or a masked file
- **OR** it re-exposes masked state outside the host-generated per-Lead runtime
  directory
- **THEN** rendering the Seatbelt policy is refused

#### Scenario: Daemon socket probe

- **WHEN** the Lead's shell tries to connect to the daemon socket
- **THEN** the path is not present inside the sandbox

### Requirement: The admitted Lead cannot reach host-local services

On Linux the Lead SHALL run in an isolated network namespace. On macOS Seatbelt
SHALL deny network access except to the host proxy and scoped control listener
ports. Outbound HTTP and
HTTPS MUST use the host proxy, which resolves names on the host and refuses
port zero and any resolved loopback, unspecified, link-local, RFC1918,
carrier-grade NAT, or IPv6 unique-local or site-local (`fec0::/10`) address.
It MUST also refuse all of `0.0.0.0/8`, the local-use NAT64 prefix
`64:ff9b:1::/48` and Teredo `2001::/32`, and apply its IPv4 rules to
IPv4-mapped, IPv4-compatible, NAT64 `64:ff9b::/96` and 6to4 `2002::/16`
embedded IPv4 addresses. It MUST dial only an address from the
checked DNS answer set. Linux SHALL mount the Lead runtime directory
read-only at `/run/thegn-lead` and route its control relay only to
`127.0.0.1:<listener_port>`. macOS Seatbelt SHALL allow only the concrete
loopback ports used by the proxy and daemon listener. The launch MUST refuse
the legacy shared-host network setting.

#### Scenario: Isolated network admits only the broker path

- **WHEN** a Lead is admitted with the isolated network policy
- **THEN** host loopback services and abstract unix sockets are unreachable
- **AND** allowed HTTP(S) requests pass through the host's restricted proxy
- **AND** the scoped Lead listener remains reachable through its Linux relay
  or the directly allowed macOS control port
- **AND** other host-local services are unreachable

#### Scenario: macOS Seatbelt admits only proxy and control ports

- **WHEN** a macOS Lead is admitted with the isolated network policy
- **THEN** outbound network access is denied except to the host proxy and the
  daemon's `127.0.0.1:<listener_port>` listener
- **AND** the host proxy remains alive only while the Lead process runs
- **AND** a second local process may use that proxy for the same checked public
  egress

#### Scenario: Proxy DNS answers include a restricted address

- **WHEN** any address resolved for an HTTP(S) proxy destination is restricted
- **THEN** the proxy refuses the request with 403 and closes the connection

#### Scenario: Proxy client write-side EOF reaches the upstream

- **WHEN** a proxy client sends a request body and shuts down its write side
- **THEN** the upstream receives EOF after the request body
- **AND** the client can still read the upstream's response

#### Scenario: Proxy upstream write-side EOF reaches the client

- **WHEN** the upstream sends a response body and shuts down its write side
- **THEN** the proxy client receives EOF after the response body

#### Scenario: Incomplete and oversized proxy headers have distinct responses

- **WHEN** either the host proxy or sandbox-side TCP proxy receives EOF before the header ends
- **THEN** it returns 400 Bad Request
- **WHEN** either proxy receives a header larger than its limit
- **THEN** it returns 431 Request Header Fields Too Large

#### Scenario: Absolute-form proxy target puts a query before its path

- **WHEN** an HTTP request target has a query before its first path slash
- **THEN** the proxy refuses the request with 400 before resolving DNS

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
