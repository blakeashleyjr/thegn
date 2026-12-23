## MODIFIED Requirements

### Requirement: Release candidates pass the shared integration gate

`just release-gate [candidate]` SHALL run clippy for each feature set
built by the release workflow, `just check-host-cross`, all shell legs of
`just test`, `just smoke`, and the release first-run smoke against a candidate built from the checked-out
commit or supplied by the pre-tag job. The combined lane `integration-check`
and configured merge-queue gate SHALL use this gate. The Linux and macOS
pre-tag CI jobs SHALL use this gate with their release candidate.

#### Scenario: Release-only feature code breaks

- **WHEN** the release-only `iroh` code does not compile cleanly
- **THEN** `release-gate` fails before integration evidence or a tag is accepted

#### Scenario: A shell gate regresses

- **WHEN** a shell leg of `just test`, `just smoke`, or first-run smoke fails
- **THEN** `release-gate` fails before integration evidence or a tag is accepted

## ADDED Requirements

### Requirement: The integration gate typechecks thegn-host for macOS and Windows

`just check-host-cross` SHALL typecheck every `thegn-host` target for
`aarch64-apple-darwin` and `x86_64-pc-windows-gnu`. It SHALL fail when it
cannot check one of them, unless the caller names that target in
`THEGN_CROSS_COVERED_ELSEWHERE`.

#### Scenario: A platform arm does not compile

- **WHEN** a `cfg(windows)` or `cfg(target_os = "macos")` arm of `thegn-host`
  has a type error
- **THEN** `release-gate` fails, or names the target as covered elsewhere

#### Scenario: A cross toolchain is missing

- **WHEN** the gate host cannot check one of the targets and the caller has not
  named it as covered elsewhere
- **THEN** `release-gate` fails naming the target
