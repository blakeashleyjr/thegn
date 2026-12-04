## Requirements

### Requirement: Idle tracker refreshes are bounded

The host SHALL schedule issue tracker list refreshes no more frequently than
once every five minutes while using the default idle schedule. Explicit refresh
requests MAY run sooner. The user help SHALL document the default refresh
bounds, cache and deduplication scope, and the cost of an unchanged response
for background network refresh surfaces.

#### Scenario: Idle tracker list is unchanged

- **WHEN** the host remains idle for one hour with tracker accounts configured
- **THEN** its periodic tracker refresh SHALL make no more than twelve list
  refresh passes for the focused repository
- **AND** each configured account SHALL receive at most one list call per pass

#### Scenario: User explicitly refreshes the tracker list

- **WHEN** the user requests an explicit tracker refresh before the next
  periodic slot
- **THEN** the request MAY bypass the periodic cadence
