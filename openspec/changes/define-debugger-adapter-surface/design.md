# Design — debugger adapter and DAP surface

## Decision (owner, 2026-12-11)

Adopt a **host-owned, launch-only debugger seam**. Keep the existing distinct
core `DebugAdapter` trait because debugger launch and attach semantics are not
the same contract as `ProgramAdapter`. The built-in BugStalker adapter is the
only supported selection and the default. Keep the plugin `DebugAdapter` contribution
as reserved wire vocabulary; it does not negotiate as supported. Expose a
fixed adapter-ID list and an explicit CLI selector for the implemented
adapter. This is the bounded selection contract accepted by THE-102; it is not
a registry, and it adds no adapter executable templates or adapter-selection
config key. `bugstalker` is the default and only supported ID. `dap` remains a
reserved ID and unknown IDs are refused before resolution or installation.
There is no debugger feature flag: the local CLI seam is compiled with the
normal host/core build. Do not add DAP transport or debugger UI in this
decision.

The seam owns planning a foreground launch or attach command. It does not own
breakpoints, stepping, stack frames, scopes, variables, evaluation, or session
lifecycle. In `DebugAdapterCaps`, `launch` and `attach` describe the implemented
operations; `breakpoints`, `stepping`, and `variables` remain false. There is
no advertised capability for stack frames or evaluation. Optional operations
must fail locally with `DebugAdapterError::Unsupported` until an implementation
and runtime path exist.

## Shape comparison

| Shape                                                                      | Decision                                                                                   | Reason                                                                                                                                                                                                                                |
| -------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Native closed adapters                                                     | Adopt the narrow host seam with a fixed one-entry supported list and explicit CLI selector | It preserves a typed operation boundary without granting config or plugin code command execution. The selector accepts only the built-in `bugstalker` ID.                                                                             |
| Runtime plugin provider                                                    | Defer                                                                                      | The plugin runtime has no debugger lifecycle, process authority contract, or host-rendered debugger surface. `DebugAdapter` in the plugin wire remains reserved and rejected during negotiation.                                      |
| Host-owned DAP client with provider-neutral launch/transport configuration | Defer                                                                                      | A DAP client would add protocol state, transport ownership, credentials/ports, cancellation, reconnection, payload bounds, and UI/lifecycle responsibilities. This issue does not adopt those operations or make a DAP support claim. |

BugStalker remains the default and only implementation. It is also the
compatibility fallback because there is no alternate supported adapter. The
existing `BS_PIN` is `0.4.6`; keep that pin for compatibility in this slice.
Treat it as stale pending a separately reviewed version update with package
provenance, platform, and behavior verification. Do not imply that the pin is
the newest release.

## Trust, placement, and custody

- Debugger operations are local CLI operations. They are not control API,
  plugin, or remote-client capabilities, and no debugger operation is added to
  the public capability catalog.
- BugStalker runs with the operating-system authority of the invoking CLI.
  Its executable is resolved by the existing managed-tool order:
  `[managed_tools.bugstalker].path`, `PATH`, then the version-pinned managed
  copy.
  Overrides and PATH entries are user-trusted executable choices; thegn does
  not sandbox an executable selected by either source.
- Running `thegn debug run|attach` inside a thegn pane inherits that pane's
  sandbox and remote placement through the ordinary process environment. The
  debug command does not provision or transfer a debugger to a remote host.
  Running the command outside such a pane uses the invoking process's ordinary
  host context; no extra sandbox or remote guarantee applies.
- No DAP transport exists, so thegn owns no debug transport credentials,
  listening ports, tunnels, or remote adapter process. BugStalker and the
  debuggee use only the access available in their inherited process context.

## Observable contract

The CLI exposes `adapters`, `setup`, `path`, `run`, and `attach`. The list
reports `bugstalker` as supported/default and `dap` as reserved. `path`, `run`,
and `attach` accept `--adapter <id>`; omission selects `bugstalker`, explicit
`bugstalker` selects the same adapter, and reserved or unknown IDs fail before
tool resolution or installation. No config key selects an adapter. The
existing `[managed_tools.bugstalker].path` override selects the executable
path only.

The debugger CLI is available on all builds, with no debugger-specific feature
flag. BugStalker itself supports Linux x86-64 only. `setup` takes no config and
installs or verifies the managed copy on supported hosts, regardless of a path
override or `bs` on `PATH`; it refuses on unsupported hosts. `path` resolves
the override → PATH → managed tiers, prints the chosen path and tier, adds the
platform note on unsupported hosts, and returns success. `run` and `attach`
use the same resolution order and refuse unsupported hosts before resolving or
installing. They exec-replace the CLI process so the debugger owns the
terminal. Doctor probes availability and resolution without starting the
debugger; text output shows state and notes, while `doctor --json` also exposes
launch/attach capabilities. An unresolved or unusable override is unavailable.
The reserved DAP kind and plugin contribution do not negotiate as supported.

The System → Debug entry remains a reserved placeholder. No debugger UI,
breakpoint/action rendering, or DAP session state is implemented. Any future
change that adds another adapter, a DAP client, plugin participation, or
debugger views requires its own trust/lifecycle design and conformance coverage
before its support claim changes.
