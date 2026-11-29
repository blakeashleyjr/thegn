# THE-2775A handoff

## Delivered slice

- `crates/thegn-host/src/perf.rs` now counts distinct source wakeups per loop
  turn separately from channel item volume. It exposes `wakeups_per_s` and
  `items_per_s` in `thegn::perf` debug lines.
- `crates/thegn-host/src/run.rs` attributes terminal input, `InputEvent::Wake`,
  and empty poll returns with an armed deadline to Input, Waker, and Timer.
- No timeout or timer was added to the idle path; off-thread producers retain
  the existing waker behavior.
- Tests cover the startup baseline, producer-free parked accounting, and
  per-turn deduplication. A run-level regression test covers poll-result source
  classification.

## Verification

- `git diff --check`: passed.
- `cargo fmt --all --check`: passed.
- `nix develop -c cargo fmt --check`: blocked because the sandbox cannot access
  `/nix/var/nix/daemon-socket/socket`.
- `XDG_RUNTIME_DIR=/tmp RUSTC_WRAPPER= just quick thegn-host`: dependency
  checking progressed, then the `whisper-rs-sys` build failed because Clang
  could not find `stdio.h`; its native build also could not access the
  configured `sccache` daemon.
- `XDG_RUNTIME_DIR=/tmp RUSTC_WRAPPER= cargo nextest run -p thegn-host
  poll_wake_source_distinguishes_terminal_waker_from_input_and_timers`: blocked
  before host compilation by the same `whisper-rs-sys` missing-header and
  `sccache` failures.
- AgentMemory's shared service is not running at `localhost:3111`, so the
  required commit-linked memory entry cannot be saved from this environment.

## Open work

Take an idle `THEGN_PERF=1` sample on a runnable launch, rank the newly reported
source wake rates, and fix the measured top avoidable producer. The code review
alone cannot establish which source caused the measured 182 wakes/s on the
reported machine.
