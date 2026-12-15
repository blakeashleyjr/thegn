# Fleet lane status report

Linear: THE-2973

## Problem

Durable lane rows can be listed, but there is no compact report for lane state
counts and status fields. The former status scripts each read different state.

## Scope in this slice

- Add a pure, versioned core aggregation over durable lane rows.
- Add `thegn fleet lanes status [--queue NAME] [--json]`.
- Omit runner, verdict, verification, and builder projections until those
  sources are available.

## Deferred

The control API and MCP tool, job failure parser and command, pipeline board
columns, builder and gate sections, and watch mode need their corresponding
runner, job, verifier, and gate state sources.
