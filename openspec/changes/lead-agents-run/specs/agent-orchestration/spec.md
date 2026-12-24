# Agent orchestration

## ADDED Requirements

### Requirement: The Lead starts a lane through the daemon

Over a Lead-confined control token, `agents.run` SHALL be served by the daemon at
`POST /v1/agents/run`. The request MUST name an issue and a registered repo
workspace, and exactly one of a registered worktree of that repo or
`new_worktree: true`; it MAY name a configured pipeline stage and agent. The
daemon SHALL refuse any other field with a `lead-confined:` reason, including a
path, argv, environment or prompt.

The daemon SHALL refuse the start while automations are paused, SHALL admit it
against the automation lane budget as one new lane, and SHALL launch it through
the `pipeline.start` path: the daemon creates and registers the worktree, the
sandbox floor applies, the stage supplies the prompt, a dispatch row is recorded
and the session is marked as opened by a Lead. Worktree create hooks SHALL
follow the same trust policy as `pipeline.start`. A caller without a Lead token
SHALL be refused on this route.

#### Scenario: A lane starts for an issue with no worktree

- **WHEN** a Lead token with write scope calls `agents_run` with an issue, a
  registered repo and `new_worktree: true`
- **THEN** a registered worktree, a dispatch row and a confined session exist,
  and the reply names all three with status `running`

#### Scenario: A caller-supplied path or argv is refused

- **WHEN** the Lead's request carries `argv`, `path`, `prompt` or a `worktree`
  that is not registered under the named repo
- **THEN** the daemon refuses it with a `lead-confined:` reason and creates
  nothing

#### Scenario: The lane budget is exhausted

- **WHEN** the automation lane budget is at its cap
- **THEN** the start is refused with the budget reason and creates nothing

#### Scenario: The issue already has a worktree

- **WHEN** the Lead asks for a new worktree for an issue that already has one
- **THEN** the start is refused and the reason names the existing worktree

## MODIFIED Requirements

### Requirement: Lead MCP tool discovery follows confinement

A Lead-token MCP server SHALL list only capabilities whose row in the Lead
confinement table is `Allow` or `AllowIf`. Calls to hidden daemon-backed tools
with a granted scope SHALL still reach the daemon so it can return the policy
refusal reason. `agents_run` SHALL be listed and forwarded to the daemon;
`agent_dispatch` SHALL NOT be listed or run over a scoped control token.

#### Scenario: Refused capabilities are absent from the Lead tool list

- **WHEN** a Lead token with `read,write` scopes requests `tools/list`
- **THEN** `sessions_split`, `sessions_fork` and `agent_dispatch` are absent,
  while `agents_run` is present and `sessions_input` is present when session
  input was enabled

#### Scenario: Calls to hidden tools retain the daemon refusal

- **WHEN** a Lead token calls a hidden daemon-backed capability with a granted
  scope
- **THEN** the call reaches the daemon's confinement policy instead of failing
  with a missing-scope hint

#### Scenario: A write-scoped MCP caller dispatches a configured worker

- **WHEN** a caller with write scope supplies a configured agent, an existing
  isolated worktree, a valid issue identity and a non-empty prompt
- **THEN** the daemon launches through native sandbox/environment composition,
  the session is associated with a durable running dispatch row, and the MCP
  response identifies the session and dispatch row

#### Scenario: Read-only MCP scope cannot launch a worker

- **WHEN** a caller without write scope invokes `agent.dispatch`
- **THEN** scope admission rejects the call before any session or roster row is
  created

#### Scenario: Native launch names stay inside the agent namespace

- **WHEN** native open or fork receives a configured `[[tools]]` name, an
  unknown name, a name present in both agent and tool registries, or a
  registered harness without a headless form
- **THEN** admission refuses before spawning; a configured `[[agents]]` name or
  a registered headless harness may proceed through effective command
  selection

#### Scenario: A confined native launch has a daemon-owned roster binding

- **WHEN** a Lead-confined native agent launch is resolved
- **THEN** its dispatch-row identity names a durable row that owns the
  requested agent and worktree; a stored automation rule must match the Lead
  origin, while an initial queued stage row may carry its triggering event as
  the origin before the rule is recorded; otherwise the launch is refused
  before resolution or spawn

#### Scenario: A Lead-confined dispatch cannot set the worktree agent binding

- **WHEN** a Lead-confined `sessions.open` request asks to bind its agent name
  to a worktree
- **THEN** the daemon refuses before launch resolution and preserves any
  existing daemon-owned worktree agent binding

#### Scenario: A Lead-confined open cannot resume a harness session

- **WHEN** a Lead-confined `sessions.open` request sets `agent.resume` or
  `agent.continue_last`
- **THEN** the transport and the daemon's own re-check refuse it naming the
  field, as they refuse `agent.fork`, before any launch resolution or spawn

#### Scenario: A Lead-confined open cannot add per-launch permissions

- **WHEN** a Lead-confined `sessions.open` request sets a non-empty
  `agent.permissions` list
- **THEN** the transport and the daemon's own re-check refuse it naming
  `permissions`, before any launch resolution or spawn

#### Scenario: Malformed dispatch identity is refused before launch

- **WHEN** a caller supplies a malformed issue identity
- **THEN** local dispatch identity admission refuses before the daemon launch

#### Scenario: Dispatch aliases retain their admitted canonical identity

- **WHEN** a write-scoped caller dispatches through a symlink worktree alias
  and a normalized issue spelling
- **THEN** environment selection, launch, and the durable row use the
  canonical worktree and issue identity admitted before daemon contact

#### Scenario: A stage harness override controls native launch identity

- **WHEN** a stage overrides its configured agent's harness
- **THEN** command rendering, native session id handling, resume/fork
  selection, and the retained fork recipe use that effective stage harness

#### Scenario: A tracked launch whose roster write fails is cleaned up

- **WHEN** the agent session opens but durable dispatch tracking cannot be
  recorded
- **THEN** the launch path attempts to kill the session and returns the
  tracking failure rather than reporting success

#### Scenario: The audit trail never carries the dispatch task text

- **WHEN** a write-scoped caller invokes `agent.dispatch` with a task
- **THEN** the MCP audit event records the task as a length-and-digest marker,
  never its text, while `agent`, `worktree`, `issue_id` and `stage` are logged
  unchanged
