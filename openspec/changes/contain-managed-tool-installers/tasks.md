# Tasks

- [x] Remove live installer output tee; capture and redact CLI success/failure output.
- [x] Discard ambiguous truncated output fragments before redaction.
- [x] Replace root filesystem visibility with explicit read-only runtime mounts.
- [x] Publish version markers with an anchored owner-only atomic write.
- [x] Reject unexpected staging root entries and non-executable binaries.
- [x] Fail closed when successful setup leaves an escaped process holding a pipe.
- [ ] Implement authenticated registry brokering with DNS and redirect enforcement.
- [ ] Record broker-verified artifact identity and digest in provenance.
- [ ] Exercise authenticated/off-origin acquisition and repeated contained install cleanup.
- [ ] Verify all platform publication paths and update acceptance evidence after central tests.
