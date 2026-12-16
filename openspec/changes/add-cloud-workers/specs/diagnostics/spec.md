# Diagnostics

## ADDED Requirements

### Requirement: Doctor reports local Codex Cloud exec resume support

`thegn doctor` SHALL probe the local Codex CLI with bounded `codex --version`
and `codex exec resume --help` commands. It SHALL report the Cloud exec resume
surface as supported only for version 0.175.0 or newer when both `--cloud` and
`--json` are declared options. Text and JSON output SHALL report the same
support decision and, when unavailable, the same reason. The probe SHALL be
diagnostic only and SHALL NOT register or enable a worker provider.

#### Scenario: Supported Codex CLI exposes the required options

- **WHEN** the local CLI is version 0.175.0 or newer and declares both options
- **THEN** doctor reports Cloud exec resume as available with no unavailable
  reason

#### Scenario: Codex executable or required option is unavailable

- **WHEN** Codex is missing, below the minimum version, or its resume help does
  not declare either required option
- **THEN** text and JSON doctor output report unavailable with the same reason

#### Scenario: Codex probe times out

- **WHEN** a bounded version or help command exceeds its timeout
- **THEN** doctor reports the surface as unavailable with a timeout reason in
  both text and JSON output

### Requirement: Worker failures have stable codes

Worker lifecycle failures SHALL expose a stable machine-readable code and an
independent safe human-readable message. Diagnostic output MUST NOT include provider
credentials or raw secret material.

#### Scenario: Provider reports a worker failure

- **WHEN** a worker operation fails
- **THEN** diagnostics expose its stable code and safe message independently
  of provider-specific prose

### Requirement: Agent-only environments share one doctor framework

`thegn doctor` SHALL report every agent-only environment through shared rows
(`ledger.intents`, `ledger.orphans`, `slots`, `routing`, `allow_metered`)
followed by exactly one row each for the provider-owned `provider.credential`,
`provider.reachability` and `provider.version` checks. The provider hook and
the inventory listing SHALL each run under a timeout and SHALL turn a timeout
or error into a `warn` row; the doctor run itself never fails on them.
Doctor SHALL NOT reconcile, bind or fail ledger rows. Agent-only environments
SHALL NOT appear in the sandbox provider section or carry "experimental" or
"unverified" lifecycle text; on a channel that clamps them away, the section is
hidden.

#### Scenario: The provider is unreachable

- **WHEN** the provider's doctor hook does not answer within the timeout
- **THEN** each provider row is `warn` with "timed out" and every shared row is
  still reported

#### Scenario: An agent-only environment whose provider name is a sandbox kind

- **WHEN** an agent-only environment names a provider whose sandbox lifecycle
  is live-unverified
- **THEN** the sandbox provider section omits it and no doctor text calls it
  experimental or unverified
