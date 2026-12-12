# THE-3031-S2-S1 build gate follow-up

The integration build and test gate was not rerun here, as requested. Only `git diff --check` was run.

## Clippy errors

- `seatbelt_log.rs`: `stdout_reader` and `stderr_reader` were marked mutable although their handles are only consumed by `abort`/`await`; removed both `mut`s.
- `seatbelt_log.rs`: `ChildEvent::Acknowledged` is only used by supervisor synchronization tests; made the variant and its match arm test-only to avoid production dead code.
- `seatbelt_log.rs`: nested send/acknowledgement checks were collapsible; combined them into one condition.
- `seatbelt_log.rs`: nested permission-message/send-failure checks were collapsible; combined them while preserving the behavior of stopping only when the event receiver is closed.
- `seatbelt_log.rs`: the stderr/log line size comparison is compile-time constant; moved its assertion to a const block.
- `seatbelt_log.rs`: dropping the `Copy` send result did nothing; now explicitly ignores it with `let _ =`.
- `platform_cfgs_live_in_platform_modules`: the supervisor selected macOS with `cfg!`; moved that platform decision to `platform::seatbelt_log_supported()` and documented its test-only Unix cfg exception in the shrink-only ratchet allowlist.

## Failing tests

- `perf_workloads_pty::tests::factors_join_load_threads`: this test and its thread-name assertion are unchanged on `tg/lanes-trial`. It samples all process threads after its workload and can observe another concurrently running copy of its named worker; the Seatbelt fake-child tests do not create `thegn-wl-log`. Left this unrelated failure untouched.
- `platform_ratchet_tests::platform_cfgs_live_in_platform_modules`: caused by the new daemon file's platform cfg. Production platform selection now goes through `platform::`; the remaining `#[cfg(unix)]` gates protect tests that execute `/bin/sh`, `sleep`, and `kill`, and are explicitly documented in the ratchet allowlist.

## Other diagnostic

- Cargo reported `thegn-sandbox-proto` as an unused dependency of `thegn-core`. The dependency declaration predates this lane and is outside the lane's changes, so it was left unchanged.

## Uncertainty

- The central gate was not rerun, so these source-level fixes remain unverified by Rust 1.97 clippy and nextest on the build VM.
