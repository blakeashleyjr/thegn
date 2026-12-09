# Doctor launch preflight

## Why

Doctor already gathers sandbox, daemon, SSH, and optional-feature diagnostics,
but it does not provide one machine-readable result that automation can use to
decide whether the launch claims its configuration makes are currently true.

## What Changes

- Add `thegn doctor --strict` with a stable JSON result and nonzero exit status
  for failed launch preconditions.
- Treat sandbox backend availability, the effective isolation floor, reachable
  daemon version skew, and SSH session persistence as launch preconditions.
- Keep updates and optional features informational; report replay limits and
  usage-gauge opt-in without reading credentials while usage is disabled.

## Impact

- **CLI:** add a boolean `--strict` option to the existing doctor command.
- **JSON:** add replay, usage-gauge, SSH persistence, and strict report fields.
- **Proof:** fixture snapshots cover healthy, no-backend, update-available,
  SSH-persistence, and daemon-version-mismatch outcomes.
- **Docs:** document strict semantics in CLI help and debugging guidance.
