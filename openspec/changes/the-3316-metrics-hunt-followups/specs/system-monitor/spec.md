# system-monitor delta

## ADDED Requirements

### Requirement: Newly demanded monitor collectors sample promptly

The deep monitor collector registry SHALL treat a collector that was not in
demand at the previous open tick, and is in demand now, as due on the current
tick regardless of its cadence phase, unless it is absent or still inside a
failure backoff window. After that first sample the collector SHALL resume its
normal phase-spread cadence.

#### Scenario: Opening a tab with a slow collector

- **WHEN** a monitor tab that demands a 30-tick collector opens one tick after
  that collector's phase slot
- **THEN** the collector is sampled on the next monitor tick
- **AND** its following sample happens at its next phase slot

#### Scenario: A backing-off collector is not forced

- **WHEN** a collector whose last sample failed rejoins demand before its retry
  tick
- **THEN** it is not sampled until its retry tick
