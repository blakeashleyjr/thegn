# merge-queue delta

## Requirement: Gate only an exclusively admitted exact local checkout

A nonempty local gate MUST establish supported locking and physical linked-Git
identity before preparation. Admission failures MUST be infrastructure errors,
not branch failures or permission to continue unlocked. A reused gate MUST NOT
recursively purge an unknown path or globally prune registrations for repair.
Gate-owned Git operations and the inherited setup/gate Git environment MUST use
the original objects of pinned OIDs, not mutable replacement objects, without
editing the user's replacement refs or configuration. When admission refuses
an unsafe directory, its diagnostic MUST include the offending path, numeric
owner UID, and octal mode.

#### Scenario: Unsafe directory refusal identifies the offending component

- **WHEN** a gate directory ancestor is refused for unsafe ownership or permissions
- **THEN** the admission diagnostic names that ancestor's path
- **AND** it reports the ancestor's numeric owner UID and octal mode
