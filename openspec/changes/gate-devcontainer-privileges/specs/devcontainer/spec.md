## ADDED Requirements

### Requirement: CLI startup is bound to one supported OCI endpoint

Before using the devcontainer CLI, thegn SHALL resolve one unambiguous,
supported local OCI executable from the configured backend chain. The resolved
executable and endpoint context SHALL travel through startup inputs and the
provider command contract so CLI startup and later inspection/removal address
the same endpoint. Docker CLI calls SHALL pin the default Docker context and
decline configured remote contexts that cannot be represented by the local
provider contract. The selected engine SHALL pass a bounded usability probe
before `up` is admitted. Compose projects and Ready-host remote OCI endpoints
SHALL keep startup on the native OCI path.

#### Scenario: A unique engine is carried through provider startup

- **WHEN** exactly one supported local engine is available in the eligible
  backend chain
- **THEN** the provider receives that engine executable and its local context
  and passes the executable to the devcontainer CLI, while Docker `up` and
  pane `exec` use the same default Docker context

#### Scenario: Ambiguous or unavailable engine falls back to native OCI

- **WHEN** no supported engine is available, multiple supported engines are
  available, or the configured chain requires an unsupported endpoint
- **THEN** the devcontainer CLI provider is ineligible and native OCI startup
  resolves the sandbox endpoint

#### Scenario: Compose and Ready-host endpoints remain native

- **WHEN** the selected devcontainer uses Compose or a Ready host supplies a
  remote OCI URL
- **THEN** the devcontainer CLI provider is ineligible and native OCI startup
  keeps control of engine selection

#### Scenario: An installed but unusable engine declines before `up`

- **WHEN** the selected engine executable exists but its bounded `info` probe
  fails or times out
- **THEN** CLI startup is declined before `up` is spawned and native OCI may
  resolve its configured backend chain

## MODIFIED Requirements

### Requirement: Unsafe, reserved, editor-only, and unknown fields have distinct outcomes

thegn MUST refuse `privileged`, `capAdd`, `securityOpt`, `runArgs`, and `init`
without creating an approval path or passing them to the CLI provider. It MUST
also refuse bind mounts whose resolved source equals, contains, or follows a
symlink to a container-engine socket or thegn control/state directory. Such a
mount MUST be omitted from the sandbox mount list and from the generic
`devcontainer.mounts` approval request, and the refusal MUST be reported with
text beginning `refused: engine-socket`. The refusal remains unconditional
until a per-repository privilege grant exists.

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

### Requirement: Devcontainer lifecycle trust keys preserve command form

The lifecycle trust value SHALL distinguish shell strings from argv arrays and
retain argv element boundaries. Its versioned value SHALL be incompatible with
legacy lifecycle approvals, requiring one-time reapproval after upgrade.

#### Scenario: Legacy lifecycle approval requires reapproval

- **WHEN** a stored lifecycle approval uses the legacy value format
- **THEN** it does not approve lifecycle commands under the versioned format,
  the commands remain pending, and no lifecycle step is emitted
