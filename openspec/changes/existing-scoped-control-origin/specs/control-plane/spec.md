## ADDED Requirements

### Requirement: Compositor uses its explicit scoped control origin

When both `THEGN_CONTROL_ADDR` and `THEGN_CONTROL_TOKEN` are present and
non-empty, the compositor SHALL route daemon-backed panes and attach-on-open
probes through that TCP control origin. Failure to reach or use the selected
origin SHALL NOT trigger discovery or startup of a local admin daemon. The
credential SHALL remain in the compositor process and SHALL NOT be copied to
pane arguments, environment, or logs.

When the pair is absent or incomplete, the compositor SHALL retain its default
local daemon discovery and startup behavior.

#### Scenario: Explicit scoped origin reaches a loopback daemon

- **WHEN** the compositor selects a scoped control address served by a loopback
  daemon fixture
- **THEN** daemon-backed operations use that fixture and its scoped bearer token
- **AND** no local daemon socket is created

#### Scenario: No explicit origin keeps the local route

- **WHEN** neither a complete address/token pair nor a remote origin is set
- **THEN** the compositor retains the configured local daemon route
