# Cloud worker providers

## ADDED Requirements

### Requirement: Codex Cloud and OpenAI Agents are agent-only providers

Thegn SHALL recognize `codex-cloud` and `openai-agents` as cloud-worker
providers. Their environments SHALL use `placement = "agent-only"`; shell,
PTY, SSH, exec, and port operations SHALL use the common agent-only refusal.
Both kinds SHALL be hidden on the stable channel until their graduation, using
the standard stable-channel message and without a beta label.

#### Scenario: Stable config names an OpenAI cloud worker

- **WHEN** a stable-channel config contains an agent-only environment using
  `codex-cloud` or `openai-agents`
- **THEN** the environment is clamped and a selection reports the standard
  stable-channel unavailability message

### Requirement: Provider worker capabilities are explicit

Worker providers SHALL advertise only their supported capability bits. The
current core capability table is:

| Provider        | Shell transport | Billing  | Spawn | Status | Cancel | Results | Send message | Bundle input | Branch input | Branch output | Interrupt | Approvals | Transcript | Best-of-N |
| --------------- | --------------- | -------- | ----- | ------ | ------ | ------- | ------------ | ------------ | ------------ | ------------- | --------- | --------- | ---------- | --------- |
| `codex-cloud`   | none            | included | yes   | yes    | no     | yes     | no           | no           | yes          | yes           | no        | no        | no         | yes       |
| `openai-agents` | none            | metered  | yes   | yes    | yes    | yes     | no           | no           | no           | no            | no        | no        | no         | no        |

`BRANCH_INPUT` and `BRANCH_OUTPUT` are independent capabilities. Codex Cloud
SHALL accept a branch as input and SHALL return results as a branch. Interrupt,
approvals, and transcript are represented by independent `WorkerCaps` bits;
neither provider advertises them in this contract. Codex Cloud SHALL support
best-of-N.

#### Scenario: An unsupported worker operation is requested

- **WHEN** a caller requests an operation absent from a provider's capability
  set
- **THEN** the caller returns the typed unsupported-capability error without
  falling back to shell execution

### Requirement: OpenAI Agents config is bounded and budgeted

`[env.<name>.provider]` SHALL accept the Codex Cloud keys `codex_env_id`,
`codex_home`, `codex_bin`, `remote`, `push_prefix`, `attempts`, `model`,
`effort`, `poll_secs`, `timeout_secs`, `max_active`, and `push_ok`. `attempts`
SHALL be in the range 1–4 when specified. Codex Cloud SHALL reject
`api_key_env`.

OpenAI Agents SHALL accept `api_key_env` as a SecretRef, `api_base`,
`container_size`, `network`, `allowed_domains`, `vault_ids`, and `budget_usd`.
It SHALL be metered and SHALL require a finite positive `budget_usd`. When
`allowed_domains` is supplied, the list SHALL contain 1–100 exact hostnames and
SHALL NOT accept wildcard entries. Omitting the list is valid.
`network = "enabled"` SHALL require the explicit
`allow_unrestricted_egress = true` opt-in. A configured `api_base` SHALL use
`https` unless its host is loopback (`localhost`, `127.0.0.0/8`, or `[::1]`);
an empty `api_base` selects the provider default and SHALL be accepted.

#### Scenario: Metered worker lacks a budget

- **WHEN** an OpenAI Agents environment has no positive finite budget
- **THEN** strict validation rejects it before provider dispatch

#### Scenario: Unrestricted egress lacks explicit consent

- **WHEN** `network = "enabled"` and `allow_unrestricted_egress` is false
- **THEN** strict validation rejects the config before provider dispatch

#### Scenario: Wildcard domain is configured

- **WHEN** `allowed_domains` contains a wildcard host pattern
- **THEN** strict validation rejects the config

#### Scenario: OpenAI Agents configures a remote plain-HTTP api_base

- **WHEN** an OpenAI Agents env sets `api_base = "http://api.example.com/v1"`
- **THEN** strict validation rejects the config before provider dispatch
- **AND** a loopback `http://127.0.0.1:8080` or `https://api.example.com/v1`
  endpoint, or an empty endpoint, is accepted
