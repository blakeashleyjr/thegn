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

### Requirement: Discovery reports unusable remote scans

An unsuccessful remote source scan with no usable test nodes SHALL surface an
error to the user; a successful scan with no matches SHALL produce an empty
tree without an error.

#### Scenario: Remote source scan cannot run

- **WHEN** remote test discovery cannot enter the worktree or start its scanner
- **AND** the scan produces no usable nodes
- **THEN** discovery reports an error instead of presenting an empty tree

#### Scenario: Remote source scan finds no tests

- **WHEN** a remote source scan runs successfully and finds no matches
- **THEN** discovery produces an empty tree without an error

### Requirement: Multi-ecosystem ingestion with jumpable failures

Test results SHALL be ingested via text, JSON, and report (JUnit XML / TRX) parsers across the supported ecosystems (cargo/nextest, go, pytest, jest/vitest, and others) with a nix-flake-check fallback, and failures MUST expose a jumpable `file:line` location.

#### Scenario: Failure is jumpable

- **WHEN** a test fails and its output yields a file and line
- **THEN** the failure can be opened at that `file:line` in the editor

#### Scenario: Just test recipes take precedence over runner fallback

- **WHEN** a justfile has a column-zero `test` recipe with parameters or an optional `@`
- **THEN** test selection uses `just test` instead of the ecosystem fallback
- **AND** a `test := "value"` assignment does not count as a recipe

#### Scenario: Cargo aliases come from Cargo configuration

- **WHEN** a workspace has aliases in `.cargo/config` or `.cargo/config.toml`
- **THEN** only valid alias names from the Cargo configuration are offered as jobs
- **AND** `.cargo/config` takes precedence when both files exist

### Requirement: Tests never auto-run and are resource-capped

Test runs SHALL be explicit (run selected / all / failed); a file change MUST only mark results stale, never trigger a run; and each discovery/run child MUST be wrapped in a CPU/memory cap with single-flight per-worktree cancellation of a superseded run.

#### Scenario: File change marks stale, does not run

- **WHEN** a file in the worktree changes
- **THEN** cached results are marked stale and no test run is started

#### Scenario: Superseding run cancels the prior

- **WHEN** a new run starts for a worktree while one is in flight
- **THEN** the prior run's process group is killed and the new run proceeds

#### Scenario: An older generation cannot supersede a newer run

- **WHEN** an older generation reaches the slot registry after a newer run
- **THEN** the older run is cancelled and the newer run remains registered

#### Scenario: Old report files do not become current test results

- **WHEN** a test run fails before writing a report file
- **THEN** report files modified before that run are ignored and its failure remains visible

#### Scenario: Compiler diagnostics include supported output formats

- **WHEN** task output contains rustc's header and arrow location, a Go compiler location,
  or a GCC/clang location
- **THEN** the host extracts the file, line, severity, message, and rustc code when present

#### Scenario: Finished job output preserves the actual combined tail

- **WHEN** a job exceeds its capture limit while writing to stdout and stderr
- **THEN** its displayed head and tail follow the streams' arrival order without repeating captured bytes
- **AND** stderr cannot evict or corrupt structured test records captured from stdout

### Requirement: Latest results persist for rollups

The latest per-target results and rollups SHALL persist per worktree so sidebar/statusbar status survives tab switches and restarts; full historical runs are not persisted.

#### Scenario: Rollup survives restart

- **WHEN** the host restarts after a test run
- **THEN** the worktree's latest pass/fail rollup is restored without re-running

### Requirement: Go reruns select exact test paths

Go test reruns SHALL escape and anchor each slash-separated test and subtest
component so a selected or failed test rerun excludes similarly named siblings.
Package and file-fallback runs SHALL retain the existing group substring filter.

#### Scenario: Rerun one Go subtest

- **WHEN** the user reruns `TestFoo/case[1]`
- **THEN** the Go `-run` filter matches `TestFoo` and the exact `case[1]`
  subtest, excluding `TestFooBar` and `case[10]`

#### Scenario: Rerun failed Go subtests

- **WHEN** multiple failed Go subtest IDs are rerun
- **THEN** the filter combines the escaped, anchored paths as alternatives
  while preserving Go's slash-separated test hierarchy

#### Scenario: Run a Go package group

- **WHEN** the user runs a selected Go package group named `TestFoo`
- **THEN** the existing group substring filter continues to match `TestFooBar`
