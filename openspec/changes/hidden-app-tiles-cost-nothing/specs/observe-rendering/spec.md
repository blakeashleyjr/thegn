## MODIFIED Requirements

### Requirement: Rendering never blocks the event loop

[M] Query execution SHALL run off the event loop and deliver results over a
channel. While Observe is visible, a completed result SHALL pulse the
`TerminalWaker` so the active tile drains and repaints without polling. While
Observe is hidden, result delivery SHALL remain buffered without pulsing the
terminal waker, and showing the tile SHALL drain buffered results immediately.
Rendering MUST NOT block the loop on network I/O and MUST NOT introduce a
polling timeout. [S] series colors are assigned by stable hashing of series
identity.

#### Scenario: Slow query does not stall the UI

- **WHEN** a query is slow to return while Observe is visible
- **THEN** the tile stays responsive and repaints when the result arrives

#### Scenario: Hidden Observe results wait for show

- **WHEN** query results arrive while another tab is active
- **THEN** the results remain buffered without waking the terminal loop
- **AND** showing Observe drains the buffered results and resumes result wakes

#### Scenario: Show resets a coalesced wake from before hide

- **WHEN** a result has armed the coalesced wake and Observe is hidden before
  the UI drains it
- **THEN** showing Observe allows a newly completed result to wake the host

#### Scenario: Hidden Observe pauses host feed admission

- **WHEN** the stats ticker samples while Observe is hidden
- **THEN** its sample is not copied into the Observe host feed
- **AND** showing Observe resumes feed admission without stopping masthead sampling
