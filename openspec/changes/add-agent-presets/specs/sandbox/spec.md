## ADDED Requirements

### Requirement: Agents' own sandboxes are disabled only behind an enforced outer boundary

Thegn SHALL disable an agent's own sandbox only when the outer sandbox for that launch is enforced and
verified. Approval-bypass flags MUST never be injected. The launch SHALL retain the agent's configured
sandbox whenever the outer boundary is not both enforced and verified, and SHALL refuse if it cannot retain
that inner sandbox.

#### Scenario: Verified outer sandbox owns isolation

- **WHEN** the outer sandbox is enforced and verified for an agent launch
- **THEN** thegn may disable the agent's own sandbox for that launch
- **AND** it never injects an approval-bypass flag

#### Scenario: Outer sandbox is not verified

- **WHEN** the outer sandbox is missing, unenforced, or unverified
- **THEN** the agent's configured sandbox remains enabled
- **AND** thegn does not inject an approval-bypass flag

#### Scenario: Weak outer boundary cannot retain the inner sandbox

- **WHEN** the outer boundary is not enforced and verified and the launch cannot retain the agent's configured sandbox
- **THEN** the launch is refused

### Requirement: A repository can never enable nested user namespaces

The only agent nesting preference SHALL be `[sandbox] agent_nesting`, accepting `auto | outer-only | both`
and defaulting to `auto`. Trusted user configuration `[sandbox.linux] nested_sandbox = "allow"` is required
for a repository request for `both` to take effect. Without that permission, the request SHALL resolve to
`auto` with a `ClampEvent`. Repository configuration for `[sandbox.linux] nested_sandbox` SHALL be limited
to `deny`. The shared `plan_agent_launch` engine SHALL make the nesting decision only when the selected
outer backend actually supports nesting; nested user namespaces SHALL come only from its `nested` output.

#### Scenario: Agent nesting defaults to automatic selection

- **WHEN** no trusted or repository agent nesting preference is configured
- **THEN** `[sandbox].agent_nesting` resolves to `auto`
- **AND** the engine makes its decision based on actual outer-backend nesting support

#### Scenario: Repository asks for both without trusted permission

- **WHEN** repository configuration requests `both` and user configuration does not allow nested sandboxing
- **THEN** the repository request resolves to `auto` and emits a `ClampEvent`
- **AND** nested user namespaces remain disabled unless the engine's actual support and trusted settings allow them

#### Scenario: User allows nested sandboxing

- **WHEN** repository configuration requests `both` and trusted user configuration sets
  `[sandbox.linux] nested_sandbox = "allow"`
- **THEN** the shared nesting engine may include nested user namespaces in its `nested` output when the outer backend supports nesting

#### Scenario: Repository can only deny kernel nesting

- **WHEN** repository configuration sets `[sandbox.linux] nested_sandbox`
- **THEN** it may request only `deny`
- **AND** it cannot grant `allow` or select `auto`

### Requirement: Exposure never exceeds the manifest

The launch exposure report SHALL make no stronger claim than the backend's enforcement manifest and the
available truth words support. `standard` SHALL be described as an accident guard, not a security boundary.
Requested preset values and backend selection alone MUST NOT be reported as observed enforcement.

#### Scenario: Manifest provides weaker evidence than the requested preset

- **WHEN** a requested preset claims stronger isolation than the backend enforcement manifest and truth
  words establish
- **THEN** the exposure report states only the weaker supported claim

#### Scenario: Standard profile is reported

- **WHEN** a launch uses the `standard` profile
- **THEN** the report describes it as an accident guard and not as a security boundary
