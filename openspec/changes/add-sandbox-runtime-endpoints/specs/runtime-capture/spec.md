# runtime-capture

## ADDED Requirements

### Requirement: Runtime evidence stays inside the requested output boundary

The capture script SHALL write evidence only below the supplied `--out`
directory. It MUST redact evidence before publishing capture files and MUST
not modify runtime state except for an explicitly selected Docker events
capture using an image already present locally.

#### Scenario: Capture output is isolated and redacted

- **WHEN** the script captures runtime command output
- **THEN** it writes the completed capture tree below `--out`, redacts local
  identity data before publishing files, and removes private intermediate
  data when the script exits or receives a signal

#### Scenario: Docker event capture owns its scratch container

- **WHEN** the operator selects a Docker context for event capture
- **THEN** the script uses a unique label, creates from a local image without
  pulling, records the created container ID, and removes only that container
  or containers recovered by the invocation's unique label
