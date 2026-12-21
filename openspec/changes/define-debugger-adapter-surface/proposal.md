# Decide the debugger adapter and DAP boundary

Linear: THE-102 (Active, Plugin UI Platform)

## Why

thegn's supported debugger is a bounded BugStalker CLI handoff on Linux x86-64.
There is no generic adapter registry, DAP client/server, provider lifecycle, or
debugger UI contribution. Adding any one of those changes trusted process
execution and UI ownership and therefore requires an explicit architecture
decision before implementation.

## What Changes

- Record the decision to support a host-owned, launch-only core seam with
  BugStalker as its only selected adapter.
- Keep plugin debugger providers and DAP transport deferred, and keep the
  System → Debug entry as a placeholder.
- Record trust, executable resolution, platform, sandbox inheritance, remote
  placement, and transport ownership so launch-only support is not mistaken for
  general debugger or DAP support.
- Align the debugger specification and help with the implemented CLI and
  doctor behavior.

## Impact

- Specs: debugger support boundary and this decision record.
- Project: Plugin UI Platform.
- Existing `debug setup|path|run|attach` remains the only debugger surface.
- Origin: implementation deliberately separated from THE-26's completed audit.
