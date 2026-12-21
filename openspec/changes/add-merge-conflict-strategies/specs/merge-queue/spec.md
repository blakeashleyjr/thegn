# Merge queue

## ADDED Requirements

### Requirement: Append-only conflict strategies are pure and fail closed

The core SHALL provide pure `union` and `json-array-union` strategies. JSON
array union SHALL parse the base and both sides as JSON documents, use the
shared base to distinguish edits from unchanged entries, and retain entries
from both sides. A rule may select one array with `array_path`; configured
identity and sort keys apply only to that array. `sort_order = "issue-number"`
orders `THE-N` issue identifiers numerically. Output uses two-space
indentation, preserves source object-member order, and ends with one newline.
Invalid JSON, duplicate object members, conflicting edits, or a missing
configured key MUST return an error so the caller can leave the conflict
unresolved.

#### Scenario: Both sides append entries to a JSON registry

- **WHEN** both sides contain valid JSON arrays with new entries
- **THEN** the strategy keeps entries from both sides, avoids duplicate
  identities, and emits valid JSON in the requested order

#### Scenario: A configured identity key is absent

- **WHEN** an array entry has no configured identity key
- **THEN** the strategy returns an error and does not produce a resolution

#### Scenario: Both sides add a different array outside the selected registry

- **WHEN** an `array_path` is selected and both sides add the same new member
  holding different arrays elsewhere in the document, including an empty
  array on one side
- **THEN** the strategy returns an error rather than treating the empty array
  as unchanged; identical additions still merge

#### Scenario: A dotted object key does not match a nested registry path

- **WHEN** `array_path` selects `registry.entries` and the document also has a
  literal top-level key named `registry.entries`
- **THEN** only the nested `registry.entries` array is selected for union, and
  conflicting additions to the literal key return an error

#### Scenario: A JSON side is malformed

- **WHEN** the base or either side is invalid JSON, or a non-array value has
  incompatible edits
- **THEN** the strategy returns an error and the caller leaves the conflict
  unresolved

#### Scenario: Different values are added at an unselected array member

- **WHEN** both sides add the same object member outside the configured
  `array_path`, but its arrays differ
- **THEN** the strategy returns an error and the caller leaves the conflict
  unresolved

### Requirement: Merge strategy paths are explicit

The config SHALL accept `[merge.strategies]` path patterns mapped to `union` or
`json-array-union`. A JSON rule MAY provide `array_path`, `identity_key`,
`sort_key`, and `sort_order` settings. A matching exact or more-specific pattern
SHALL take precedence over a broader pattern. Trusted
`[workspace.<slug>.merge.strategies]` rules
override profile-wide rules for their bound repository; repo-root `.thegn.*`
files cannot grant themselves these automatic-resolution rules.

#### Scenario: A specific registry rule overrides a broader JSON rule

- **WHEN** both `delivery/*.json` and `delivery/index.json` match a path
- **THEN** the `delivery/index.json` rule is selected
