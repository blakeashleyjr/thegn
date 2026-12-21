# Tasks — debugger adapter and DAP surface (THE-102)

## Decision and claim alignment

- [x] Inventory current debugger code, CLI, doctor, docs, plugin negotiation,
      and capability catalog.
- [x] Compare a closed native adapter seam, runtime plugin provider, and
      host-owned DAP client with provider-neutral launch/transport config.
- [x] Decide supported operations, trust, placement, executable custody,
      transport ownership, adapter vocabulary, and BugStalker pin policy.
- [x] Align the debugger spec and user help with the implemented launch-only
      surface.
- [x] Expose a fixed adapter-ID list and early-refusing CLI selector, with
      BugStalker as the default.
- [x] Report missing or unusable BugStalker overrides as unavailable and cover
      selector and probe behavior with unit tests.

## Deferred follow-ups

Adapter-selection configuration, a multi-provider registry, DAP transport,
plugin adapter activation, debugger UI, and debugger capabilities on public
control/API surfaces or the capability catalog remain deferred. Each requires
separate scope and its own trust, lifecycle, and conformance design.

## Validation

- [x] Review the changed docs and support claims against current source.
- [ ] Run strict OpenSpec and applicable full gates in the central validation
      environment; this lane cannot build or test.
