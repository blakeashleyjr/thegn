## ADDED Requirements

### Requirement: Release flood preserves quiet-pane echo latency

Nightly and explicitly dispatched performance CI SHALL run the release
flood gate on x86_64 Linux and Apple silicon macOS. The gate SHALL measure
individual keys from injection to their matching response in the outer
PTY and SHALL account for failed frame sink writes.

#### Scenario: Four release panes with one flooder

- **WHEN** the release flood gate runs with four distinct panes
- **THEN** one pane SHALL make output progress during measurement
- **AND** a separate pane SHALL produce a byte-exact marker history and render every marker
- **AND** all 100 sampled keys SHALL produce individually matched responses with p99 at most 50 ms
- **AND** zero output frames SHALL fail their sink write
- **AND** reply matching SHALL use rendered terminal cells across differential
  updates and control sequences
- **AND** writer failure metrics SHALL include a successful snapshot collected
  after the sample window
- **AND** a missing observation or exceeded budget SHALL fail the gate

#### Scenario: Typed text cannot stand in for rendered output

- **WHEN** a marker command has appended the expected history line
- **THEN** the harness SHALL wait a bounded time for its distinct rendered token
- **AND** command text and other markers SHALL not satisfy that wait
