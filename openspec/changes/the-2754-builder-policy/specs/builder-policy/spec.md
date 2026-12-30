# Builder capacity policy

## ADDED Requirements

### Requirement: SSH builders expose optional resource floors

An `[env.<name>.builder]` table SHALL be accepted only when that environment
uses `placement = "ssh"`. It SHALL support minimum free RAM and disk in MiB and
a maximum one-minute load average. The disk floor SHALL default to 10 GiB and
the others to zero. Zero SHALL disable an individual floor.
For a sample below a floor, the policy SHALL return a refusal reason; equality
at the maximum load SHALL also refuse. If an enabled measurement is
unavailable, the policy SHALL refuse. With all floors disabled, every sample
SHALL be admitted.

#### Scenario: SSH builder meets its configured floors

- **WHEN** an SSH builder's sample meets the enabled RAM, disk and load limits
- **THEN** the policy returns no refusal

#### Scenario: SSH builder is below a configured floor

- **WHEN** free RAM or disk is below its configured minimum, or load is at or
  above its configured maximum
- **THEN** the policy returns a reason naming the failed measurement

#### Scenario: Builder table is configured on another placement

- **WHEN** `[env.<name>.builder]` is present and placement is not `ssh`
- **THEN** strict config validation reports the incompatible placement

### Requirement: Builder image drift policy evaluates observed lifecycle state

The builder image drift policy SHALL parse exactly `warn`, `wait` or
`refuse`, and SHALL default to `warn`. The evaluator SHALL preserve the
observed image state. `current` and `unsupported` SHALL pass through the drift
gate under every policy. For `stale`, `baking`, `unbuilt` and `failed`, the
evaluator SHALL return the configured policy decision and a diagnostic or
remediation reason.

#### Scenario: Default policy preserves existing admission behavior

- **WHEN** no builder image drift policy is configured
- **THEN** the policy is `warn`

#### Scenario: Current or unsupported image passes through the drift gate

- **WHEN** the observed state is `current` or `unsupported` under any policy
- **THEN** the result preserves that state and admits the job without a drift
  reason

#### Scenario: Drift policy applies to every unavailable image state

- **WHEN** the observed state is `stale`, `baking`, `unbuilt` or `failed`
- **THEN** the result preserves that state, returns the configured `warn`,
  `wait` or `refuse` decision, and includes a diagnostic or remediation reason
