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

### Requirement: Native session identity matches the effective launch

For an agent launch with a selected backend, Thegn SHALL derive native
identity, the retained recovery recipe, and the launched command from the same
effective backend. Thegn SHALL assign a fresh native identity only when the
configured invocation can accept the identity option without changing its
existing command semantics. Exact-session recovery SHALL preserve the selected
native identity and apply the current launch policy before delivering input.

#### Scenario: Backend selection changes the native harness

- **WHEN** a launch selects a backend whose harness differs from its agent
  role's default harness
- **THEN** the assigned identity, retained recipe, and launched command all
  identify the selected backend's harness

#### Scenario: Configured interactive command cannot accept an identity option

- **WHEN** an interactive command already uses `--continue` or an argument
  separator that would consume an appended identity option
- **THEN** Thegn preserves the configured command and does not record a fresh
  native identity for it
