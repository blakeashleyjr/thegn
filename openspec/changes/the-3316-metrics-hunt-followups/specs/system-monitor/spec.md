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

### Requirement: CPU frequency sampling rediscovers policies and late files

The CPU frequency sampler SHALL periodically rediscover policy directories so
newly online CPUs join the shared policy readings. It SHALL also retry missing
frequency files when the online CPU set does not change. Base-tier frequency
consumers SHALL use the shared policy reader and report the across-core mean,
weighted by the number of CPUs represented by each policy.

#### Scenario: A policy appears after the initial discovery

- **WHEN** a newly online CPU creates a policy directory after discovery
- **THEN** a subsequent frequency sample includes that policy's reading

#### Scenario: Frequency file appears after an incomplete scan

- **WHEN** a CPU is listed online but its frequency file is not yet available
- **AND** that file becomes available while the online list remains unchanged
- **THEN** the CPU is included in a subsequent frequency mean

### Requirement: Unsupported frequency platforms report explicit health

Platforms without a native CPU frequency reader SHALL publish frequency
collector health as `NotOnThisOs`. Coverage and the frequency panel SHALL retain
that reason and SHALL NOT display a fabricated numeric reading.

#### Scenario: Frequency is unsupported on the current OS

- **WHEN** collector discovery runs on an unsupported platform
- **THEN** frequency coverage is `NotOnThisOs`
- **AND** the frequency panel shows the active missing-value glyph without a numeric frequency
