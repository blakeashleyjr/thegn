## ADDED Requirements

### Requirement: Hardcoded policy constants are tagged or pinned

A per-file count ratchet SHALL track named `Duration` constants and
limit-named integer constants in `crates/thegn-host/src`, `gui/thegn-gui/src`
and `crates/thegn-svc/src/control`, outside tests. A constant SHALL NOT count
when it carries a `// policy: <config key>`, `// mechanism: <why>` or
`// floor: <why>` tag on its line or in the contiguous comment block directly
above it. Regenerating the allowlist SHALL lower counts and MUST refuse to raise
one. Every `// floor:` constant SHALL be listed in a generated fragment of the
configuration help page, and the gate SHALL fail when that fragment drifts from
the source.

#### Scenario: A new untagged timing constant fails

- **WHEN** a new `const POLL: Duration` without a tag is added to a scoped file
- **THEN** `just ratchets` fails naming the file and its new count

#### Scenario: A tagged constant passes

- **WHEN** the same constant carries `// policy: ui.poll_ms`
- **THEN** the ratchet stays clean

#### Scenario: Regeneration cannot raise a pin

- **WHEN** `just ratchet-update` runs while a file's count exceeds its pin
- **THEN** it fails and leaves the allowlist unchanged

#### Scenario: A floor constant is documented

- **WHEN** a constant gains a `// floor:` tag and the help fragment is not
  regenerated
- **THEN** `just ratchets` fails until `just ratchet-update` lists it
