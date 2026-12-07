## ADDED Requirements

### Requirement: Pure lane candidate selection

Core policy SHALL select tracker issues in the configured active status
subset that have no unresolved blockers, are not held or previously
attempted, have no existing lane branch, and have no active dispatch. Optional
key prefix, required label, excluded label, and title pattern filters SHALL be
applied before selection. Key prefixes SHALL match the issue key, never an
opaque provider identity. Candidates SHALL be ordered by configured order;
the default is launch label, priority, and descending issue number.

#### Scenario: An issue with an unresolved blocker is skipped

- **WHEN** a listed issue has a `blocked_by` identity that is not known to be
  Done or Canceled
- **THEN** it is not returned as a lane candidate

#### Scenario: Candidate ordering follows configuration

- **WHEN** candidates have launch labels, priorities, and conflicting issue
  numbers and update timestamps
- **THEN** the configured order is applied and the default recency key sorts
  by descending issue number

### Requirement: Tracker bodies are safe for briefs

Issue body text SHALL be capped at 12,000 characters and terminal control
characters SHALL be removed before it is used in a lane brief. Newlines and
tabs SHALL be preserved.

#### Scenario: An oversized body contains terminal controls

- **WHEN** a body exceeds the cap and contains terminal control characters
- **THEN** the result is at most 12,000 characters and contains no terminal
  controls other than newlines and tabs

### Requirement: Feeds and holds are durable and bounded

The feeder SHALL record lane attempts and holds in SQLite, detect existing
lane branches, and coordinate attempt insertion with queue insertion so a
repeat or concurrent feed cannot queue a pass twice. Dry-run SHALL render the
briefs without changing database or filesystem state. Automatic refill SHALL
respect a ten-minute minimum interval and a per-feed maximum.

### Requirement: Brief rendering is single-pass

The feeder SHALL render the repository template or built-in default through
the shared brief renderer. Feeder slots SHALL include issue identity, title,
sanitized body, base, guards, previous report, and rules. Tracker text SHALL be
bound as data and SHALL NOT be interpreted as additional template syntax.

### Requirement: Dependencies and follow-up passes

A dependent lane SHALL use its dependency's lane branch as its base. Rejected
lanes SHALL be requeued with typed reviewer findings. Follow-up passes SHALL
carry the prior report, stop on `already_done` or `complete` findings and on
Done or Canceled tracker status, and stop at `max_passes`.
