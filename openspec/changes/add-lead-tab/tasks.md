# Tasks

## 1. Lead tab

- [x] 1.1 Parse and clamp `[lead]` (stable disables it).
- [x] 1.2 Reserved `lead` terminal rendered at the top of the sidebar.
- [x] 1.3 Fail-closed bwrap launch masking daemon socket and run dirs.
- [x] 1.4 Scoped loopback MCP listener with a minted pairing token.
- [x] 1.5 Seed the Lead skill into the notes dir idempotently.
- [x] 1.6 Unit tests for the new core logic (95% gate)

## 2. Live verification

- [ ] 2.1 Launch the Lead through the native host proxy and netbridge with bwrap on a real machine; confirm masks, destination refusal, scoped control access and the tool surface
- [x] 2.2 Mask the separate dev instance state and home from the Lead
