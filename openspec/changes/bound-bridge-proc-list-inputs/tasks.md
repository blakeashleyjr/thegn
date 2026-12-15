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
- [ ] 7. Bound accepted batch replies by reducing the batch count to four,
      reject oversized outbound bodies with a correlated bounded error, and
      cover worst-case escaped result serialization plus a successful RPC
      after an oversized correlated response.
- [x] 8. Replace oversized filesystem detail with an explicit `refresh` event
      and cover JSON expansion beyond the framed notification budget.
- [ ] 9. Bound process relay backpressure, fence `proc.exit` behind accepted
      stream data, report discarded queued bytes, and keep the process slot
      registered until relays stop and the exit frame is delivered. Add a
      paused-writer generation-reuse and relay-cap regression.
- [ ] 10. Sanitize rejected `exec` and `exec.batch` parameter diagnostics and
      remove argv values from `proc.spawn` errors. Streaming `proc.out` stderr
      remains byte-preserving application output, not a diagnostic channel;
      add a regression that proves its bytes are preserved.
- [ ] 11. Add duplex regressions for a queued reply after request half-close,
      dispatcher cancellation during a permanently stalled generic writer, and
      full release of admission permits after transport failure. Current
      generic `Write` cannot be interrupted while `write_all` is blocked; this
      needs a cancellable transport abstraction.
- [ ] 12. Add a paused-writer process-generation regression proving final
      output precedes exit, reused channel IDs cannot receive prior output, and
      active relay count stays within the per-connection cap.
- [ ] 13. Add fair admission among streams contending for freed queue capacity.
      The new `outbound_dispatch_paces_actual_frames_after_one_immediate_burst`
      regression covers actual framed pacing and the one-frame initial burst;
      it does not cover admission fairness under a blocked writer.
- [ ] 14. Run the focused bridge test on the remote Mac. This remains pending
      because the lane is prohibited from running builds or tests locally.
- [ ] 15. Resolve the 20-second admission wait versus the default interactive
      client deadline; `bridge_admission_rejects_only_after_active_and_queue_are_full`
      covers current server saturation but not client timeout composition.
- [ ] 16. Add client credit-based process flow control. The current
      `proc_out_backlog_overflow_drops_subscription_without_blocking_reader`
      test documents that slow subscribers lose their subscription.
- [ ] 17. Measure cross-process admission saturation and document native
      provider limits. Existing admission tests cover the shared in-process
      limiter only; no native-provider or cross-process measurement is claimed.
