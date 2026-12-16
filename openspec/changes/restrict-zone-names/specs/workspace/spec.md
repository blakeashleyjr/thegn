## Modified Requirements

### Requirement: A workspace may belong to a zone

A workspace SHALL optionally belong to exactly one zone within its profile,
recorded as membership in the state database and never inferred from a filesystem
path. The `thegn zone` command SHALL create, rename, list, delete, and assign
zones; assigning ensures the workspace is registered (keeping an existing
workspace's name), and deleting a zone with members is refused unless forced
(which unassigns its members first). Assigning a path outside any git repository
MUST be refused without registering a workspace, and a zone MUST NOT be created
or renamed to a name that is empty after trimming, to `none` in any casing, or
to `-`, which `zone assign` reads as "unassign".

#### Scenario: Whitespace-only zone names are refused

- **WHEN** the user creates or renames a zone using a name containing only
  whitespace
- **THEN** the command refuses and leaves the zone registry unchanged

#### Scenario: Reserved unassign names are refused

- **WHEN** the user creates or renames a zone named `none` in any casing or `-`
- **THEN** the command refuses and leaves the zone registry unchanged

#### Scenario: Assigning a non-repository path leaves the registry unchanged

- **WHEN** the user assigns a zone to a path outside any Git repository
- **THEN** the command refuses and does not register a workspace or change zone
  membership
