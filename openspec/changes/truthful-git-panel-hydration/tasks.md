# Tasks — truthful Git panel hydration

- [x] Propagate merge-state and upstream read failures while preserving
      expected absence as a successful empty observation.
- [x] Keep external Git flow state on an unknown merge-state read.
- [x] Preserve the branch cache after a failed refresh and retain last-known
      header fields on transient read failures.
- [x] Render dim stale or unavailable markers for failed header and stash
      reads.
- [x] Cover absent versus failed reads, cache retention, and unknown-flow
      behavior with regression tests.
- [ ] Run the remote Rust verification gates.
