# Debugger Extensibility

## ADDED Requirements

### Requirement: Debugger support is launch-only and explicitly selected

Thegn SHALL expose the host-owned `DebugAdapter` seam for BugStalker launch
and attach planning. The seam SHALL NOT own breakpoints, stepping, stack
frames, scopes, variables, evaluation, or debugger session lifecycle. The CLI
SHALL list debugger IDs and accept `--adapter <id>` on `path`, `run`, and
`attach`. The fixed supported list SHALL contain only `bugstalker`; omission
selects it by default, and explicit selection preserves that behavior. Reserved
or unknown IDs SHALL fail before executable resolution or installation. No
adapter-selection config key or debugger-specific feature flag SHALL be added.

#### Scenario: Default and explicit selection choose BugStalker

- **WHEN** a user runs `path`, `run`, or `attach` without `--adapter`, or with
  `--adapter bugstalker`
- **THEN** the CLI selects the built-in BugStalker adapter

#### Scenario: Reserved and unknown IDs are refused early

- **WHEN** a user supplies `--adapter dap` or an unknown ID
- **THEN** the CLI returns a clear refusal before resolving a binary or
  installing the managed tool

### Requirement: Debugger resolution and availability are truthful

`path`, `run`, and `attach` SHALL resolve the executable in the order
`[managed_tools.bugstalker].path` → `PATH` → managed BugStalker pin. `setup`
SHALL take no config and reuse a verified managed copy regardless of an
override or PATH executable. A fresh registry-backed install SHALL be documented
as unavailable in contained mode because its private Cargo cache is unseeded;
`debug setup` has no unsafe host install option, so users install `bs` separately
and resolve it from PATH. The debugger SHALL be built without a
debugger-specific feature flag. BugStalker sessions SHALL be supported only
on Linux x86-64: `setup`, `run`, and `attach` refuse elsewhere, while `path`
prints the selected path and tier with a platform note and succeeds.

Doctor SHALL probe without launching or attaching. It SHALL report a missing
or non-file override as unavailable. The portable core probe checks file
presence; the host enforces OS execution policy when launching. Text mode
reports availability and notes; `doctor --json` also reports launch and attach
capabilities, with advanced operations false or absent.

#### Scenario: Missing override is not ready

- **WHEN** the configured BugStalker override does not resolve to a regular
  file
- **THEN** doctor reports the adapter as unavailable without executing it

#### Scenario: Unsupported host preserves path inspection

- **WHEN** `path` runs outside Linux x86-64
- **THEN** it prints the resolved path and tier with the platform note and
  exits successfully

## Deferred follow-ups

DAP transport, plugin debugger-provider activation, debugger UI, advanced
debugger actions, and public control/API capabilities remain deferred. Each
requires a separately reviewed trust, lifecycle, transport, and conformance
design before its support claim changes.
