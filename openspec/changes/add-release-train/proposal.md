# Release train: one resumable command from cut to tagged release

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
- `thegn release train --bump … | --resume [TAG]`: stages cut, bump,
  changelog, gate, land, push, tag, build-admission, notes, publish, verify,
  tap, recorded atomically per release under the state directory. Each stage
  re-reads git before acting.
- Land is a compare-and-swap fast-forward that refuses unless the recorded
  gate passed on the branch's current tree and neither the target nor the
  branch moved since the gate.
- Push removes every `THEGN_*` variable, sets an SSH keepalive, takes an
  optional `core.hooksPath`, has no force path, and retries only
  network-class failures with capped backoff.
- Tags are annotated, alpha-only unless `--tag-pattern` allows more, and an
  existing tag at another commit refuses.
- `thegn release status [TAG] [--json]` prints the stage and next action.
- Pure checks for the Homebrew formula (version and darwin archive names) and
  the release-notes merge live in `thegn-core::release_train`.

## Non-goals (this change)

- The gate stage running the gate itself: it records an operator gate result
  bound to the tree until the remote job runner (THE-2966) can run a command
  against an exact tree.
- Automating build admission, publish, verify and the tap write: with
  `--publish`/`--tap` the train stops at those stages.
- A `[release]` config table, the `release.status` control capability and its
  MCP tool.
