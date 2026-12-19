## ADDED Requirements

### Requirement: Agents' own sandboxes are disabled only behind an enforced outer boundary

Thegn SHALL disable an agent's own sandbox only when the outer sandbox for that launch is enforced and
verified. Approval-bypass flags MUST never be injected. The launch SHALL retain the agent's configured
sandbox whenever the outer boundary is not both enforced and verified.

#### Scenario: Verified outer sandbox owns isolation

- **WHEN** the outer sandbox is enforced and verified for an agent launch
- **THEN** thegn may disable the agent's own sandbox for that launch
- **AND** it never injects an approval-bypass flag

#### Scenario: Outer sandbox is not verified

- **WHEN** the outer sandbox is missing, unenforced, or unverified
- **THEN** the agent's configured sandbox remains enabled
- **AND** thegn does not inject an approval-bypass flag

### Requirement: A repository can never enable nested user namespaces

Nested user namespaces SHALL come only from the `nested` output of the shared `plan_agent_launch` engine.
The only user-configurable nesting knob SHALL be `[sandbox] agent_nesting`. A repository request for
`both` SHALL require trusted user configuration with `nested_sandbox = "allow"`; repository input alone
MUST NOT enable nested user namespaces.

#### Scenario: Repository asks for both sandbox layers

- **WHEN** repository configuration requests `both` and user configuration does not allow nested sandboxing
- **THEN** nested user namespaces remain disabled

#### Scenario: User allows nested sandboxing

- **WHEN** repository configuration requests `both` and trusted user configuration sets
  `nested_sandbox = "allow"`
- **THEN** the shared nesting engine may include nested user namespaces in its `nested` output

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

## ADDED Requirements

### Requirement: Managed account homes preserve sealed HOME isolation

These scenarios extend the WS02-owned “Sealed profiles hide the host HOME” requirement. They do not alter
that requirement's text or ownership.

#### Scenario: Managed account home is exposed through the thegn state exception

- **WHEN** a sealed launch selects a managed account with a credential home under thegn's own state
- **THEN** only that managed account home may use the existing sealed-profile state exception
- **AND** the ambient host agent home remains hidden

#### Scenario: Unmanaged account home cannot expose ambient credentials

- **WHEN** a sealed launch selects an unmanaged account whose credentials reside in an ambient host agent home
- **THEN** the ambient home is not mounted into the sealed sandbox
- **AND** the launch does not claim that those credentials were made available
