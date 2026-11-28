# Placement — builder status delta

## ADDED Requirements

### Requirement: The Hosts panel shows each builder's live headroom, heartbeat, and image state

The System ▸ Hosts section SHALL show, for the cursor host, its image with the
durable image state, its latest headroom sample as one line (CPUs, load, free
and total memory, free disk, running containers), the age of that sample, and
the age of the last leader heartbeat. The panel SHALL read these from the
host snapshot the hydration already builds and MUST NOT probe a host while
rendering. A host with no sample or heartbeat SHALL omit those rows rather
than show a placeholder.

#### Scenario: Half and full width show the same builder facts

- **WHEN** the Hosts section renders at half width or full width with a
  sampled host under the cursor
- **THEN** the detail contains the headroom line, the sample age and the
  heartbeat age

#### Scenario: An unsampled host shows no headroom rows

- **WHEN** the cursor host has no headroom sample and no heartbeat
- **THEN** the detail shows no headroom, sample or beat rows
