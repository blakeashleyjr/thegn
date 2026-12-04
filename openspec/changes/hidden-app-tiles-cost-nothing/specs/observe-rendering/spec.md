### Requirement: Hidden Observe changes do not wake the host

The Observe tile's host change hook MUST NOT enqueue a tile signal or pulse the
terminal waker while the tile is hidden. Showing the tile enables its hook so
new query results can wake the host for draining and repainting.

#### Scenario: Observe query result arrives while hidden

- **WHEN** a query result invokes the Observe change hook while another tab is active
- **THEN** the app channel receives no signal and the terminal waker is not pulsed
