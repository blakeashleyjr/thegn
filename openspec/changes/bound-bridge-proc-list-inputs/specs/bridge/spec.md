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

### Requirement: Bounded outbound notifications

The bridge agent MUST cap notification frames at 64 KiB, queued and in-flight
notification data at 256 KiB per connection, and each notification stream at
64 KiB. It MUST pace aggregate notification output to 256 KiB per second,
counting framed wire bytes. Process stdout, process stderr, and each filesystem
watch subscription MUST receive independent round-robin service. When a queue
is full, its producer MUST wait for capacity so process output retains bounded
backpressure. Connection close or a writer error MUST release waiting
producers. RPC replies and process-exit notifications MUST use a separate
priority queue so notification backlog does not delay their selection.

#### Scenario: competing streams share outbound capacity fairly

- **WHEN** multiple process or filesystem notification streams have queued data
- **THEN** the agent serves one frame per stream in round-robin order and obeys
  the aggregate wire-byte rate limit

#### Scenario: a slow peer applies bounded backpressure

- **WHEN** a peer stops reading while notifications are produced
- **THEN** queued and in-flight notification bytes stay within the stated limits
  and process output producers wait for capacity

#### Scenario: connection close releases blocked notification producers

- **WHEN** the bridge request stream closes while a notification producer waits
  for capacity
- **THEN** the producer returns without retaining queued notification data

#### Scenario: control output proceeds ahead of queued notifications

- **WHEN** a reply or process-exit notification is queued alongside data events
- **THEN** the agent selects the control frame before the next data notification
