## ADDED Requirements

### Requirement: CLI startup checks the pinned merged configuration

Before `up`, thegn SHALL run `read-configuration --include-merged-configuration`
with the same immutable configuration snapshot, workspace, selected endpoint,
and cleared, allowlisted environment as `up`. The provider SHALL accept only
`@devcontainers/cli` version 0.70.0. It SHALL retain at most 1 MiB of stdout,
fail on overflow, retain at most 16 KiB of stderr, and use `START_TIMEOUT`.
Failed commands, invalid JSON, a missing or invalid `mergedConfiguration`, and
any disallowed merged privilege request SHALL refuse provider startup before
`up`, allowing native OCI fallback. `init: true` alone is allowed. The check
SHALL include image-label and feature metadata merged by the pinned CLI.

#### Scenario: Merged privilege request refuses before up

- **WHEN** the merged configuration requests a privilege from a feature, image
  label, or repo config
- **THEN** the provider refuses before spawning `up` and native OCI fallback
  remains available

#### Scenario: Init-only merged configuration reaches up

- **WHEN** `init: true` is the only privilege request in the merged config
- **THEN** the provider admits `up`

#### Scenario: Incomplete or oversized output refuses before up

- **WHEN** merged configuration inspection fails, is unsupported, malformed,
  incomplete, or exceeds the stdout bound
- **THEN** the provider refuses before spawning `up`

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

### Requirement: CLI startup verifies and cleans up the created container

After `up` exits, thegn SHALL capture no more than 1 MiB of stdout and use an
invocation-specific engine label to attribute the container independently of
the CLI report. A uniquely attributed full container ID SHALL be inspected
through the same selected OCI endpoint before publishing a usable CLI session.
The inspection SHALL identify the exact ID and provide complete privilege
fields before the merged privilege checks can pass. A mismatch, malformed or
truncated report, or nonzero `up` exit SHALL refuse CLI entry and remove only
the uniquely attributable container. Native OCI fallback is allowed after
confirmed cleanup or verified absence. Unresolved ownership, incomplete
inspection, or unconfirmed cleanup SHALL retain startup custody and refuse
fallback.

#### Scenario: Matching created container is inspected before session publish

- **WHEN** `up` reports a valid container ID and same-endpoint inspection
  identifies it with no disallowed privilege requests
- **THEN** the CLI session becomes usable only after inspection completes

#### Scenario: Mismatched created container is removed before fallback

- **WHEN** inspection identifies disallowed privileges or a different
  container
- **THEN** thegn removes the reported container with `rm -f` and falls back

#### Scenario: Malformed or truncated CLI output with invocation ownership

- **WHEN** `up` emits malformed or oversized output but the invocation label
  uniquely identifies one full container ID
- **THEN** thegn inspects and removes only that container before native fallback

#### Scenario: Cleanup cannot establish safe fallback

- **WHEN** ownership is ambiguous, inspection is incomplete, or removal fails
- **THEN** startup remains held with the verification and cleanup reason

#### Scenario: Entry remains bound to the inspected ID

- **WHEN** the CLI session is published after exact-ID inspection
- **THEN** every entry command names that full ID even if workspace label
  resolution later selects another container
  to native OCI only after removal succeeds

#### Scenario: Created ID or cleanup cannot be verified

- **WHEN** `up` output is malformed or oversized without an attributable ID,
  or `rm -f` fails
- **THEN** CLI entry is refused and startup remains held without native OCI
  fallback

## MODIFIED Requirements

### Requirement: Unsafe, reserved, editor-only, and unknown fields have distinct outcomes

thegn MUST refuse `privileged`, `capAdd`, `securityOpt`, and `runArgs`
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

Startup SHALL inspect image-label `devcontainer.metadata` through the pinned
CLI's merged configuration. Read-only selection and doctor surfaces do not run
that startup preflight and MUST NOT claim to have inspected the image label.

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

#### Scenario: Protected descendants and unrepresentable binds use native fallback

- **WHEN** an approved devcontainer contains a bind inside thegn's control/state
  directory or a bind whose substituted source or target contains `:`
- **THEN** the protected bind is refused and the unrepresentable bind is
  skipped, neither bind reaches native sandbox mounts, and the raw CLI provider
  remains ineligible even when no mount approval is pending for the refusal
