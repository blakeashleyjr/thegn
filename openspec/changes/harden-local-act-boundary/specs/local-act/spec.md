# Local act execution

## Requirements

### Independent launch admission

The local act guard SHALL refuse workflow execution until an independent
trusted launcher verifies an approved immutable workflow and local-action
snapshot, the shared THE-413 OCI image identity including effective job images,
the selected job's credential need and credential class, and disposable
workspace, cache, tool-cache, and engine state. A clean HEAD and a pin in the
current checkout SHALL NOT constitute approval.

#### Scenario: independent admission is unavailable

- **WHEN** a caller requests a local workflow run without the trusted launcher
  and its admission record
- **THEN** the guard refuses before invoking act or exposing host credentials
- **AND** the refusal identifies the missing independent admission boundary

#### Scenario: source or image differs from independent approval

- **WHEN** workflow/action source, a selected job image, or the repository image
  pin differs from the independently approved immutable record
- **THEN** the trusted launcher refuses before running workflow code

### Credential-free boundary

When execution is enabled by the trusted launcher, the local act boundary SHALL
suppress implicit `.secrets`, `.env`, and host `gh auth token` lookups. It SHALL
keep credential-bearing configuration outside the job workspace. Credentials
SHALL be exposed only after independent approval verifies the selected job's
need and the minimum credential permission class.

#### Scenario: implicit credentials cannot reach a runner

- **WHEN** `.secrets`, `.env`, or a host `gh` credential is present
- **THEN** the guard refuses before invoking act
- **AND** none of those credentials is exposed to a job

#### Scenario: credential is explicit and limited

- **WHEN** a caller supplies any credential before independent job and
  credential-class admission is available
- **THEN** the guard refuses execution

### Disposable local runs

The local act boundary SHALL use disposable workspace, cache, engine, and
tool-cache state, or verify retained cache state against the runner digest,
workflow revision, lockfiles, policy, and credential class. It SHALL clean up
or quarantine state after failure, interruption, and credentialed execution.

#### Scenario: state reuse is disabled

- **WHEN** reuse or an action cache is requested by the invocation or actrc
- **THEN** the guard refuses execution

### Workflow selection

Local act job listing and execution recipes SHALL explicitly select
`.github/workflows/ci.yml` and a supported event. The `pull_request` event SHALL
be used for documented job planning.

#### Scenario: documented job planning selects CI job

- **WHEN** a contributor requests the `lint` job through the documented act
  entry point
- **THEN** planning selects `.github/workflows/ci.yml`, `pull_request`, and
  the `lint` job
