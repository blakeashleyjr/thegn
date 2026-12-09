# THE-3045: Eliminate idle event-loop wakes

## Scope

Audit idle loop wake sources, suppress scheduler notifications without due work,
and fold expiring UI state into the event loop's shared deadline. Preserve
visible expiry and refresh behavior.

## Specification

See `openspec/specs/perf-suite/spec.md`, especially the idle client budget and
shared expiry deadline requirements.
