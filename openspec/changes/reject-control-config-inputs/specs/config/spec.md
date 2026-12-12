## ADDED Requirements

### Requirement: Path settings and SSH destinations reject unsafe text

Strict config validation SHALL reject control characters in `worktrees_dir`
and every `repo_roots` entry, and SHALL reject control characters or values
outside `[user@]host` syntax in `[host.<name>.ssh].host`. Diagnostics MUST
name the offending config key. Config writer entry points used by settings
MUST refuse the same values before writing. Doctor MUST report the same
findings through its config health report.

#### Scenario: Invalid path settings are named

- **WHEN** `worktrees_dir` or a `repo_roots` entry contains a control character
- **THEN** `thegn config validate` reports the key and exits non-zero

#### Scenario: Invalid SSH destination is named

- **WHEN** `[host.<name>.ssh].host` contains control characters or does not
  match `[user@]host`
- **THEN** validation reports `host.<name>.ssh.host` and exits non-zero

#### Scenario: Settings writer refuses invalid values

- **WHEN** a settings writer receives an invalid path or SSH destination
- **THEN** it reports the key and leaves the config file unchanged

#### Scenario: Doctor reports unsafe config values

- **WHEN** the loaded config contains one of these invalid values
- **THEN** doctor reports the same key-specific validation finding
