# Architecture Gates

## ADDED Requirements

### Requirement: Shared client crates are portable and gated

The crates shared between the TUI and the graphical client (`thegn-proto`,
`thegn-ui-core`, `thegn-term`, `thegn-client`) SHALL compile for
`wasm32-unknown-unknown` and MUST NOT depend on a database, a native parser
grammar, process spawning, or — outside the client's native transport — an
async runtime. `thegn-proto`, `thegn-term` and `thegn-client` SHALL also
compile for `aarch64-linux-android` (`just check-android`, joined to
`check-cross`, skipping loudly without the target), and their normal dependency
graph, through every target table, MUST NOT reach `thegn-core`, `thegn-svc` or
`thegn-host`. A boundary test SHALL enforce the forbidden dependency list and
the Android graph exclusion, and cross-compile checks SHALL run in the
cross-target gate. Code moved into
`thegn-proto` or `thegn-ui-core` MUST stay under the 95% line-coverage gate.

#### Scenario: A shared crate gains a non-portable dependency

- **WHEN** a change adds `rusqlite`, a tree-sitter grammar, `tokio` or a
  process-supervision crate to `thegn-proto` or `thegn-ui-core`
- **THEN** the crate-boundary test fails

#### Scenario: Moved code keeps its coverage gate

- **WHEN** a module moves from `thegn-core` into a shared crate
- **THEN** the coverage gate covers the destination crate in the same change

### Requirement: Graphical substrates are confined to the client workspace

GPU, windowing and text-shaping crates SHALL be dependencies only of the crates
in the separate graphical-client workspace. `thegn-core`, `thegn-svc`,
`thegn-host` and the shared client crates MUST NOT depend on them, and the
graphical client MUST NOT be a dependency of `thegn-host`. Dependency versions
shared by both workspaces SHALL be asserted equal by a test.

#### Scenario: The shell gains a GPU dependency

- **WHEN** a change adds a GPU or windowing crate to `thegn-host` or a shared
  crate
- **THEN** the crate-boundary test fails

#### Scenario: The lock files drift

- **WHEN** the two workspaces resolve a shared dependency to different versions
- **THEN** the version-agreement test fails

### Requirement: The GUI aggregate gate covers its supported build targets

The GUI workspace SHALL have an aggregate `gui-ci` gate, separate from the root
`just ci` gate. On Linux, `gui-ci` SHALL run GUI clippy, tests, golden checks,
and offscreen GPU tests on lavapipe. GPU tests MUST require an adapter and
compare GPU output with the CPU renderer. The gate SHALL type-check the wasm
target without running the wasm size budget, check GUI dependency policy, and
compile the GUI workspace for `x86_64-pc-windows-msvc`.

#### Scenario: Lavapipe is unavailable

- **WHEN** the GUI GPU tests run without a usable Vulkan adapter
- **THEN** the required-adapter contract makes the gate fail instead of skip

#### Scenario: The GUI gate runs on Linux

- **WHEN** `just gui-ci` runs on the Linux VM
- **THEN** it executes the GUI test, golden, GPU, wasm type-check, dependency,
  and Windows MSVC compile gates
- **AND** it does not include the wasm size budget

### Requirement: Un-routed actions are pinned and shrink-only

Every action in the action registry SHALL declare a route — handled locally by
the frontend, applied as a session operation, invoked as a catalog capability,
or host-only. Actions still dispatched inline in the compositor loop and
actions marked host-only SHALL each be listed in a shrink-only allowlist, so a
new action cannot be added without a route another frontend can use.

#### Scenario: A new action is added without a route

- **WHEN** a change adds an action dispatched only by an inline arm in the
  compositor loop
- **THEN** the ratchet fails and points at the routing table
