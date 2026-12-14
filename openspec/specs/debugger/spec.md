# debugger Specification

## Purpose

Launch-only debugging via the managed-tool resolver (BugStalker `bs`), exposed through core debug support and `thegn debug`. The host owns a typed launch adapter seam; DAP, plugin providers, and debugger UI remain unsupported.

## Requirements

### Requirement: Debugger support is launch-only and host-owned

The core SHALL expose a typed `DebugAdapter` seam for the implemented
BugStalker launch and attach operations. The CLI SHALL list adapter IDs and
accept an explicit `--adapter` selector on `path`, `run`, and `attach`. The
fixed supported list SHALL contain only `bugstalker`, which SHALL be selected
when the selector is omitted. `dap` SHALL remain reserved, and reserved or
unknown IDs SHALL be refused before executable resolution or installation.
There SHALL be no adapter-selection config key or debugger-specific feature
flag. The existing `[managed_tools.bugstalker].path` setting SHALL select only
the executable. The seam SHALL NOT claim ownership of breakpoints, stepping,
stack frames, scopes, variables, evaluation, or debugger session lifecycle.
Unsupported optional operations MUST fail locally with a stable typed
unsupported error. The plugin `DebugAdapter` contribution and DAP kind SHALL
remain reserved and MUST NOT negotiate or report as supported providers.

#### Scenario: JSON doctor reports implemented operations truthfully

- **WHEN** a user runs `thegn doctor --json` and it probes BugStalker
- **THEN** it reports launch and attach capability only, with advanced debugger
  operations false or absent

#### Scenario: Text doctor reports availability and notes

- **WHEN** a user runs text-mode `thegn doctor`
- **THEN** it reports BugStalker's availability and resolution notes, without
  claiming that launch or attach capabilities are shown in text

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
create a separate remote debugger placement or transport. For `path`, `run`,
and `attach`, executable resolution SHALL retain the managed-tool precedence
of `[managed_tools.bugstalker].path`, `PATH`, then the managed pin. The pin
SHALL remain BugStalker `0.4.6` until separately reviewed.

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
version. `thegn debug setup` MUST install or verify the managed copy directly,
independent of the override and PATH. `thegn debug path` MUST report the
resolved binary and tier using the shared override → PATH → managed order.

#### Scenario: setup reuses a verified managed pin

- **WHEN** `thegn debug setup` runs on a supported platform and a verified
  managed BugStalker copy already exists
- **THEN** the existing copy is reused and its version marker remains recorded

#### Scenario: fresh setup cannot fetch the registry package in contained mode

- **WHEN** `thegn debug setup` needs a fresh BugStalker install
- **THEN** the contained offline Cargo installer cannot fetch the package from
  crates.io because no registry cache is seeded, and setup reports the failure

`thegn debug setup` has no `--unsafe-host-install` option. A user who needs a
fresh install SHALL install `bs` separately and use the PATH resolution tier.

`setup` SHALL take no config and SHALL perform this managed install/verification
even when an override or PATH `bs` exists. `path` SHALL print the resolved
override/PATH/managed path and tier even on unsupported platforms.

#### Scenario: PATH bs is used for path inspection and sessions

- **WHEN** a `bs` is already on the project PATH and the user runs `path`,
  `run`, or `attach`
- **THEN** resolution selects the PATH tier and no `cargo install` runs

### Requirement: The debugger is gated to its supported platform

Because BugStalker supports only Linux on x86-64, `setup`, `run`, and `attach`
SHALL refuse there with a clear message, rather than attempting an install or
launch that cannot work. `path` SHALL still resolve and print the selected
path and tier, print the platform note, and return success. The platform gate
MUST be a pure predicate over `(os, arch)`. The debugger CLI has no
debugger-specific feature flag.

#### Scenario: Unsupported platform blocks setup and sessions

- **WHEN** `setup`, `run`, or `attach` runs on a non-Linux or non-x86-64 host
- **THEN** thegn reports that BugStalker is unsupported on this platform and
  does not attempt an install or launch

#### Scenario: Unsupported platform still permits path inspection

- **WHEN** `path` runs on a non-Linux or non-x86-64 host
- **THEN** it prints the resolved path and tier with the platform note and
  exits successfully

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
- **THEN** it exec-replaces into `bs <program> -- <args>` using the resolved
  `bs`, so BugStalker passes every argument to the debugee rather than parsing
  an option-looking one as its own flag

#### Scenario: An option-looking program is refused

- **WHEN** `thegn debug run` names a program that starts with `-`
- **THEN** it refuses before resolving or installing BugStalker and suggests
  the `./`-prefixed spelling of the same file

#### Scenario: Attach to a running process

- **WHEN** `thegn debug attach <pid>` runs on a supported platform
- **THEN** it exec-replaces into `bs` attaching to `<pid>` using the resolved `bs`

#### Scenario: A non-positive pid is refused

- **WHEN** `thegn debug attach` is given `0`, a negative pid, or a pid above
  the 32-bit range
- **THEN** it refuses before resolving or installing BugStalker

#### Scenario: Override arguments reach the debugger

- **WHEN** `[managed_tools.bugstalker]` sets both `path` and `args` and the user
  runs `thegn debug run` or `thegn debug attach`
- **THEN** the session argv is the override `path`, then the override `args`,
  then the program and its arguments (or the attach flags); the PATH and
  managed tiers add no extra arguments

#### Scenario: A session inherits its pane's placement

- **WHEN** a debug session is started inside a pane bound to a remote-placed or
  sandboxed worktree
- **THEN** `bs` runs within that pane's sandbox/placement without the debug verb
  performing any additional sandbox or remote wrapping

### Requirement: Doctor reports the supported debugger truthfully

`thegn doctor` SHALL report the built-in BugStalker tool's resolution tier,
resolved path when present, installed-versus-pinned state, and Linux x86-64
platform restriction. The probe MUST be detection-only and MUST NOT launch or
attach a debugger. An override that does not resolve to a regular file MUST be
reported unavailable, not ready. This detection-only core probe checks
portable file presence; the host enforces OS execution policy when launching.
Text mode reports availability and notes; launch and attach capabilities are
present in `doctor --json`.

#### Scenario: Unsupported host explains the gate

- **WHEN** doctor runs outside Linux x86-64
- **THEN** its debugger result identifies the platform restriction rather than
  implying that setup can make the debugger runnable

#### Scenario: Managed version is inspected safely

- **WHEN** doctor evaluates an installed BugStalker binary
- **THEN** it reports its resolution and pin status without starting a debug
  session
