# Nix transfer proxy lifecycle

## ADDED Requirements

### Requirement: Nix copy proxy wrappers are attempt-scoped

Each host-side Nix P2P copy MUST use a proxy wrapper created exclusively inside
a unique owner-only directory. Wrapper creation MUST NOT follow or replace a
pre-existing path. The directory MUST remain alive for the copy attempt and
cleanup MUST remove only that attempt's directory.

The `NIX_SSHOPTS` paths for the proxy wrapper and managed identity MUST be
representable as single unquoted tokens. Paths containing whitespace, shell
special characters, or OpenSSH `%` token markers MUST be rejected before
launching `nix copy`, with a diagnostic identifying the unsupported local path.

#### Scenario: A legacy fixed path is planted

- **WHEN** the old fixed wrapper path is a symlink before a Nix P2P copy
- **THEN** the copy uses a different exclusive wrapper and leaves the symlink
  target unchanged

#### Scenario: Copies overlap

- **WHEN** two Nix P2P copy attempts create wrappers concurrently
- **THEN** each attempt receives a distinct wrapper and cleanup of one attempt
  leaves the other wrapper available

#### Scenario: A managed path cannot be carried through NIX_SSHOPTS

- **WHEN** the managed identity or attempt-scoped proxy wrapper path contains whitespace, shell-special characters, or an OpenSSH `%` token marker
- **THEN** the host refuses the Nix P2P copy before launching `nix copy` and reports which local path cannot be represented safely
