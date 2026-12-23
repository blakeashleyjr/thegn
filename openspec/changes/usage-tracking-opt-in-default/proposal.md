# Restore local usage tracking by default

Linear: THE-4023

## Why

The usage gauge and overlay disappeared for users without a `[usage]` table
after the default changed to opt-in. Restore local usage visibility on fresh
configurations while keeping credentialed live provider fetches behind separate
consent.

## What Changes

- Default `[usage] enabled` to true on every channel and in the shipped example.
- Keep `[usage] allow_network` false by default and show one inline overlay hint
  with the `n` shortcut to enable it.
- Preserve the explicit usage opt-out and its no-gather, no-token-rollup
  guarantees.
- Keep model-proxy budget checks independent of account usage tracking.

## Impact

The default local quota surfaces, live-consent hint, explicit opt-out, and
provider credential and request boundaries are covered by regression tests.
