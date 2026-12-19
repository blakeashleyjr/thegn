# Sandbox

## Modified Requirements

### Requirement: A repo `.thegn.*` overlay is a clamped request, not an override

The effective sandbox for a worktree SHALL be resolved by clamping the repo-root
`.thegn.{toml,yaml,yml,json}` `[sandbox]` overlay against the trusted base
(global config plus the active profile overlay). The repo layer, being the
least-trusted authorship layer, MAY only request within the trusted bound: a
constraint field may tighten but never weaken; a configured trusted ceiling
that the clamp cannot compare is retained and the repo request is denied. A
grant is normalized to a value that the sandbox backend can enforce. A field
the repo may not set is dropped. Every sandbox overlay key MUST have an
explicit repo-layer classification; adding a key without a classification
MUST fail the classification audit. Trusted owner configuration such as
`[workspace.<slug>]` remains trusted and may grant policy (for example, extra
workspace mounts); it is not controlled by the repository's `.thegn.*` file.
The repository's top-level `env` selector MAY name a globally configured
environment only when its resulting sandbox does not weaken the clamped base;
otherwise the selector is denied and the configured default is used. For
resource limits, `cpu`, `memory`, `cpu_total`, or `memory_total` of `0`
disables the cap, so a selected environment carrying `0` under a nonzero
trusted cap weakens the base. Byte-size limits accept `k/m/g/t` suffixes and
their `kb/mb/gb/tb` spellings; a `%` size cannot be compared with an absolute
trusted ceiling and is denied with a reason saying so. For `memory_high`, `%`
is relative to the pane's `memory` limit, but repo clamp comparison still
requires an absolute size. Trusted `memory_total` accepts a systemd byte size,
a bare byte count, or a percentage from greater than `0%` through `100%` of
installed memory; `0%` disables the aggregate cap. Every denial MUST be
surfaced (a log line, plus a deduped notification and status on the launch
path) and MUST NOT halt the worktree — resolution continues with the clamped
sandbox. The named-env `[env.<name>] sandbox` overlay is globally defined
(trusted) and applies unclamped on top of the clamped repo base. The repo layer
SHALL accept `allowlist` as a network mode (with aliases `filtered` and
`egress-proxy`). Until a datapath exists, it SHALL resolve to `none` while
recording that egress was requested, and MUST NOT select `nat` or `host`. The
repo layer SHALL apply the network mode floor
`host < nat < allowlist < none`. `preset`, `allow`, and `ports` use
`CeilingIntersect`; `presets` uses `CeilingIntersect` with removals only;
`agent_groups` is a floor with removals only; `deny` and `tls_ports`
accumulate. `require_sni` is a floor that may only become true;
`accept_port_pin` is a floor that may only become false. `approvals`,
`approval_timeout_secs`, `audit`, and `limits.*` are floors. The keys
`credential`, `sidecar_image`, `dns`, `capture`, `upstream`, `upstream_auth`,
`upstream_dial`, `no_upstream`, `external`, `allow_ip`, `local`, `guard_allow`,
`on_unavailable`, and `headless` are forbidden in repo files and SHALL be
dropped with a `ClampEvent`; strict validation SHALL report an error. `[egress]`,
`[egress_preset.*]`, and `[egress_external.*]` are not representable in a repo
file.

#### Scenario: Network mode is clamped by its floor

- **WHEN** the trusted network mode is `nat` and a repo overlay requests
  `allowlist`, or the trusted mode is `allowlist` and a repo requests `nat`
- **THEN** the effective mode is the stricter of the trusted and repo values
  under `host < nat < allowlist < none`

#### Scenario: A repo cannot disable the sandbox or choose a backend

- **WHEN** a repo overlay sets `enabled = false` or `backend = "host"`
- **THEN** the request is denied, the effective sandbox keeps the trusted
  values, and a denial is surfaced

#### Scenario: Preset and allow entries intersect the trusted ceiling

- **WHEN** a repo overlay requests presets, allow entries, or ports outside
  the trusted ceiling
- **THEN** only entries within the trusted ceiling remain effective

#### Scenario: Preset list and agent groups can only be narrowed

- **WHEN** a repo overlay adds a preset or agent group that is absent from the
  trusted configuration
- **THEN** the addition is denied and trusted entries remain effective

#### Scenario: Deny rules and TLS ports accumulate

- **WHEN** a repo overlay adds a deny rule or TLS port
- **THEN** the restriction is added to the effective policy

#### Scenario: SNI and port-pin controls only tighten

- **WHEN** a repo overlay sets `require_sni = false` or
  `accept_port_pin = true`
- **THEN** the request is denied and the trusted value is retained

#### Scenario: Approval, audit, and limits are floors

- **WHEN** a repo overlay requests weaker approvals, a shorter approval
  timeout, weaker audit, or looser `limits.*`
- **THEN** the trusted floor is retained and the weakening is denied

#### Scenario: An uncomparable trusted resource ceiling is retained

- **WHEN** a trusted CPU or memory ceiling cannot be compared with a repo
  request, including a percentage memory request against an absolute ceiling
- **THEN** the trusted value remains effective and the repo request is denied

#### Scenario: Forbidden egress keys produce clamp events

- **WHEN** a repo file contains any forbidden key, including `credential`,
  `upstream`, `allow_ip`, `local`, or `guard_allow`
- **THEN** non-strict resolution drops it and records a `ClampEvent`, while
  strict validation reports an error

#### Scenario: Egress-owned tables cannot be represented in a repo file

- **WHEN** a repo file contains `[egress]`, `[egress_preset.*]`, or
  `[egress_external.*]`
- **THEN** the configuration is rejected as not representable at the repo
  trust layer
