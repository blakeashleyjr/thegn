## ADDED Requirements

### Requirement: A second instance layers an overlay over the shared config

When `THEGN_CONFIG_DIR` names a directory other than
`$XDG_CONFIG_HOME/thegn` and that directory contains `overlay.toml`, the base
configuration layer SHALL be the shared `$XDG_CONFIG_HOME/thegn/config.toml`
with `overlay.toml` deep-merged over it, and the instance's own `config.toml`
SHALL NOT be read. Overlay keys SHALL win over shared keys. An overlay that
cannot be read or parsed SHALL refuse admission. Without an `overlay.toml` the
instance's own `config.toml` is the base, as before. The path that config
writers edit SHALL be the overlay for such an instance.

#### Scenario: A shared key reaches the second instance

- **WHEN** the shared config sets `branch_prefix = "shared/"` and the dev
  overlay sets only `[serve] bind`
- **THEN** the dev instance's effective `branch_prefix` is `shared/` and its
  `[serve] bind` is the overlay's

#### Scenario: A dev write does not touch the shared file

- **WHEN** the dev instance runs `config set` for any key
- **THEN** the write lands in `overlay.toml` and the shared `config.toml` is
  unchanged

### Requirement: The keyring service follows the instance

Secrets SHALL be stored under the keyring service `thegn-dev` when the
instance's `THEGN_CONFIG_DIR` differs from the shared config dir, and under
`thegn` otherwise, regardless of `THEGN_CHANNEL`.

#### Scenario: Stable opened in dev mode keeps its secrets

- **WHEN** the default instance is started with `THEGN_CHANNEL=dev`
- **THEN** its secrets are still read from and written to the `thegn` service
