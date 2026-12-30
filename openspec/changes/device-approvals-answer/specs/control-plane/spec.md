## ADDED Requirements

### Requirement: Device approval lists are allowlist filtered

A paired device whose policy permits `approvals.list` SHALL receive no approval
history. Its pending list SHALL contain only rows whose worktree is allowed by
the device policy, preserving order and applying the caller's limit after
filtering. Rows without an allowed worktree SHALL be omitted.
Listing and answering SHALL match worktrees by the same rule as session access: trailing slashes are ignored and prefixes do not match.

#### Scenario: A trailing slash does not hide an approval

- **WHEN** a device policy names `/work/` and a pending request names `/work`
- **THEN** the request is listed and can be answered, while a request in `/work2` stays hidden

#### Scenario: Device list is filtered

- **WHEN** a device lists approvals with allowed, disallowed and empty worktrees
- **THEN** it receives only the allowed pending row and an empty history list

### Requirement: Devices answer pending approvals within their allowlist

`approvals.answer` SHALL be an HTTP + CLI Write capability and SHALL never be
exposed over MCP. A device answer SHALL name a pending notification id. The
service SHALL resolve that exact request only when its worktree is allowed by
the device policy, and SHALL derive the approver from the authenticated
pairing id. An existing request outside the allowlist SHALL return 403 and
emit an audit record with outcome `device_policy`. An unknown id SHALL return 404. Non-device callers SHALL receive 412.

The mobile app SHALL require biometric confirmation before sending an answer,
regardless of its reply setting. The daemon cannot verify this client-side
requirement. The worktree on an approval request is requester-supplied free
text and SHALL be reviewed with the trusted approval description.

#### Scenario: Device answers an allowed request

- **WHEN** a device answers a pending request in its allowlist
- **THEN** the daemon resolves the named request and records
  `device:<pairing id>` as approver

#### Scenario: Device answer is refused outside its allowlist

- **WHEN** a device answers an existing pending request outside its allowlist
- **THEN** the request is refused with 403 and audited as `device_policy`

### Requirement: Approval redeem remains inbox only

`approvals.redeem` SHALL remain refused for remote token callers. The signed
push inbox and local owner transport remain its only answer paths.

#### Scenario: Device policy cannot use redeem

- **WHEN** a paired device posts `approvals.redeem`
- **THEN** the request receives 412 with the signed inbox restriction and the
  API is not called
