## ADDED Requirements

### Requirement: Doctor reports cgroup placement for relevant workloads

On Linux, Doctor SHALL report observable cgroup placement and CPU limits for
the current process and the fleet, verifier, and pane workload cgroups, along
with their governing `thegn.slice` when those cgroups can be observed. Missing
mount or controller observations SHALL be identified as unavailable. On macOS,
Doctor SHALL continue to report the current process nice level.

#### Scenario: Delegated hierarchy has a workload leaf and parent slice

- **WHEN** a delegated cgroup v2 hierarchy exposes a workload leaf beneath
  `thegn.slice`
- **THEN** Doctor reports the leaf and governing slice placement and their
  available CPU limits and throttling counters

#### Scenario: Cgroup files are unavailable

- **WHEN** the current process or a workload cgroup cannot be mapped to a
  mounted controller directory
- **THEN** Doctor identifies the unavailable observation instead of reporting
  an unrelated path

#### Scenario: v1-only and macOS hosts

- **WHEN** Doctor runs on a v1-only Linux host or macOS
- **THEN** Linux reports unavailable unified-v2 placement, while macOS keeps
  reporting its nice level
