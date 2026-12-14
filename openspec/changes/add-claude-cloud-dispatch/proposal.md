# Add Claude Cloud dispatch

Linear: THE-2854

## Why

Claude Cloud sessions need an adapter that can start tasks, send follow-ups,
and trigger configured routines without exposing credentials or blocking the
host event loop.

## What changes

- Render a deterministic task envelope in `thegn-core`, fencing supplied brief
  text as untrusted data.
- Add a service adapter for the installed Claude CLI and the routine `/fire`
  API, including safe error mapping and bundle-upload controls.
- Keep subprocess execution on a blocking worker and resolve routine tokens
  from typed `SecretRef` values at call time.

## Ownership

This change owns Claude Cloud provider dispatch. The worker contract and
capability catalog remain owned by THE-2874's `add-cloud-workers` change.
