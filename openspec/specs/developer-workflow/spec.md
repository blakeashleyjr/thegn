# developer-workflow Specification

## Purpose

Build identity must follow the checkout being compiled, including linked worktrees, without a permanently missing Cargo watch.

## Requirements

### Requirement: Build identity follows the selected Git checkout

The build script SHALL identify the checkout being compiled and register existing
Git metadata inputs needed to invalidate that identity when HEAD changes.

#### Scenario: A commit changes only the branch ref

- **WHEN** the selected branch advances without changing application source
- **THEN** the next build refreshes its embedded commit identity

#### Scenario: An unchanged linked checkout is built twice

- **WHEN** the checkout and its Git identity are unchanged
- **THEN** the second build remains fresh without an invalid gitfile/HEAD watch

#### Scenario: A source archive is built

- **WHEN** Git metadata is unavailable
- **THEN** the build succeeds with empty commit identity and no missing Git watches

### Requirement: Smoke and just recipes use the active Cargo binary

The smoke script and just recipes that build and run `thegn` SHALL resolve the
binary from `CARGO_TARGET_DIR` when it is set. Smoke SHALL refuse to run a
binary whose embedded commit differs from the checkout's `HEAD`.

#### Scenario: Smoke uses the selected target directory

- **WHEN** `just smoke` runs with `CARGO_TARGET_DIR` set
- **THEN** it runs the binary built at `$CARGO_TARGET_DIR/debug/thegn`

#### Scenario: Smoke refuses a stale binary

- **WHEN** the binary's embedded commit differs from the checkout's `HEAD`
- **THEN** smoke refuses to run its checks
