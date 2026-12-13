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

### Requirement: AMD hybrid cores use frequency clusters

The system monitor SHALL classify AMD hybrid cores as distinct performance and
efficiency cores when the largest adjacent gap between their available maximum
frequencies is at least 1.15x. Cores without AMD frequency and preferred-core
data SHALL remain Uniform.

#### Scenario: Preferred-core ranking has several performance values

- **WHEN** AMD performance cores have multiple preferred-core ranking values
  and their maximum frequencies form clusters separated by at least 1.15x
- **THEN** cores above the largest gap are shown as Performance
- **AND** cores below the gap are shown as Efficiency

### Requirement: CPU frequency sampling rediscovers online CPUs

The slow-tier CPU frequency sampler SHALL include newly online CPUs in its
mean after their per-CPU frequency files become available, including when the
online CPU list does not change between incomplete discovery attempts.

#### Scenario: Frequency file appears after an incomplete scan

- **WHEN** a CPU is listed online but its frequency file is not yet available
- **AND** that file becomes available while the online list remains unchanged
- **THEN** the CPU is included in a subsequent frequency mean
