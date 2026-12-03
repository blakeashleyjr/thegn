# Design

Strict mode evaluates only conditions that can make a configured launch fail
its preconditions: a usable non-host sandbox backend, the effective isolation
floor, a reachable daemon's client-version match, and persistence for configured
SSH hosts and environments. A deliberate host configuration is not a
missing-backend failure.

Doctor keeps update notices, replay, usage-gauge opt-in, voice, MCP search, and
absent optional tools informational. An SSH probe that cannot reach its host is
unknown and does not assert that both persistence tools are absent. Usage
readiness is derived from configuration only; credentials are not read when the
gauge is off.

Text mode prints each strict violation and its next step before the diagnostic
sections. JSON mode emits the same checks in `strict.violations`; after writing
the report both modes return a failing command result when a violation exists.
