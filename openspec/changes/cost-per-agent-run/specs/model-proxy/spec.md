## ADDED Requirements

### Requirement: Model usage is attributed to an agent run with cost provenance

Each run-accounted model-proxy audit receipt SHALL carry the stable run
identity in addition to its existing agent, worktree, and workspace scopes.
The host SHALL issue an authenticated run claim bound to the host-issued
caller scope, and the proxy SHALL verify that claim; callers MUST NOT be able
to select a run identity outside that scope. Missing, invalid, or incompatible
run attribution SHALL be rejected before budget evaluation or upstream
dispatch for run-accounted requests. A run rollup SHALL retain input, output,
cache-read, and cache-creation token counts and distinguish provider-reported
metered cost, price-book estimates, unknown cost, and subscription-equivalent
value. Subscription-equivalent value SHALL be informational and SHALL NOT be
counted as metered spend; its tokens SHALL remain eligible for token budgets.
Harness-reported usage that describes a proxy request SHALL reconcile against
that request identity and MUST NOT count the same usage twice. Direct-provider
or harness-only runs SHALL include attributable harness usage when available;
unavailable dimensions SHALL be shown as unknown rather than zero. Audit and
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

#### Scenario: Invalid run attribution is rejected

- **WHEN** a proxy request is used for run accounting or run-budget admission
  and has absent, invalid, or scope-incompatible run attribution
- **THEN** it is rejected before budget evaluation and upstream dispatch

#### Scenario: Runs sharing a worktree remain isolated

- **WHEN** two authenticated runs in one worktree make proxy requests
- **THEN** each receipt is charged only to the run identity bound to its
  host-issued caller scope

#### Scenario: Direct-provider usage is included when reported

- **WHEN** a direct-provider run has attributable harness usage
- **THEN** its reported token categories and measured or estimated model cost
  appear in that run's rollup, and unavailable dimensions remain unknown

#### Scenario: Direct-provider usage is unavailable

- **WHEN** a direct-provider run has no attributable usage report
- **THEN** its model usage is shown as unknown and is not recorded as zero

#### Scenario: Proxy outage does not bypass a hard cap

- **WHEN** proxy routing is unavailable for a run governed by a hard cap and
  the direct harness path cannot enforce that cap
- **THEN** launch is refused with a surfaced reason before work starts

### Requirement: Model budget warnings and hard actions are scope-aware

Configured run, worktree, and provider budgets SHALL evaluate each applicable
scope before dispatch, as usage accrues, and after settlement. The system SHALL
notify once when a cap reaches 80% in its active window and rearm only after usage recovers
below that threshold. The default 100% action SHALL warn only. Once configured,
the selected hard action SHALL be enforced: `pause_run` SHALL pause the affected
run at its next safe run-control boundary and block further admission for that
run; `refuse_remote_jobs` SHALL refuse new remote jobs governed by the capped
scope while allowing already admitted jobs to continue without terminating
them. Model requests remain subject to their independent applicable budgets.
Durable reservations SHALL prevent concurrent dispatch from bypassing a hard
cap; failed dispatches SHALL release their reservation. A hard USD cap SHALL
refuse work whose maximum exposure cannot be bounded, while a warn-only cap
MAY continue and mark its cost unknown.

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

#### Scenario: In-flight run crosses its cap before final settlement

- **WHEN** accrued usage for an active run crosses 100% before a final
  provider receipt arrives and its configured hard action is `pause_run`
- **THEN** the host pauses the run at its next safe control boundary and blocks
  further admission without waiting for final settlement

#### Scenario: Remote-job refusal leaves admitted work running

- **WHEN** a capped scope reaches 100% with `refuse_remote_jobs` selected
- **THEN** a new remote job is refused while already admitted jobs continue
  accruing usage

#### Scenario: Time-based job has bounded reservation exposure

- **WHEN** a time-based remote job is admitted under a hard USD cap
- **THEN** its maximum runtime is reserved at the applicable rate or its
  bounded reservation is renewed before expiry, and unbounded exposure is
  refused

#### Scenario: Warning rearms after recovery

- **WHEN** usage falls below 80% after a warning and later reaches 80% again
- **THEN** one new warning is emitted for that scope/window/cap

#### Scenario: Hard cap cannot be enforced on harness-only path

- **WHEN** a direct-provider run has a configured hard cap but its harness
  cannot provide the required attribution, usage bounds, or control
- **THEN** the run is refused admission before launch
