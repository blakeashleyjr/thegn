## ADDED Requirements

### Requirement: Pure lane candidate selection

Core policy SHALL select active tracker issues that have no unresolved
blockers, are not held or previously attempted, have no existing lane branch,
and have no active dispatch. Optional prefix and label filters SHALL be
applied before selection. Candidates SHALL be ordered by configured launch
label, descending tracker priority, and newest tracker update.

#### Scenario: An issue with an open blocker is skipped

- **WHEN** a listed issue has one or more `blocked_by` identities
- **THEN** it is not returned as a lane candidate

#### Scenario: Candidate ordering is stable

- **WHEN** candidates have launch labels, priorities, and update timestamps
- **THEN** launch-labeled issues come first, followed by higher priorities,
  then newer updates

### Requirement: Tracker bodies are safe for briefs

Issue body text SHALL be capped at 12,000 characters and terminal control
characters SHALL be removed before it is used in a lane brief. Newlines and
tabs SHALL be preserved.

#### Scenario: An oversized body contains terminal controls

- **WHEN** a body exceeds the cap and contains terminal control characters
- **THEN** the result is at most 12,000 characters and contains no terminal
  controls other than newlines and tabs
