# Bridge RPC input bounds

## Requirements

### Requirement: proc.list input bounds

The bridge agent MUST reject `proc.list` requests containing more than 1,024
paths or more than 4 MiB of aggregate path bytes before scanning processes. The
error MUST be generic and MUST NOT include caller-provided path contents. The
accepted path limits MUST keep the serialized response below the shared 64 MiB
frame limit, including JSON escaping.

#### Scenario: proc.list exceeds path count

- **WHEN** a `proc.list` request contains more than 1,024 paths
- **THEN** the agent returns a parameter error without scanning processes

#### Scenario: proc.list exceeds aggregate path bytes

- **WHEN** a `proc.list` request contains more than 4 MiB of aggregate path bytes
- **THEN** the agent returns a parameter error without scanning processes

#### Scenario: proc.list path bounds are accepted

- **WHEN** a `proc.list` request stays within both path limits
- **THEN** the agent scans the requested paths and returns their process data
