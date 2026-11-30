## ADDED Requirements

### Requirement: Pipeline lanes select a named execution environment

`[pipeline].exec_env` MAY name a configured `[env.<name>]` as the default
execution environment for a new pipeline lane worktree. A
`[[pipeline.stages]].exec_env` MAY override that default. The effective name
MUST exist in the loaded configuration and remain available on the active
channel. A newly created lane MUST use the shared worktree placement path used
by `thegn wt new --env <name>`. When a `pipeline.start` launch reuses an
issue-linked worktree, it MUST pin that worktree to the effective stage env
before opening the stage.

#### Scenario: A stage overrides the pipeline default

- **WHEN** `[pipeline].exec_env` names `sprites` and a stage sets
  `exec_env = "vercel"`
- **THEN** the stage's new lane is created with `vercel` pinned as its env

#### Scenario: A stage inherits the pipeline default

- **WHEN** a stage omits `exec_env` and `[pipeline].exec_env` names `sprites`
- **THEN** the new lane is created with `sprites` pinned as its env

#### Scenario: The environment is unavailable

- **WHEN** the selected name has no `[env.<name>]` entry or was removed by the
  active channel clamp
- **THEN** configuration or launch validation refuses the pipeline start

### Requirement: Remote stage reports have a host handoff

Pipeline help MUST tell remote stage workers to return committed artifacts and
report facts through the authenticated daemon report route when available, or
to leave report submission to the host-side Lead. It MUST identify `$THEGN_BIN`
and the host's `CODEX_HOME` as host-only paths a provider worker cannot assume.

#### Scenario: A remote worker completes its stage

- **WHEN** a provider worker cannot reach the host CLI paths
- **THEN** it commits the artifact and the host-side Lead records the row report
  with `thegn dispatch report <row> --text ...`
