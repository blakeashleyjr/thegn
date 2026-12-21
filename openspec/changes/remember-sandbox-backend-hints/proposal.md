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
- For automatic launch, try a matching persisted candidate before the remaining
  eligible chain, while preserving explicit backend selections and host/none
  stop behavior.
- Run every candidate through the current floor, admission, and launch proof
  checks. Record success only after OCI attestation and exec preflight, or after
  a trusted post-entry acknowledgement for bwrap and Systemd.
- After an eligible hinted failure, resume the original configured walk and
  invalidate only the observed hint generation. Keep terminal refusals
  terminal.

## Impact

Parent issue: THE-3109. The three implementation lanes share this delivery
change.
