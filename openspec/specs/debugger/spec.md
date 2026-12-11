# debugger Specification

## Purpose

Launch-only debugging via the managed-tool resolver (BugStalker `bs`), exposed through core debug support and `thegn debug`. The host owns a typed launch adapter seam; DAP, plugin providers, and debugger UI remain unsupported.

## Requirements

### Requirement: Debugger support is launch-only and host-owned

The core SHALL expose a typed `DebugAdapter` seam for the implemented
BugStalker launch and attach operations. The host SHALL select BugStalker as the
only adapter. The seam SHALL NOT claim ownership of breakpoints, stepping,
stack frames, scopes, variables, evaluation, or debugger session lifecycle.
Unsupported optional operations MUST fail locally with a stable typed
unsupported error. The plugin `DebugAdapter` contribution and DAP kind SHALL
remain reserved and MUST NOT negotiate or report as supported providers.

#### Scenario: Implemented operations are reported truthfully

- **WHEN** doctor probes BugStalker
- **THEN** it reports launch and attach capability only, with advanced debugger
  operations false or absent

#### Scenario: Reserved DAP vocabulary is requested

- **WHEN** a plugin requests the `DebugAdapter` contribution
- **THEN** plugin negotiation rejects it as reserved before adapter activation

#### Scenario: Optional operation is not implemented

- **WHEN** a caller requests an operation absent from an adapter
- **THEN** the adapter returns a typed unsupported error without starting a
  process or claiming success

### Requirement: Debugger execution inherits the invoking process context

BugStalker SHALL run as a local CLI child replacement with the authority and
process context of the invoking command. When invoked inside a thegn pane, it
inherits that pane's sandbox and remote placement. The debug command SHALL NOT
create a separate remote debugger placement or transport. Executable resolution
SHALL retain the managed-tool precedence of user override, `PATH`, then the
managed pin. The pin SHALL remain BugStalker `0.4.6` until separately reviewed.

#### Scenario: Debugging from a pane

- **WHEN** a user runs a debug command inside a sandboxed or remote-placed
  pane
- **THEN** BugStalker runs in the process context already established by that
  pane

#### Scenario: No DAP transport is present

- **WHEN** the current launch-only debugger runs
- **THEN** thegn opens no debug port or tunnel and owns no debugger transport
  credentials

### Requirement: BugStalker is a pinned managed tool

thegn SHALL describe the BugStalker debugger (`bs`) as a `managed-tools` spec
sourced from crates.io (`cargo install bugstalker`, binary `bs`) at a pinned
version, resolved by the shared three-tier order (user override → PATH → managed
`cargo install`). `thegn debug setup` MUST ensure `bs` is installed through the
resolver, and `thegn debug path` MUST report the resolved binary and tier.

#### Scenario: setup installs the pinned bs

- **WHEN** `thegn debug setup` runs on a supported platform and `bs` is neither
  overridden nor on PATH nor already installed at the pin
- **THEN** `bs` is installed via `cargo install bugstalker --version <pin>` into
  the managed location and the version marker is recorded

#### Scenario: bs on PATH is used as-is

- **WHEN** a `bs` is already on the project PATH
- **THEN** resolution selects the PATH tier and no `cargo install` runs

### Requirement: The debugger is gated to its supported platform

Because BugStalker supports only Linux on x86-64, thegn SHALL refuse to
install or launch it elsewhere with a clear message, rather than attempting an
install that cannot work. The platform gate MUST be a pure predicate over
`(os, arch)`.

#### Scenario: Unsupported platform is refused

- **WHEN** a debug verb runs on a non-Linux or non-x86-64 host
- **THEN** thegn reports that BugStalker is unsupported on this platform and
  does not attempt an install or launch

#### Scenario: Supported platform proceeds

- **WHEN** a debug verb runs on Linux x86-64
- **THEN** the platform gate passes and the verb proceeds

### Requirement: A debug session launches a debugger for a program or pid

thegn SHALL start a BugStalker session by launching `bs` for a target
program (with optional arguments) or attaching to a pid, building the session
argv purely from the resolved binary and the target. The session MUST run in the
foreground terminal (exec-replacing the `thegn debug` process) so that, when run
inside a thegn pane, it inherits that pane's sandbox and remote placement with
no extra wiring.

#### Scenario: Launch a program under the debugger

- **WHEN** `thegn debug run <program> -- <args>` runs on a supported platform
- **THEN** it exec-replaces into `bs <program> <args>` using the resolved `bs`

#### Scenario: Attach to a running process

- **WHEN** `thegn debug attach <pid>` runs on a supported platform
- **THEN** it exec-replaces into `bs` attaching to `<pid>` using the resolved `bs`

#### Scenario: A session inherits its pane's placement

- **WHEN** a debug session is started inside a pane bound to a remote-placed or
  sandboxed worktree
- **THEN** `bs` runs within that pane's sandbox/placement without the debug verb
  performing any additional sandbox or remote wrapping

### Requirement: Doctor reports the supported debugger truthfully

`thegn doctor` SHALL report the built-in BugStalker tool's resolution tier,
resolved path when present, installed-versus-pinned state, and Linux x86-64
platform restriction. The probe MUST be detection-only and MUST NOT launch or
attach a debugger.

#### Scenario: Unsupported host explains the gate

- **WHEN** doctor runs outside Linux x86-64
- **THEN** its debugger result identifies the platform restriction rather than
  implying that setup can make the debugger runnable

#### Scenario: Managed version is inspected safely

- **WHEN** doctor evaluates an installed BugStalker binary
- **THEN** it reports its resolution and pin status without starting a debug
  session
