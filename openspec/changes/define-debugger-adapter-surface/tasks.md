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

## Explicitly deferred

- [ ] Add selectable adapter configuration or a multi-provider registry.
- [ ] Add DAP transport, plugin adapter activation, or debugger UI.
- [ ] Add debugger capabilities to public control/API surfaces or the capability
      catalog.

## Validation

- [x] Review the changed docs and support claims against current source.
- [ ] Run strict OpenSpec and applicable full gates in the central validation
      environment; this lane cannot build or test.
