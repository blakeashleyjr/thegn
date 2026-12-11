# Tasks — bound bridge proc.list input vectors

- [x] 1. Add count and aggregate byte limits before proc.list process scanning.
- [x] 2. Add regression coverage for both rejected request shapes.
- [ ] 3. Run the focused bridge test on the remote Mac and record its result in
      the THE-312 handoff.
- [x] 4. Add aggregate outbound notification byte and rate bounds with
      round-robin fairness across process and filesystem streams.
- [x] 5. Keep reply and process-exit selection independent of notification
      backlog; release blocked notification sends when the connection closes.
- [x] 6. Add deterministic fairness, control-priority, slow-reader, exact
      budget, deadline calculation, and close-release regression tests.
