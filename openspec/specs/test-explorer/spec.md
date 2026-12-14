# Test Explorer

## Purpose

thegn discovers and runs a worktree's tests through a general task/result
substrate and surfaces them as an IDE-style explorer: a lazily-discovered target
tree, run-selected/all/failed actions, jumpable failure locations, and per-worktree
rollups. Discovery is cheap and cached, runs never happen automatically, and every
run is resource-capped.

## Requirements

### Requirement: Discovery is lazy and cached

Worktree switches SHALL perform only cheap manifest sniffing; expensive test-target discovery runs only when the Tests panel opens or the user refreshes, and results are cached per worktree.

#### Scenario: Switch stays cheap

- **WHEN** the user switches to a worktree
- **THEN** only cheap manifest sniffing runs; full target discovery does not run
  until the panel opens or the user refreshes

### Requirement: Multi-ecosystem ingestion with jumpable failures

Test results SHALL be ingested via text, JSON, and report (JUnit XML / TRX) parsers across the supported ecosystems (cargo/nextest, go, pytest, jest/vitest, and others) with a nix-flake-check fallback, and failures MUST expose a jumpable `file:line` location.

Report files SHALL be read and parsed by the test-run worker before its outcome
is delivered to the host event loop. A report glob SHALL be relative to the
worktree, and matching files whose canonical paths escape the worktree SHALL
be ignored. RSpec JSON parsing SHALL recover when preceding output contains
braces, and Dart test result IDs SHALL include the suite path when available.

#### Scenario: Failure is jumpable

- **WHEN** a test fails and its output yields a file and line
- **THEN** the failure can be opened at that `file:line` in the editor

#### Scenario: Report ingestion does not block the event loop

- **WHEN** a test task produces report files
- **THEN** the worker reads and parses those files before delivering its outcome

#### Scenario: Report globs remain inside the worktree

- **WHEN** a report glob is absolute, contains a parent-directory component,
  or matches a symlink whose canonical target is outside the worktree
- **THEN** no report outside the worktree is read

#### Scenario: RSpec recovers its JSON document from captured output

- **WHEN** captured output has text before the RSpec JSON document or diagnostics after it
- **THEN** the RSpec document with an `examples` array is parsed

#### Scenario: Dart result IDs include suite paths

- **WHEN** Dart reports same-named tests from different suites
- **THEN** each suite retains a unique result ID and merged results retain each outcome

### Requirement: Tests never auto-run and are resource-capped

Test runs SHALL be explicit (run selected / all / failed); a file change MUST only mark results stale, never trigger a run; and each discovery/run child MUST be wrapped in a CPU/memory cap with single-flight per-worktree cancellation of a superseded run.

#### Scenario: File change marks stale, does not run

- **WHEN** a file in the worktree changes
- **THEN** cached results are marked stale and no test run is started

#### Scenario: Superseding run cancels the prior

- **WHEN** a new run starts for a worktree while one is in flight
- **THEN** the prior run's process group is killed and the new run proceeds

### Requirement: Latest results persist for rollups

The latest per-target results and rollups SHALL persist per worktree so sidebar/statusbar status survives tab switches and restarts; full historical runs are not persisted.

#### Scenario: Rollup survives restart

- **WHEN** the host restarts after a test run
- **THEN** the worktree's latest pass/fail rollup is restored without re-running
