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

| Provider | Shell transport | Billing | Spawn | Status | Cancel | Results | Send message | Bundle input | Branch output |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `codex-cloud` | none | included | yes | yes | no | yes | no | no | yes |
| `openai-agents` | none | metered | yes | yes | yes | yes | no | no | no |

Codex Cloud SHALL support best-of-N, but it SHALL NOT support interrupt,
approvals, or transcript operations. Those operations are outside the current
`WorkerProvider` contract and are not represented by `WorkerCaps` bits.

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
It SHALL be metered and SHALL require a finite positive `budget_usd`. The
`allowed_domains` list SHALL contain at most 100 exact hostnames and SHALL NOT
accept wildcard entries. `network = "enabled"` SHALL require the explicit
`allow_unrestricted_egress = true` opt-in.

#### Scenario: Metered worker lacks a budget

- **WHEN** an OpenAI Agents environment has no positive finite budget
- **THEN** strict validation rejects it before provider dispatch

#### Scenario: Unrestricted egress lacks explicit consent

- **WHEN** `network = "enabled"` and `allow_unrestricted_egress` is false
- **THEN** strict validation rejects the config before provider dispatch

#### Scenario: Wildcard domain is configured

- **WHEN** `allowed_domains` contains a wildcard host pattern
- **THEN** strict validation rejects the config
