# system-monitor delta

### Requirement: Linux metrics recover from replaced devices and bounded scope inventories

Linux thermal collection SHALL detect a replaced thermal zone or cooling device
when its sysfs name is reused by comparing entry identity as well as name. A
rediscovery SHALL preserve alarm and temperature plausibility state for zones
whose identity is unchanged. A zram `mm_stat` reader that is absent or becomes
stale SHALL retry opening its path on a later read. Linux slice scope selection
SHALL ignore non-scope cgroup entries when applying its 512-scope limit, sort
accepted scopes before truncation, and bound each directory walk to 4,096 raw
entries.

#### Scenario: A thermal zone is replaced under the same sysfs name

- **WHEN** Linux unregisters a thermal zone and a replacement appears under the same `thermal_zoneN` name
- **THEN** the next periodic inventory comparison detects the new entry identity and refreshes its metadata and temperature reader

#### Scenario: Cooling inventory changes while a zone has alarm history

- **WHEN** a cooling device is added or removed while an unchanged zone has previously counted a trip crossing
- **THEN** the cooling aggregate reflects the new inventory and the zone retains its alarm and plausibility state

#### Scenario: A zram device returns after its reader becomes stale

- **WHEN** a later read finds the saved `mm_stat` path readable after the reader was absent
- **THEN** the collector reopens the path and publishes the device's statistics again

#### Scenario: Scope enumeration order places controls and overflow first

- **WHEN** a slice directory walk returns control files and scopes beyond the 512-scope cap before the expected scopes
- **THEN** control files do not consume the cap and the same sorted set of at most 512 scopes is selected from the first 4,096 walked entries
