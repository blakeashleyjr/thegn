# Local act execution

## Requirements

### Anonymous defaults and credential admission

The local act guard SHALL mask act's implicit `.secrets` file discovery for
every run. It SHALL refuse secret files and credentials configured in actrc
files. Credentialed execution SHALL require a non-empty `NIX_GITHUB_TOKEN`
provided with `--secret` on the current invocation. The guard SHALL refuse env
files and `--env` injection of the host `NIX_GITHUB_TOKEN`.

#### Scenario: stale secrets file is ignored

- **WHEN** a local act run is started without an explicit secret
- **THEN** act receives the OS null device as its secret file, regardless of a
  `.secrets` file in the checkout

#### Scenario: credential is explicit and limited

- **WHEN** a caller supplies a secret file, an actrc secret, an env file, host
  token injection, or any secret name other than `NIX_GITHUB_TOKEN`
- **THEN** the guard refuses execution

### Disposable local runs

The local act guard SHALL refuse `--reuse`, `--action-cache-path`, and
`--action-offline-mode` and SHALL remove the job container after every accepted
run.

#### Scenario: state reuse is disabled

- **WHEN** reuse or an action cache is requested by the invocation or actrc
- **THEN** the guard refuses execution

### Runner image admission

Every effective runner image mapping SHALL exactly match a digest-pinned
mapping in the repository `.actrc`; user actrc and command-line overrides that
change or add an image SHALL be refused.

#### Scenario: runner image differs from repository pin

- **WHEN** a user actrc or invocation selects a different or unadmitted image
- **THEN** the guard refuses execution
