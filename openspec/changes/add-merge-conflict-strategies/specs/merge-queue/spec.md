# Merge queue

## ADDED Requirements

### Requirement: Append-only conflict strategies are pure and fail closed

The core SHALL provide pure `union` and `json-array-union` strategies. JSON
array union SHALL parse the base and both sides as JSON documents, recursively
union arrays held in objects, retain distinct entries from ours followed by
entries from theirs, use a configured dotted identity key or the whole value as
identity, and optionally sort by a configured dotted key. Invalid JSON,
conflicting non-array values, or a missing configured identity key MUST return
an error so the caller can leave the conflict unresolved.

#### Scenario: Both sides append entries to a JSON registry

- **WHEN** both sides contain valid JSON arrays with new entries
- **THEN** the strategy keeps entries from both sides, avoids duplicate
  identities, and emits valid JSON in the requested order

#### Scenario: A configured identity key is absent

- **WHEN** an array entry has no configured identity key
- **THEN** the strategy returns an error and does not produce a resolution

#### Scenario: A JSON side is malformed

- **WHEN** the base or either side is invalid JSON, or a non-array value has
  incompatible edits
- **THEN** the strategy returns an error and the caller leaves the conflict
  unresolved

### Requirement: Merge strategy paths are explicit

The config SHALL accept `[merge.strategies]` path patterns mapped to `union` or
`json-array-union`. A JSON rule MAY provide `identity_key` and `sort_key` dotted
field paths. A matching exact or more-specific pattern SHALL take precedence
over a broader pattern.

#### Scenario: A specific registry rule overrides a broader JSON rule

- **WHEN** both `delivery/*.json` and `delivery/index.json` match a path
- **THEN** the `delivery/index.json` rule is selected
