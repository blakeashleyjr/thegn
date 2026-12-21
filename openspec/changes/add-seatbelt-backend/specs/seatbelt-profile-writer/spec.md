## ADDED Requirements

### Requirement: Shared SBPL profile writer

The core SBPL writer SHALL render deterministic complete profiles with a
version header, deny-default policy, typed filters, and validated parameter
references. It SHALL reject empty operation lists and unfiltered outbound
network rules. The lint SHALL accept only the bare `(deny default)` form or a
single trailing `(with message "...")` list, and SHALL reject other trailing
items and regex literals used as the message.

#### Scenario: A caller renders a complete profile

- **WHEN** a caller supplies ordered rules, a valid tag, and validated
  parameter keys
- **THEN** the writer emits the deny-default header, preserves rule order,
  renders typed filters and parameter references, and returns parameter
  arguments separately for `sandbox-exec`
- **AND** the writer escapes quotes and backslashes, rejects control
  characters and unfiltered outbound rules, and preserves the supplied rule
  order

### Requirement: Bounded tagged Seatbelt denial parsing

The core denial parser SHALL accept only bounded NDJSON records, retain the
process, pid, denied operation, optional target, and recognized run tag, and
ignore records whose tag is not known to the caller.

#### Scenario: A tagged denial belongs to a known pane

- **WHEN** a valid unified-log NDJSON record ends with a known pane tag and
  describes a Seatbelt denial
- **THEN** the parser returns the bounded denial fields and associated tag
- **AND** malformed, oversized, non-denial, and unknown-tag records are ignored

### Requirement: Daemon-owned Seatbelt denial stream

The pane daemon SHALL own at most one unified-log child for all registered
Seatbelt pane tags. It SHALL start the child when the first tag is registered,
stop and reap it after the last tag is removed or during daemon shutdown, and
retain no more than 128 parsed violations. Child output SHALL be parsed against
the currently registered tags, and log permission failures SHALL expose an
unavailable state. Child output, child exit, tag changes, and shutdown SHALL be
handled as events without polling or continuous retry.

#### Scenario: Several Seatbelt panes share one log child

- **WHEN** multiple trusted pane tags are registered
- **THEN** the daemon owns one log child until every tag is removed
- **AND** removing the final tag stops and reaps that child

#### Scenario: Unified-log permission is unavailable

- **WHEN** starting the log child fails because access is denied, or a running
  child reports `Must be admin` on stderr
- **THEN** the supervisor reports that the denial feed is unavailable for the
  lifetime of the daemon
- **AND** pane registration remains successful without retrying the denied
  launch after tags are removed and registered again
