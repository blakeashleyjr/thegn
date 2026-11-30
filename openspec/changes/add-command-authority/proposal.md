# Route MCP run_command and start_service through one command authority

## Why

THE-2336: the agent-facing `run_command` and `start_service` tools and the stock harness shell must share
admission, lifetime, cost and receipt semantics (RFC `agent-execution`, "Routing agents through MCP and the
native shell"). Without one authority the two doors drift.

## What Changes

- Slice 1 (this change): a pure `thegn_core::command_authority` module. Both front doors normalise to one
  `CommandSpec` and call `admit_command` / `admit_service`; the receipt key is source-independent.
- `start_service` refuses with an explicit unsupported capability until live environment leasing exists.
- Route hints are preferences; the receipt records requested route, actual route and the fallback reason.
- After an unknown submit result the original handle is looked up first; fallback only on an authoritative
  not-found, so an external effect never runs twice.

## Out of scope (follow-ups)

Catalog capabilities, control verbs and MCP tool specs; host wiring of the stock shell boundary; receipt
lookup, tail, result, cancel, renew and release; private endpoint and expiry once live leasing ships; CLI and
MCP fixtures; the structured response shape on the wire.
