## ADDED Requirements

### Requirement: Model usage is attributed to an agent run with cost provenance

When an agent run is identified at launch, each model-proxy audit receipt
SHALL carry that stable run identity in addition to its existing agent,
worktree, and workspace scopes. A run rollup SHALL retain input, output,
cache-read, and cache-creation token counts and distinguish provider-reported
metered cost, price-book estimates, unknown cost, and subscription-equivalent
value. Subscription-equivalent value SHALL be informational and SHALL NOT be
counted as metered spend; its tokens SHALL remain eligible for token budgets.
Harness-reported usage that describes a proxy request SHALL reconcile against
that request identity and MUST NOT count the same usage twice. Audit and
rollup data SHALL remain metadata-only.

#### Scenario: A proxy receipt is included in one run

- **WHEN** a run with a stable identity makes a proxy request
- **THEN** its token and cost receipt appears once in that run's rollup and
  retains the existing worktree and provider attribution

#### Scenario: A subscription lane shows equivalent value separately

- **WHEN** a subscription lane serves tokens with a known reference price
- **THEN** the run view shows token usage and subscription-equivalent value
  separately, and the equivalent value does not increase monetary spend

#### Scenario: Proxy and harness both report one request

- **WHEN** the proxy receipt and a harness usage update describe the same
  request
- **THEN** the rollup reconciles the records without duplicating token or
  metered cost totals

#### Scenario: Unknown price does not become zero

- **WHEN** a request has tokens but no usable measured or estimated price
- **THEN** the run rollup marks its cost unknown rather than recording it as
  free

### Requirement: Model budget warnings and hard actions are scope-aware

Configured run, worktree, and provider budgets SHALL evaluate each applicable
scope before dispatch and after settlement. The system SHALL notify once when
a cap reaches 80% in its active window and rearm only after usage recovers
below that threshold. The default 100% action SHALL warn only. An explicit hard
action MAY pause the active run at a safe run-control boundary or refuse new
remote jobs before admission. Durable reservations SHALL prevent concurrent
dispatch from bypassing a hard cap; failed dispatches SHALL release their
reservation. A hard USD cap SHALL refuse work whose maximum exposure cannot be
bounded, while a warn-only cap MAY continue and mark its cost unknown.

#### Scenario: A budget reaches its warning threshold

- **WHEN** a run, worktree, or provider budget reaches 80% of its configured
  cap
- **THEN** one notification is emitted for that scope and active budget
  window, and later checks do not duplicate it

#### Scenario: The default hard-cap action remains advisory

- **WHEN** a budget reaches 100% without an explicit hard action
- **THEN** the system warns and continues to admit work

#### Scenario: A hard cap refuses an unbounded request

- **WHEN** a hard USD cap applies and the request's maximum cost is unknown
- **THEN** dispatch is refused before provider I/O

#### Scenario: Parallel work cannot exceed a hard cap by racing

- **WHEN** concurrent requests reserve from the same applicable budget
- **THEN** reservations are serialized durably and no request bypasses the cap
  through a stale balance read
