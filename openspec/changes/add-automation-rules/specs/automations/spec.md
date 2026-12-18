# Automations

## ADDED Requirements

### Requirement: Rules evaluate normalized typed events into catalog actions

Automation rules SHALL use the typed `when … if … then …` form. Evaluation
SHALL consume normalized events with a closed event kind, stable identity and
key, occurrence time, typed facts, and optional origin metadata. Predicates
SHALL be bounded and combine with AND semantics. Actions SHALL be selected
from the allowlisted capability catalog with capability-specific parameters;
event data MAY fill bounded text templates but MUST NOT select a capability,
executable, or shell fragment.

Persistent configuration rules SHALL come only from global or profile
configuration. Repository configuration MUST NOT install automation rules or
persistent actions. Untrusted event text MUST remain data when rendered or
shown to operators.

Evaluation SHALL apply enabled state, debounce, once-per-key, rule and action
rate limits, and origin-based loop suppression. A rule match SHALL produce a
bounded action plan or an explicit auditable skip outcome.

#### Scenario: Repository configuration cannot install a rule

- **WHEN** a repository configuration declares automation rules
- **THEN** those rules are ignored and the trusted-source restriction is
  surfaced

#### Scenario: An automation-caused event cannot recurse

- **WHEN** an event carries automation origin metadata
- **THEN** it remains visible to the event consumers but matching automation
  rules are suppressed

### Requirement: Runtime admission and execution are bounded and audited

Plan admission SHALL persist throttle state and an audit start record
transactionally. Runtime execution SHALL use a bounded queue, bounded
concurrency, and configured action timeouts. Queue overflow, skipped work, and
terminal action outcomes SHALL be auditable without blocking event producers.
Action failures SHALL produce an origin-tagged failure notification.

#### Scenario: Queue overflow does not block its producer

- **WHEN** the bounded automation queue is full
- **THEN** the producer returns without waiting and a queue-overflow audit is
  attempted

### Requirement: Session and scheduled facts use the ordinary event path

The daemon SHALL emit `session_exited` facts at the authoritative session exit
edge through the ordinary event envelope and runtime. The remaining
`session_state_changed` producer SHALL emit one event per authoritative state
edge, with stable session, worktree, and origin facts; repeated observations
without a state transition MUST NOT emit duplicates.

Scheduled rules SHALL produce ordinary normalized due events through the same
runtime. A daemon restart MUST NOT replay missed schedule slots. A due
occurrence MUST be skipped and audited while that rule already has a live run.
The schedule producer MUST NOT dispatch actions through a separate execution
path.

#### Scenario: A session state edge is emitted once

- **WHEN** a session changes state
- **THEN** one `session_state_changed` event enters the ordinary runtime and
  repeated observations of that state emit no duplicate

#### Scenario: Missed schedule slots are skipped

- **WHEN** a schedule slot passes while the daemon is stopped
- **THEN** daemon startup emits no retroactive due event

### Requirement: Operator inspection and management use scoped capabilities

The operator surface SHALL support rule listing and pure fixture evaluation.
Fixture evaluation MUST NOT execute actions or open the live automation store.
Audited history and persistent runtime enable/disable overrides SHALL be
available through appropriately scoped catalog, CLI, and control API
capabilities. An explicit run SHALL use ordinary admission, execution, origin,
and audit handling; a dry-run SHALL execute nothing.

#### Scenario: Pure fixture evaluation does not execute

- **WHEN** an operator evaluates a rule against a normalized fixture
- **THEN** the rendered decision is returned with no action execution

#### Scenario: Runtime override survives restart

- **WHEN** an authorized operator disables a rule
- **THEN** the override remains effective after daemon restart and is visible
  in rule inspection

### Requirement: Operational state and documentation agree with behavior

Doctor output SHALL distinguish active rules from daemon-dependent inert
rules, identify trusted configuration sources, and explain channel or action
restrictions. Hermetic end-to-end coverage SHALL exercise one live rule, a pure
dry-run, repository-layer rejection, loop suppression, and queue-overflow
auditing. Generated API documentation, help, configuration examples, and task
status SHALL describe the same shipped contract and remaining work.

#### Scenario: A daemon-dependent rule is reported inert

- **WHEN** a rule depends on a daemon producer that is unavailable
- **THEN** doctor output identifies the rule as inert and explains why
