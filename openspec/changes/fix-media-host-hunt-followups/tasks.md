# Tasks

- [x] Skip MPD in Linux automatic mode after any credential resolution failure.
- [x] Resolve credentials on Tokio's blocking pool once per media credential
      configuration, reusing the result until that configuration changes.
- [x] Reject the reported special-purpose cover-art address ranges.
- [x] Add regression tests for the resolution outcomes, worker placement,
      per-configuration resolution reuse, and address ranges.
- [ ] Run the host crate tests and final delivery validation centrally.
