## ADDED Requirements

### Requirement: Agent presets are data

Thegn SHALL represent agent presets as TOML data with `schema = 1`, `id`, `revision`, `[match]`,
`[versions]`, `[home]`, credentials, environment, nesting, and egress facts. Presets SHALL apply only to
`[[agents]]` and `[[tools]]` launches. A preset SHALL NOT require per-agent Rust code. Resolution SHALL
layer shipped data, the user directory file, then inline `[agent_preset.<id>]` data. A user directory file
SHALL replace its shipped preset wholesale and MUST set `based_on`. Presets SHALL NOT be fetched from a
network. Presets SHALL NOT be available to repository config. `ANTHROPIC_API_KEY` SHALL be supplied by the
Claude preset and SHALL NOT remain in the global environment passthrough.

#### Scenario: Inline preset layers on shipped data

- **WHEN** shipped, user-file, and inline data define the same preset
- **THEN** the user file replaces the shipped preset wholesale and the inline data layers on that resolved
  preset
- **AND** the user file names its shipped base with `based_on`

#### Scenario: Preset data is local and applies to configured launches

- **WHEN** an agent or tool launch resolves a preset
- **THEN** it uses local TOML data without a network fetch or an agent-specific Rust implementation
- **AND** other launch kinds do not receive agent presets
- **AND** `ANTHROPIC_API_KEY` comes from the Claude preset, not global passthrough

### Requirement: Preset fields carry evidence

Every security-relevant preset field SHALL carry `evidence` with one of `host`, `vendor`, `secondary`, or
`unverified`. A preset with `verified = false` and an unverified security-relevant field SHALL be report-only;
it MUST NOT be treated as an enforced security policy.

#### Scenario: Unverified preset is report-only

- **WHEN** a preset has `verified = false` and a security-relevant field is marked `unverified`
- **THEN** the preset is reported for review and is not applied as an enforced policy
- **AND** its report does not imply stronger evidence than the field provides

### Requirement: A repository cannot define presets

`RepoConfigFile` SHALL NOT gain an agent preset field. `config validate --strict` SHALL report
`agent_preset` in a repository overlay as forbidden because preset definitions can bind credential paths.
Repository input SHALL NOT widen any preset field beyond its per-key repository clamp class.

#### Scenario: Repository overlay declares an agent preset

- **WHEN** strict validation reads `agent_preset` from a repository overlay
- **THEN** validation reports the key as forbidden and does not load the preset

#### Scenario: Repository attempts to widen a preset field

- **WHEN** a repository overlay supplies a value that widens a preset field
- **THEN** the clamp class for that key prevents the wider value from taking effect

### Requirement: Agent homes are split into writable state and read-only executable config

An agent home SHALL separate writable `[home].state` subdirectories from `[[home.exec_config]]` entries the
host later executes or loads. Executable config entries SHALL be read-only or provided through a private
per-worktree shadow. Thegn MUST NOT expose a wholesale read-write agent home. Missing read-only entries SHALL
receive host-created placeholders, created once by default. A Landlock-only host SHALL grant only state
subdirectories, or refuse with `ExecConfigUnprotectable` when executable configuration cannot be protected.
Private per-worktree shadows are the default when executable config requires private mutable state.

#### Scenario: Agent writes state without changing executable configuration

- **WHEN** an agent runs with writable state and executable configuration
- **THEN** it can write only the configured state subdirectories
- **AND** files the host later executes or loads remain read-only or are private per-worktree shadows

#### Scenario: Missing executable configuration receives a placeholder

- **WHEN** a read-only executable-config entry is absent on the host
- **THEN** the host creates its placeholder once before launch and presents it read-only

#### Scenario: Landlock cannot protect executable configuration

- **WHEN** a Landlock-only host cannot protect an executable-config entry
- **THEN** it refuses with `ExecConfigUnprotectable` instead of making the agent home writable

## MODIFIED Requirements

### Requirement: Agent logins sync into sandboxes

When a worktree's interactive process runs in a provider sandbox, thegn SHALL upload the relevant agents'
host config and credential files so the agent is logged in there. The critical files list SHALL come from
the resolved preset data, not a hard-coded list. Critical files MUST be uploaded first without a budget
check; remaining config files are best-effort under a time budget with bounded concurrency, and executable
bits MUST be preserved. Every non-executable file carried into the sandbox, including account-home files,
MUST land owner-only (mode 0600 where the provider supports modes). If an account-home write fails after any
write was attempted, thegn MUST make a bounded best-effort attempt to discard the staging directory even
when the upload step budget has expired.

#### Scenario: Preset defines auth-critical login files

- **WHEN** provider login sync resolves a preset with a critical-files list
- **THEN** those preset-defined files are uploaded first without a budget check
- **AND** the upload does not use a hard-coded critical-files list

#### Scenario: Auth-critical files guarantee a usable agent

- **WHEN** an agent's login sync runs against a slow provider and the full config tree cannot finish within
  the budget
- **THEN** the preset-defined critical files have already been uploaded
- **AND** only non-critical extras may be missing

#### Scenario: Account credential homes stay owner-only

- **WHEN** an authed account's home is uploaded to `$HOME/.thegn/accounts/<provider>/<slug>/`
- **THEN** its non-executable files are owner-only in the sandbox, as the Phase 1 auth files are
- **AND** an executable hook keeps its executable bit
