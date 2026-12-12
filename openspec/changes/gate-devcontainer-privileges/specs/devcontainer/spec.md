## MODIFIED Requirements

### Requirement: Unsafe, reserved, editor-only, and unknown fields have distinct outcomes

thegn MUST refuse `privileged`, `capAdd`, `securityOpt`, `runArgs`, and `init`
without creating an approval path or passing them to the CLI provider. It MUST
also refuse bind mounts whose resolved source equals or is an ancestor of a
container-engine socket, or equals, contains, or lies beneath a thegn
control/state directory. Symlink aliases count. Such a mount MUST be omitted
from the sandbox mount list and from the generic `devcontainer.mounts` approval
request, and the refusal MUST be reported
with text beginning `refused: engine-socket`. The refusal remains unconditional
until a per-repository privilege grant exists. A bind whose substituted source
or target contains `:` MUST be skipped with a warning naming its mount index
and affected field; its resolved values MUST NOT appear in that warning. A
refused or skipped bind MUST make the raw CLI provider ineligible, so native
fallback cannot pass the original declaration through to `devcontainer up`.

Thegn SHALL report recognized reserved repo fields, including
`hostRequirements`, port attributes, `waitFor`, `userEnvProbe`,
`shutdownAction`, remote-UID settings, `secrets`, `workspaceMount`,
`overrideCommand`, compose override, and user settings beyond feature-user
seeding. It SHALL ignore editor-only `customizations` without warning and SHALL
report any other unknown top-level key as unknown and reserved. This inventory
SHALL describe the fields known to this thegn version and MUST NOT promise
automatic parity with the complete or future containers.dev reference.

Image-label `devcontainer.metadata` inspection and merging SHALL remain
reserved. Because selection and doctor do not inspect images, thegn MUST NOT
claim to detect that label.

#### Scenario: Privileged cannot be approved

- **WHEN** a devcontainer declares `privileged: true`, even alongside approved
  categories
- **THEN** privileged mode is not applied or passed to the CLI and the field is
  reported as refused for weakening isolation

#### Scenario: Unknown fields do not silently execute

- **WHEN** a selected file contains an unrecognized top-level field
- **THEN** the field is not applied and is reported as unknown and reserved

#### Scenario: Editor customization stays silent

- **WHEN** a selected file contains `customizations.vscode`
- **THEN** it is ignored without a warning

#### Scenario: Protected bind is not covered by generic mount approval

- **WHEN** a devcontainer declares a bind of an engine socket, an ancestor of
  one, or thegn's control/state directory
- **THEN** the bind is omitted, excluded from `devcontainer.mounts`, and
  reported with text beginning `refused: engine-socket`

#### Scenario: Protected descendants and unrepresentable binds use native fallback

- **WHEN** an approved devcontainer contains a bind inside thegn's control/state
  directory or a bind whose substituted source or target contains `:`
- **THEN** the protected bind is refused and the unrepresentable bind is
  skipped, neither bind reaches native sandbox mounts, and the raw CLI provider
  remains ineligible even when no mount approval is pending for the refusal
