# config: environment contract

## MODIFIED Requirements

### Requirement: Environment overrides are complete and exercised

Every config key that the default configuration can address SHALL either be settable as `THEGN__<SECTION>__<KEY>` through the generic environment layer or be covered by its deny list, `GENERIC_DENY` in `thegn-core`'s `env_contract`. The hand-written `THEGN_<SECTION>_<KEY>` lines in `Config::env_overlay` are frozen compatibility names: the set MUST NOT grow, and each one MUST be exercised by the env coverage unit test.

#### Scenario: New key that is neither settable nor denied

- **WHEN** a key that is unset by default is added without listing it as settable or denied
- **THEN** `env_overlay_coverage` fails naming the key

#### Scenario: New hand-written override

- **WHEN** a `THEGN_<SECTION>_<KEY>` line is added to `env_overlay`
- **THEN** the coverage test fails and points to `THEGN__SECTION__KEY`

#### Scenario: Worktree auto-suspend can be configured or disabled

- **WHEN** `[worktree] auto_suspend_secs = 420` is set, or
  `THEGN_WORKTREE_AUTO_SUSPEND_SECS=0` is supplied
- **THEN** the effective value is respectively `420` or `0`

## ADDED Requirements

### Requirement: Generic environment layer

`THEGN__<SECTION>__<KEY>` SHALL set the config key `<section>.<key>` with the value rules of `--set`. The layer SHALL apply after the hand-written environment names and before `--set`. Keys that decide trust, isolation or spending, or that hold credentials, MUST NOT be settable through it. Diagnostics MUST name the variable and MUST NOT include its value.

#### Scenario: Precedence

- **WHEN** the file, `THEGN_THEME_ACCENT`, `THEGN__THEME__ACCENT` and `--set theme.accent` each supply a value
- **THEN** the `--set` value wins, and without it the `THEGN__THEME__ACCENT` value wins

#### Scenario: Denied key

- **WHEN** `THEGN__AUTOPILOT__ENABLED=true` is in the environment
- **THEN** `autopilot.enabled` keeps its configured value

#### Scenario: Invalid value

- **WHEN** a generic variable holds a value that its key does not accept
- **THEN** admission refuses the environment, naming the variable but not the value

### Requirement: Environment variable registry and child contract

Every `THEGN_*` name used in `crates/` or read in `extensions/` SHALL be in `env_contract::REGISTRY` with a class and a one-line description, and the registry SHALL hold no unused name. The `environment-variables` help page SHALL be generated from it. Daemon sessions, forked sessions and agent launches SHALL receive `THEGN_CONTRACT` with the current contract version, and a caller-supplied value MUST NOT replace it in a daemon session.

#### Scenario: Unregistered name

- **WHEN** code uses a `THEGN_*` name that is not in the registry
- **THEN** `env_contract_coverage` fails naming the variable and a file that uses it

#### Scenario: Spoofed contract version

- **WHEN** a session is started with `THEGN_CONTRACT=spoofed`
- **THEN** the session's environment holds `THEGN_CONTRACT` once, with thegn's version
