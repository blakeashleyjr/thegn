# Remember sandbox backend hints

## Why

Persisting the last proven backend avoids repeating a runtime discovery walk
after restart while preserving launch-time proof.

## What Changes

- Add bounded owner-private state database records for sandbox backend hints.
- Treat malformed, future-dated, identity-mismatched, and expired rows as
  refreshable cache misses.
- Fence updates atomically across row replacement, eviction, and database
  reopen.

## Impact

Parent issue: THE-3109. The three implementation lanes share this delivery
change. This lane implements the state database storage contract only.
