# Builder capacity policy

### Requirement: SSH builders expose optional resource floors

An `[env.<name>.builder]` table SHALL be accepted only when that environment
uses `placement = "ssh"`. It SHALL support minimum free RAM and disk in MiB and
a maximum one-minute load average. Zero SHALL disable an individual floor.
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
