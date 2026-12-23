## ADDED Requirements

### Requirement: /v1/me reports the device policy summary

For a device token, `GET /v1/me` SHALL include a `device` object with `kind`,
`capabilities`, `worktrees`, `max_input_bytes` and `input_agent_panes_only`.
`worktrees` SHALL be the policy's stored path strings unmodified, so clients
can match them against `overview.get`. The reply SHALL continue to include the
device expiry fields.

Replies to non-device tokens SHALL NOT include a `device` key.

#### Scenario: A device token gets its policy summary

- **WHEN** a device token requests `/v1/me`
- **THEN** the reply includes `device` with the pairing's kind, the sorted
  capability list, the stored worktree strings verbatim, `max_input_bytes` and
  `input_agent_panes_only`, alongside its expiry fields

#### Scenario: Ordinary and local-admin replies have no device summary

- **WHEN** an ordinary token or the local admin requests `/v1/me`
- **THEN** the reply has no `device` key
