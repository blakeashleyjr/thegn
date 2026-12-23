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
`THEGN_CROSS_COVERED_ELSEWHERE`. The Darwin check SHALL name
`--target aarch64-apple-darwin` explicitly.

A caller that names a target as covered elsewhere SHALL only do so when a job
in the same required workflow run, on the same commit and on the same triggers
as the caller, successfully runs that target's host check. A covering job that
is skipped, opt-in or allowed to fail does not count. `just check-cross-gate`,
which the full `just ci` gate runs, SHALL run `check-cross` with
`THEGN_CROSS_STRICT=1`, which fails when the Darwin leg checked only leaf
crates and the caller did not name Darwin as covered elsewhere, and then
`check-host-cross`.

#### Scenario: A platform arm does not compile

- **WHEN** a `cfg(windows)` or `cfg(target_os = "macos")` arm of `thegn-host`
  has a type error
- **THEN** `release-gate` fails, or names the target as covered elsewhere

#### Scenario: Darwin is covered by a separate CI job

- **WHEN** the Linux cross job names `aarch64-apple-darwin` as covered elsewhere
- **THEN** a routine macOS job on the same triggers has typechecked
  `thegn-host` for that target on the same commit, and the workflow fails if it
  did not run or did not pass

#### Scenario: The full gate has only partial cross coverage

- **WHEN** `just ci` runs on a host with no mingw cc, or on Linux with no Darwin
  host coverage named
- **THEN** `check-cross-gate` fails instead of passing on the leaf crates

#### Scenario: A cross toolchain is missing

- **WHEN** the gate host cannot check one of the targets and the caller has not
  named it as covered elsewhere
- **THEN** `release-gate` fails naming the target
