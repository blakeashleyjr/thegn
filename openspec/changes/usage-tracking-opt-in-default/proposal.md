# Make usage tracking opt-in by default

Linear: THE-2988

## Why

The usage gauge can read local credential homes and send credentials to provider
usage endpoints after consent. Fresh stable installs must not begin that work
until the user enables tracking.

## What Changes

- Default usage tracking off on stable and in the shipped example configuration.
- Skip credential reads and provider requests when tracking or live consent is
  disabled.
- Keep model-proxy budget notifications independent of account usage tracking.
- Render the disabled overlay without scheduling a usage gather.
- Keep credentials and untrusted Retry-After values out of logs and bundles.

## Impact

The usage poll schedule, overlay open path, credential and request boundaries,
debug logging, and opt-in performance measurement are covered by regression
tests.
