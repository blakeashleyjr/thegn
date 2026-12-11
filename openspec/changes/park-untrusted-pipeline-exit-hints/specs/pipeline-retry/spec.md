# Pipeline retry

## Requirement: Untrusted exit hints cannot authorize spending

The daemon SHALL NOT automatically relaunch a failed pipeline worker based on text from its final terminal screen. It SHALL ignore terminal screen text as exit evidence. When no trusted typed exit category is available, the daemon SHALL park the run for human review without consuming retry budget. Quota, billing, authentication, cancellation, timeout, and conflicting evidence MUST NOT trigger automatic spending.

### Scenario: Screen text contains a transport signature

- **WHEN** a failed worker's final screen contains a configured transport signature
- **THEN** the daemon parks the run for human review because typed evidence is absent
- **AND** the daemon does not relaunch the worker or increment its retry budget

### Scenario: No trusted exit category is available

- **WHEN** a failed worker has no typed exit evidence bound to its session and run generation
- **THEN** the daemon parks the run for human review

### Scenario: The process exit code is unavailable

- **WHEN** the daemon cannot reap a worker process and its exit code is absent
- **THEN** the daemon treats the outcome as unknown and parks the run for human review
- **AND** the absence of a code is not treated as a clean exit
