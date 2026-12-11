# Design — debugger adapter and DAP surface

## Decision (owner, 2026-12-11)

Adopt a **host-owned, launch-only debugger seam**. Keep the existing distinct
core `DebugAdapter` trait because debugger launch and attach semantics are not
the same contract as `ProgramAdapter`. The host currently selects the built-in
BugStalker adapter unconditionally. Keep the plugin `DebugAdapter` contribution
as reserved wire vocabulary; it does not negotiate as supported. Do not add a
general adapter registry, user-selectable executables, DAP transport, or
debugger UI in this decision.

The seam owns planning a foreground launch or attach command. It does not own
breakpoints, stepping, stack frames, scopes, variables, evaluation, or session
lifecycle. In `DebugAdapterCaps`, `launch` and `attach` describe the implemented
operations; `breakpoints`, `stepping`, and `variables` remain false. There is
no advertised capability for stack frames or evaluation. Optional operations
must fail locally with `DebugAdapterError::Unsupported` until an implementation
and runtime path exist.

## Shape comparison

| Shape | Decision | Reason |
| --- | --- | --- |
| Native closed adapters | Adopt only the narrow host seam, with BugStalker as its sole selected adapter | It preserves a typed operation boundary and allows a future in-process adapter without granting config or plugin code command execution. No registry or selection contract is exposed today. |
| Runtime plugin provider | Defer | The plugin runtime has no debugger lifecycle, process authority contract, or host-rendered debugger surface. `DebugAdapter` in the plugin wire remains reserved and rejected during negotiation. |
| Host-owned DAP client with provider-neutral launch/transport configuration | Defer | A DAP client would add protocol state, transport ownership, credentials/ports, cancellation, reconnection, payload bounds, and UI/lifecycle responsibilities. This issue does not adopt those operations or make a DAP support claim. |

BugStalker remains the default and only implementation. It is also the
compatibility fallback because there is no alternate adapter selection. The
existing `BS_PIN` is `0.4.6`; keep that pin for compatibility in this slice.
Treat it as stale pending a separately reviewed version update with package
provenance, platform, and behavior verification. Do not imply that the pin is
the newest release.

## Trust, placement, and custody

- Debugger operations are local CLI operations. They are not control API,
  plugin, or remote-client capabilities, and no debugger operation is added to
  the public capability catalog.
- BugStalker runs with the operating-system authority of the invoking CLI.
  Its executable is resolved by the existing managed-tool order: explicit
  `[managed_tools]` override, `PATH`, then the version-pinned managed copy.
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

The CLI exposes `setup`, `path`, `run`, and `attach` for BugStalker. `run` and
`attach` exec-replace the CLI process so the debugger owns the terminal.
Platform support is Linux x86-64 only; setup and launch refuse elsewhere.
Doctor probes BugStalker resolution and platform availability without starting
it. The reserved DAP kind and plugin contribution are not selectable, not
reported as configured providers, and do not imply support.

The System → Debug entry remains a reserved placeholder. No debugger UI,
breakpoint/action rendering, or DAP session state is implemented. Any future
change that adds adapter selection, a DAP client, plugin participation, or
debugger views requires its own trust/lifecycle design and conformance coverage
before its support claim changes.
