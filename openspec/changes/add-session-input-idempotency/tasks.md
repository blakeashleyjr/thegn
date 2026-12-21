# Tasks

- [x] Add a bounded, expiring in-memory cache for input idempotency keys.
- [x] Validate the HTTP header and implement replay, mismatch and in-flight responses.
- [x] Share the cache across daemon HTTP listeners and initialize it for other ControlState users.
- [x] Add cache and HTTP regression tests for replay, mismatch, no-key behavior, bounds and pairing scope.
- [ ] Run the project verification gate on the remote Linux runner.
- [x] Document HTTP behavior and add this OpenSpec requirement.
