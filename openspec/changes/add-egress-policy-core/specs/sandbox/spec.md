# Sandbox

## MODIFIED Requirements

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
`host < nat < allowlist < none`; clamp comparison uses the configured mode,
not the effective `none` fallback. `preset`, `allow`, and `ports` use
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

#### Scenario: Trusted and repo network aliases are accepted and lowered fail-closed

- **WHEN** trusted or repo `[sandbox] network` uses `allowlist`, `filtered`, or
  `egress-proxy` while no packet-enforced datapath exists
- **THEN** the configured mode remains available for clamp comparison, the
  effective mode is `none`, and the resolved spec records the egress request

#### Scenario: Repo network mode is clamped before lowering

- **WHEN** trusted network is `nat` and repo requests `allowlist`, or trusted
  network is `allowlist` and repo requests `nat`
- **THEN** the configured request is clamped under `host < nat < allowlist < none`
  before no-datapath lowering applies

#### Scenario: A repo may tighten a constraint

- **WHEN** trusted network is `nat` and the repo requests `none`
- **THEN** the effective configured network becomes `none`

#### Scenario: Repo egress ceiling intersects covered entries

- **WHEN** trusted allow is `["*.github.com"]` and repo requests
  `["api.github.com", "evil.com"]`
- **THEN** only the covered entry remains and the uncovered entry is denied

#### Scenario: Empty repo allow list denies all egress

- **WHEN** repo sets `allow = []`
- **THEN** the effective policy denies all egress

#### Scenario: A repo cannot disable the sandbox or choose a backend

- **WHEN** a repo overlay sets `enabled = false` or `backend = "host"`
- **THEN** the request is denied, the effective sandbox keeps the trusted
  values, and a denial is surfaced

#### Scenario: Preset, allow, and port ceilings intersect

- **WHEN** trusted presets are `["agent@1"]`, allow is `["*.github.com"]`,
  and ports are `[443]`, while repo requests `development@1`, `evil.com`, and
  port `22`
- **THEN** only trusted-ceiling entries remain effective, and uncovered
  requests are denied

#### Scenario: Preset and agent-group removals are accepted

- **WHEN** trusted presets are `["agent@1", "development@1"]` and agent
  groups are `["node", "python"]`, and repo removes `development@1` and
  `python`
- **THEN** both removals are accepted

#### Scenario: Preset and agent-group additions are denied

- **WHEN** trusted presets are `["agent@1"]` and agent groups are `["node"]`,
  and repo adds `development@1` and `python`
- **THEN** both additions are denied and trusted entries remain effective

#### Scenario: Deny rules and TLS ports accumulate

- **WHEN** trusted deny is `["evil.com"]` and TLS ports are `[443]`, and repo
  adds `bad.example` and port `8443`
- **THEN** both new restrictions are accepted and accumulated

#### Scenario: SNI and port-pin controls accept tightening

- **WHEN** trusted `require_sni = false` and repo sets it to `true`, or trusted
  `accept_port_pin = true` and repo sets it to `false`
- **THEN** the tightening is accepted

#### Scenario: SNI and port-pin controls reject weakening

- **WHEN** trusted `require_sni = true` and repo sets it to `false`, or trusted
  `accept_port_pin = false` and repo sets it to `true`
- **THEN** the request is denied and the trusted value is retained

#### Scenario: Approval, timeout, audit, and limit floors accept tightening

- **WHEN** trusted approvals are `prompt`, timeout is `30`, audit is `off`, and
  CPU limit is `2`, while repo requests `off`, `60`, `decisions`, and CPU `1`
- **THEN** all four tighter values are accepted

#### Scenario: Approval, timeout, audit, and limit floors reject weakening

- **WHEN** trusted approvals are `off`, timeout is `60`, audit is `decisions`,
  and CPU limit is `2`, while repo requests `prompt`, `30`, `denied`, and CPU `4`
- **THEN** the trusted values are retained and all four weakenings are denied

#### Scenario: An uncomparable trusted resource ceiling is retained

- **WHEN** a trusted CPU or memory ceiling cannot be compared with a repo
  request, including a percentage memory request against an absolute ceiling
- **THEN** the trusted value remains effective and the repo request is denied

#### Scenario: Granted resource values are normalized for enforcement

- **WHEN** trusted CPU and memory limits are `2` and `4g`, and repo requests
  `500m` and `32b`
- **THEN** the granted values normalize to `0.5` cores and `32` bytes for the
  systemd backend

#### Scenario: Environment passthrough, nested Git policy, and placement selectors are classified

- **WHEN** an overlay adds a key for environment passthrough, nested Git policy,
  or placement selectors
- **THEN** the key has an explicit repo-layer classification or the audit fails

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
