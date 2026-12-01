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
