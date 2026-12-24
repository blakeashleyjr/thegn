# Unify the automations kill switch

## Why

`thegn lead pause` and `thegn automations pause` were two code paths for one
switch.
When the halt failed, `lead pause` set the flag locally and exited 0, so scripts
could not tell halted from not halted (THE-4050).

## What Changes

- Both verbs run one path over `automations.halt`; `lead pause` kills sessions
  by default and `automations pause` does with `--kill-sessions`.
- Exit 0 means halted, 2 means the flag is set but the halt is incomplete or
  unconfirmed, and 1 means the flag is not set.
- Both verbs accept `--json`.
- `automations pause` now cancels executor validations, and sets the flag
  locally when the daemon is down instead of only failing.
- Capability ids and routes are unchanged.
