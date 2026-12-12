# Placement — builder status delta

## ADDED Requirements

### Requirement: The Hosts panel shows each builder's live headroom, heartbeat, and image state

The System ▸ Hosts section SHALL show, for the cursor host, its image with the
durable image state, its latest capacity sample (CPUs, load, free and total
memory, and free disk), running and queued jobs on a separate `jobs` row, the
age of the sample, and the age of the last leader heartbeat. Detail values
SHALL wrap at word or middle-dot boundaries without splitting words. The panel
SHALL read these from the host snapshot the hydration already builds and MUST
NOT probe a host while rendering. A host with no sample or heartbeat SHALL
omit those rows rather than show a placeholder.

#### Scenario: Half and full width show the same builder facts

- **WHEN** the Hosts section renders at half width or full width with a
  sampled host under the cursor
- **THEN** the detail contains the capacity sample, its `jobs` row, the sample
  age and the heartbeat age without splitting any words across lines

#### Scenario: An unsampled host shows no headroom rows

- **WHEN** the cursor host has no headroom sample and no heartbeat
- **THEN** the detail shows no headroom, sample or beat rows
