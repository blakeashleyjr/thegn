# system-monitor delta

## Requirement: Host metrics sampling follows active consumer demand

The host stats ticker SHALL construct and sample the base metrics sampler only
while a metric widget or monitor surface is visible, a resource alert rule is
armed, or the Observe feed is enabled. With none of those consumers active, it
SHALL publish no stats tick and perform no base stats collection. A newly active
consumer SHALL resume sampling at its applicable configured or fast cadence.
When only targeted process readings are demanded, the sampler SHALL skip its
slow disk, thermal, GPU, and network-link refresh tier.

Targeted self, pane-daemon, and registered-child readings SHALL be refreshed
while the status modal, CPU/Memory attribution popup, or visible unpaused
Memory monitor consumes them. This process demand SHALL be independent of the
fast-cadence flag: status and long-window Memory consumers use the configured
stats interval, while eligible short-window surfaces use the existing fast
cadence. A covered monitor SHALL NOT keep its targeted process refresh active.
Closing or pausing the relevant surface SHALL remove its demand.

When the CPU/Memory attribution popup is open and full process enumeration is
disabled, the host SHALL rebuild its self/daemon fallback rows when a targeted
stats sample arrives, without enabling the full process sampler.

#### Scenario: No base metrics consumers

- **WHEN** all metric widgets and monitor surfaces are hidden, alerts are
  disarmed, and Observe is disabled
- **THEN** the ticker constructs no stats sampler, publishes no stats wake,
  and performs no base metrics sample

#### Scenario: Targeted process consumers use their own demand

- **WHEN** status is open or the visible unpaused Memory monitor uses a window
  longer than ten minutes
- **THEN** targeted self, daemon, and child readings continue at the configured
  stats interval even though fast cadence is off
- **AND** a covered monitor contributes no targeted process demand

#### Scenario: Attribution fallback updates without full enumeration

- **WHEN** a CPU/Memory attribution popup is open, full process enumeration is
  disabled, and a targeted stats sample arrives
- **THEN** the popup refreshes its self/daemon fallback rows from that sample
  without starting a full process scan
