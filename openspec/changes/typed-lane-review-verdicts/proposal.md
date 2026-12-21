# Typed lane review verdicts

Linear: THE-2965

## Problem

Lane review outcomes must be structured data. Free-form dispatch reports are
useful handoff text, but they cannot safely authorize automatic landing.

## Scope

- Define the core verdict, defect, and report types.
- Make missing and rejected verdicts ineligible for automatic landing.
- Persist reviewer verdicts on lane rows and expose an authenticated typed
  report command in a later slice, after the THE-2963 runner and lane report
  channel are available.
- Run coder and reviewer passes, resolve tiers and backend fallback, and commit
  work for sandboxed agents in later slices.

## Requirements

- A verdict SHALL be one of `ok`, `fixed`, or `rejected`.
- A verdict report SHALL carry defects, tests added, an already-done flag, and a
  summary, and SHALL reject unknown fields.
- Automatic landing SHALL require a present verdict of `ok` or `fixed`.
- Free-form dispatch report text SHALL never be interpreted as a lane verdict.

## Dependency

THE-2963 has added durable lane rows and queue controls, but its active
OpenSpec still lists the runner as unfinished. Review execution and typed
report authentication depend on that runner.
