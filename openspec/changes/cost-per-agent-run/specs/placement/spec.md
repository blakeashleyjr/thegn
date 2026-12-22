## ADDED Requirements

### Requirement: Remote compute cost is allocated to active agent runs

Sprites and Vercel compute usage SHALL be attributable to the active agent run
and its worktree using a run-attributable provider usage source or an
explicitly estimated allocation based on the provider's reported usage or the
existing provider price source. An account-wide reading that includes
unrelated hosts or workloads MUST NOT be presented as measured cost for each
run. If unrelated usage cannot be separated, run cost SHALL be unknown unless
an explicit allocation model can separate it, in which case the allocation
SHALL be labeled estimated. If multiple runs share a separated account total
without per-run measurements, an explicit model MAY allocate by active
compute-time, but MUST NOT charge the same amount to more than one run.
Paused, queued, and idle intervals SHALL contribute $0 to
run-attributed compute. This allocation SHALL NOT change the fleet cost report
or imply that an idle provider environment has no provider-billed cost. Partial
or estimated readings SHALL retain their provenance and SHALL be displayed as
lower bounds or estimates rather than exact measured values.

#### Scenario: A run executes in a remote environment

- **WHEN** an agent run actively executes in a Sprites or Vercel environment
- **THEN** the run and worktree accrue the provider-attributed compute cost for
  that active interval

#### Scenario: A remote environment is idle

- **WHEN** a provisioned environment is idle and no agent run is executing
- **THEN** its run-attributed compute is $0 while any provider-billed idle cost
  remains visible in the fleet/provider accounting

#### Scenario: Provider usage is partial or estimated

- **WHEN** provider cost data is partial, delayed, or rate-derived
- **THEN** run totals expose that provenance and do not present the amount as
  exact measured spend

#### Scenario: Account-wide usage includes unrelated hosts

- **WHEN** a provider reading includes sprites or workloads created by other
  hosts and cannot separate their usage from the active run
- **THEN** the reading is not charged to that run as measured cost, and its
  run-attributed compute is shown as unknown unless a documented estimate can
  separate the usage

#### Scenario: Multiple runs share an account total

- **WHEN** multiple runs or hosts share an account and the provider reports
  only an account total
- **THEN** no full account reading is charged as measured cost to each run;
  separated usage remains unknown or is split by an explicit estimated
  allocation model without duplication
