# Config

## ADDED Requirements

### Requirement: The `[lead]` section configures the Lead and is stable-clamped

A `[lead]` section SHALL configure the Lead's agent and skill name. On the stable
channel `Feature::Lead` SHALL clamp it to none.

#### Scenario: Stable channel

- **WHEN** `[lead]` is set on the stable channel
- **THEN** the effective config has no Lead

### Requirement: The `[lead]` section names the Lead's worker defaults

`[lead] coder` and `reviewer` SHALL name `[[agents]]` entries and `base` SHALL be
a valid branch name; validation SHALL report a bad value under its key. An unset
`coder` or `reviewer` SHALL resolve to the agent of the matching pipeline stage
(`code` or `coder`, `review` or `reviewer`), and an unset `base` SHALL mean each
repository's default branch. The Lead's seeded skill SHALL state the resolved
values.

#### Scenario: Unset reviewer

- **WHEN** `[lead] reviewer` is unset and a pipeline stage named `review` runs
  the agent `claude`
- **THEN** the seeded skill names `claude` as the reviewer
