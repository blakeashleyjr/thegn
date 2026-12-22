## ADDED Requirements

### Requirement: Agent run completion reports attributable cost

Each completed agent run SHALL expose a summary of model tokens, metered model
cost, subscription-equivalent value, and remote compute cost with their
provenance. When the run has a linked issue or PR and the tracker/forge
supports a safe idempotent write, thegn SHALL publish or update one summary
keyed by run identity. A missing link, unsupported write operation, or
publication failure SHALL NOT change the run result; the failure SHALL remain
visible for retry or operator review. The summary MUST exclude prompts,
responses, transcripts, tool arguments, credentials, and raw provider data.

#### Scenario: A linked run completes

- **WHEN** a run linked to an issue or PR completes with recorded cost events
- **THEN** its cost summary is published or updated once and names each cost
  category and provenance

#### Scenario: A run has no safe external write target

- **WHEN** a run has no linked issue or PR, or the provider cannot update a
  summary idempotently
- **THEN** the local run summary remains available and no duplicate external
  comment is created

#### Scenario: Cost publication fails

- **WHEN** an issue/PR write fails after run settlement
- **THEN** the run remains completed, the settled costs remain available, and
  publication can be retried without duplicating the summary
