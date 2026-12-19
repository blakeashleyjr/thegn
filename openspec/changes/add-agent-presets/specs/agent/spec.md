## ADDED Requirements

### Requirement: Agent presets are data

Thegn SHALL represent agent presets as TOML data with `schema = 1`, `id`, `revision`, `[match]`,
`[versions]`, `[home]`, credentials, environment, nesting, and egress facts. Presets SHALL apply only to
`[[agents]]` and `[[tools]]` launches. A preset SHALL NOT require per-agent Rust code. Resolution SHALL
layer shipped data, the user directory file, then inline `[agent_preset.<id>]` data. A user directory file
SHALL replace its shipped preset wholesale and MUST set `based_on`. Presets SHALL NOT be fetched from a
network. Presets SHALL NOT be available to repository config. `ANTHROPIC_API_KEY` SHALL be supplied by the
Claude preset for non-sealed launches and SHALL NOT remain in the global environment passthrough. Sealed
launches MUST remove ambient preset credential passthrough; sealed API-key credentials require an explicit
trusted entry secret reference through `env:` or `file:` indirection. Unsupported credential modes MUST
refuse the launch.

#### Scenario: Inline preset layers on shipped data

- **WHEN** shipped, user-file, and inline data define the same preset
- **THEN** the user file replaces the shipped preset wholesale and the inline data layers on that resolved
  preset
- **AND** the user file names its shipped base with `based_on`

#### Scenario: Preset data is local and applies to configured launches

- **WHEN** an agent or tool launch resolves a preset
- **THEN** it uses local TOML data without a network fetch or an agent-specific Rust implementation
- **AND** other launch kinds do not receive agent presets
- **AND** for non-sealed Claude launches, `ANTHROPIC_API_KEY` comes from the Claude preset, not global passthrough

#### Scenario: Sealed Claude launch uses an explicit secret reference

- **WHEN** a sealed Claude launch requires API-key credentials
- **THEN** ambient preset credential passthrough is removed
- **AND** the key is available only through a trusted entry's explicit `env:` or `file:` secret reference
- **AND** the launch is refused when the credential mode is unsupported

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
Repository input SHALL NOT widen any preset field beyond its per-key repository clamp class. The clamp
class SHALL be Forbidden for preset definitions (`agent_preset.<id>`), entry preset selector and argv-
injection keys (`agent_preset`, `agent_preset_inject`), and sandbox preset application mode
(`[sandbox].agent_presets`). The minimum-evidence key (`[sandbox].agent_preset_min_evidence`) SHALL use a
Floor clamp. The nesting key (`[sandbox].agent_nesting`) SHALL use a Floor clamp, subject to the B32
trusted-permission rule.

#### Scenario: Repository overlay declares an agent preset

- **WHEN** strict validation reads `agent_preset` from a repository overlay
- **THEN** validation reports the key as forbidden and does not load the preset

#### Scenario: Repository attempts to widen a preset field

- **WHEN** a repository overlay supplies a value that widens a preset field
- **THEN** the clamp class for that key prevents the wider value from taking effect

#### Scenario: Repository config clamps preset-related keys by class

- **WHEN** a repository overlay sets a preset definition, selector, injection key, application mode,
  minimum evidence, or nesting preference
- **THEN** Forbidden keys are rejected, minimum evidence cannot be lowered, and nesting cannot be widened
- **AND** the B32 rule still requires trusted `[sandbox.linux] nested_sandbox = "allow"` for repository
  `agent_nesting = "both"`

### Requirement: Agent homes are split into writable state and read-only executable config

An agent home SHALL separate writable `[home].state` subdirectories from `[[home.exec_config]]` entries the
host later executes or loads. Validation MUST reject a writable state or path entry that contains executable
configuration. Executable config entries SHALL be read-only or provided through a private per-worktree
shadow, and the host MUST never execute or load from a writable private shadow. Thegn MUST NOT expose a
wholesale read-write agent home. Missing read-only entries SHALL receive valid host-created placeholders
without overwriting existing files; placeholders are created once by default. If a missing entry cannot be
pinned, the safe fallback SHALL be a read-only home. A Landlock-only host SHALL grant only state
subdirectories, or refuse with `ExecConfigUnprotectable` when executable configuration cannot be protected.
Private per-worktree shadows are the default when executable config requires private mutable state.

#### Scenario: Agent writes state without changing executable configuration

- **WHEN** an agent runs with writable state and executable configuration
- **THEN** it can write only the configured state subdirectories
- **AND** files the host later executes or loads remain read-only or are private per-worktree shadows
- **AND** no writable private shadow is executed or loaded by the host

#### Scenario: Missing executable configuration receives a placeholder

- **WHEN** a read-only executable-config entry is absent on the host
- **THEN** the host creates a valid placeholder once before launch if the entry is absent
- **AND** it does not overwrite an existing file and presents the entry read-only

#### Scenario: Missing executable configuration cannot be pinned

- **WHEN** an executable-config entry is missing and cannot be pinned read-only or supplied by a safe shadow
- **THEN** the launch falls back to a read-only home
- **AND** it does not expose the home or entry as writable

#### Scenario: Writable entry overlaps executable configuration

- **WHEN** validation finds that a writable state or path entry contains an executable-config entry
- **THEN** validation rejects the preset

#### Scenario: Landlock cannot protect executable configuration

- **WHEN** a Landlock-only host cannot protect an executable-config entry
- **THEN** it refuses with `ExecConfigUnprotectable` instead of making the agent home writable

## MODIFIED Requirements

### Requirement: Agent logins sync into sandboxes

When a worktree's interactive process runs in a provider sandbox, thegn SHALL upload the relevant agents'
host config and credential files so the agent is logged in there. For a matched preset, the critical files
list SHALL come from the resolved preset data, not a hard-coded list. For an agent without a matched preset,
login sync SHALL use `harness::HomeSpec.auth_files`. Critical files MUST be uploaded first without a budget
check; remaining config files are best-effort under a time budget with bounded concurrency, and executable
bits MUST be preserved. After critical files upload, the agent SHALL be authenticated and usable; only
non-critical extras may be missing. Every non-executable file carried into the sandbox, including
account-home files, MUST land owner-only (mode 0600 where the provider supports modes). If an account-home
write fails after any write was attempted, thegn MUST make a bounded best-effort attempt to discard the
staging directory even when the upload step budget has expired.

#### Scenario: Preset defines auth-critical login files

- **WHEN** provider login sync resolves a matched preset with a critical-files list
- **THEN** those preset-defined files are uploaded first without a budget check
- **AND** the upload does not use a hard-coded critical-files list

#### Scenario: Unmatched agent keeps harness auth-file sync

- **WHEN** provider login sync runs for an agent with no matched preset
- **THEN** its critical files come from `harness::HomeSpec.auth_files`
- **AND** the agent is authenticated and usable after those critical files upload

#### Scenario: Auth-critical files guarantee a usable agent

- **WHEN** an agent's login sync runs against a slow provider and the full config tree cannot finish within
  the budget
- **THEN** the matched preset's critical files have already been uploaded
- **AND** the agent is authenticated and usable
- **AND** only non-critical extras may be missing

#### Scenario: Account credential homes stay owner-only

- **WHEN** an authed account's home is uploaded to `$HOME/.thegn/accounts/<provider>/<slug>/`
- **THEN** its non-executable files are owner-only in the sandbox, as the Phase 1 auth files are
- **AND** an executable hook keeps its executable bit
