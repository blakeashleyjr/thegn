# Release train: resumable cut to candidate, then release stages

Linear: THE-2968

## Why

Every alpha release needed fresh copies of four or five scripts (cut, gate,
retry, tap, publish). They drifted, leaked dev `THEGN_*` overrides into
pre-push hooks, and could not resume after a dropped connection. The bump
already exists as `thegn release prepare`; the rest of the train should be
one product command with recorded, idempotent stages.

## What Changes

- `thegn release cut`: integration branch from `--from` plus `--merge` lines,
  the `release prepare` rewrites, optional `--notes` splice, one
  `chore(release)` commit.
- S1 delivers `thegn release train --bump … | --resume [TAG]` through the
  cut, bump and changelog candidate. It records pinned cut inputs and progress
  atomically per release, then stops at gate with the candidate, target and
  remote state visible. Resume reopens the saved plan rather than recomputing
  its date, source version or notes from live inputs.
- `thegn release status [TAG] [--json]` reports the same stable stage and next
  action projection from the saved state. The control and MCP `release.status`
  read capability remains a later slice.
- The `[release]` settings provide release automation defaults; publication
  remains off by default.

## Non-goals (this change)

- Gate, land, push, tag, notes publication, retries, build admission, publish,
  verify and tap implementation. S1 stops before any of these stages can
  mutate local target refs or a remote.
- The `release.status` control capability and MCP tool; only the CLI status
  surface is delivered in S1.
