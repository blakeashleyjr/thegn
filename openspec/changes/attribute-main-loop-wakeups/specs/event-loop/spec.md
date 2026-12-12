## ADDED Requirements

### Requirement: Attribute event-loop wake causes

When perf accounting is enabled, the host SHALL report per-source wake rates
for loop turns that drain a named channel, process input, reach an elapsed poll
deadline, or return from a poll without either input or deadline expiry. A
source SHALL count at most once per loop turn, even when multiple messages from
that source are drained. Existing item rates SHALL continue to report message
volume. The idle path SHALL continue to block without adding a poll timeout or
timer.

#### Scenario: Idle loop with no producers

- **WHEN** the loop completes its startup turn and then remains parked with no
  producers and no armed deadline
- **THEN** the documented startup turn is the only baseline wake
- **AND** no per-source wake count increases during the parked interval

#### Scenario: Coalesced channel messages

- **WHEN** multiple messages from one channel are drained in one loop turn
- **THEN** that channel's wake count increases by one
- **AND** its item count increases by the number of messages drained

#### Scenario: Poll result classification

- **WHEN** a poll returns input, after its deadline, or empty before its
  deadline
- **THEN** the turn is attributed to Input, Timer, or Waker respectively
