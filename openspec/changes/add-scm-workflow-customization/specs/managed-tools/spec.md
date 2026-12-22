# Managed Tools

## ADDED Requirements

### Requirement: difftastic is a known resolvable tool

thegn SHALL register `difft` (difftastic) in the managed-tool catalog, with
override-path and PATH resolution and a probe in `thegn doctor`. Managed
acquisition MUST remain unavailable until THE-182 supplies a reviewed release
pin; a catalog entry alone does not make installation available. Structural
diff modal resolution failures degrade to the internal viewer. Extra `args`
configured with an override path MUST be passed to the overridden binary by
the structural-diff surfaces.

#### Scenario: PATH install resolves without acquisition

- **WHEN** the user already has `difft` on PATH and `structural_diff` is
  active
- **THEN** the PATH binary is used and no download occurs

#### Scenario: Missing reviewed pin prevents managed acquisition

- **WHEN** no reviewed release pin is available for `difft`
- **THEN** managed installation is unavailable and resolution may use only a
  configured path or PATH

#### Scenario: Unresolvable tool degrades the feature

- **WHEN** `difft` resolves through no tier
- **THEN** doctor reports the tool unavailable and diff surfaces use the
  internal viewer

#### Scenario: Override arguments reach difft

- **WHEN** `[managed_tools.difft]` configures both a path and extra arguments
- **THEN** structural diff invokes that path with the configured arguments
  before Git's external-diff arguments
