# Agent failure classification

## Requirements

### Requirement: Harness-aware attempt classification

The system SHALL classify supported agent attempts from recognized structured
failure events, bounded output signatures, and trusted process/session evidence.
A confirmed successful terminal event SHALL not be reclassified by words in its
rendered output. Conflicting structured evidence SHALL preserve limit
precedence over transport evidence.

#### Scenario: Terminal limit follows transport failure

- **WHEN** a structured transport event precedes a structured quota or rate-limit event
- **THEN** the attempt is classified as the limit class

#### Scenario: Successful output contains a failure phrase

- **WHEN** a recognized success event contains rendered text matching a failure signature
- **THEN** the attempt remains successful

### Requirement: Deadline and process evidence

The system SHALL classify an elapsed engine deadline as timeout before textual
signatures, and SHALL treat unknown process status as a fail-closed outcome.
Timeout SHALL not trigger the default failover policy.

#### Scenario: Timeout output also resembles transport failure

- **WHEN** an engine deadline elapsed and the output contains a transport signature
- **THEN** the attempt is classified as timeout

### Requirement: Machine-readable harness launches

Headless Codex, Claude, and Pi launch templates SHALL request their supported
machine-readable output modes.
