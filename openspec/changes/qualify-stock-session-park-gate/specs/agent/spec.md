## ADDED Requirements

### Requirement: Stock CLI parking requires verified native recovery and quiescence

Thegn SHALL consider retiring a stock CLI process between turns only when
parking is explicitly enabled, its native session identity is captured, native
resume is supported, persistence is enabled, and a portable checkpoint has
been verified. Automatic parking of a focused terminal, and any draft or
unanswered prompt, active turn,
pending approval, outstanding hook/tool/job/subagent, or unknown owner MUST
block parking. A stop signal or idle timer alone MUST NOT establish safety.

#### Scenario: Quiescent resumable session is eligible

- **WHEN** opt-in, native identity, native resume, persistence and checkpoint
  verification are present, with no active or uncertain work
- **THEN** the park policy returns no blockers

#### Scenario: Any live user or agent work vetoes parking

- **WHEN** a draft, unanswered prompt, active turn, approval, outstanding work,
  an automatically parked focused terminal, or unknown owner is present
- **THEN** the park policy returns the corresponding blocker and keeps the
  process awake

#### Scenario: Persistence disabled or recovery unverified

- **WHEN** persistence is disabled, the native ID is absent, native resume is
  unsupported, or the checkpoint is unverified
- **THEN** the park policy returns the corresponding blocker

### Requirement: Codex park support is qualified per launch mode

Thegn SHALL treat Codex TUI, Codex exec, and Codex app-server park/wake as
unsupported independently until each mode has launch-bound native identity,
safe input admission and drain, exact native resume, and a passing pinned
recovery qualification. Transcript matches by cwd or timestamps SHALL NOT
establish ownership. An uncertain or ambiguous match SHALL require an explicit
user selection. A shared app-server SHALL remain available to other owners
unless all owners are independently known to be quiescent and eligible to
stop it.

#### Scenario: A Codex mode lacks exact ownership evidence

- **WHEN** a Codex TUI, exec process, or app-server thread cannot be bound to
  its exact native identity and turn
- **THEN** that mode remains unsupported for parking and its session stays
  available for explicit user selection

#### Scenario: A shared Codex app-server has another owner

- **WHEN** a Codex app-server owner considers stopping the shared server while
  another owner is active or unknown
- **THEN** the server remains available and the owner is not parked
