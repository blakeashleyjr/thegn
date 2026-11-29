# THE-2775A handoff

## Delivered slice

- `crates/thegn-host/src/perf.rs` now counts distinct source wakeups per loop
  turn separately from channel item volume. It exposes `wakeups_per_s` and
  `items_per_s` in `thegn::perf` debug lines.
- `crates/thegn-host/src/run.rs` attributes input, elapsed poll deadlines, and
  otherwise empty poll returns to Input, Timer, and Waker.
- No timeout or timer was added to the idle path; off-thread producers retain
  the existing waker behavior.
- Tests cover the startup baseline, producer-free parked accounting, and
  per-turn deduplication.

## Verification

- `git diff --check`: passed.
- `rustfmt --edition 2024` on touched Rust files: passed.
- `rustfmt --edition 2024 --check crates/thegn-host/src/perf.rs crates/thegn-host/src/run.rs`:
  passed after formatting.
- `nix develop -c cargo fmt --check`: blocked because the sandbox cannot access
  `/nix/var/nix/daemon-socket/socket`.
- `just quick thegn-host`: dependency checking progressed, then the
  `whisper-rs-sys` build failed because Clang could not find `stdio.h`; its
  native build also could not access the configured `sccache` daemon.
- Focused `cargo nextest` tests remain unrun because the crate does not build in
  this sandbox.
- AgentMemory's shared service is not running at `localhost:3111`, so the
  required commit-linked memory entry could not be saved. This worktree has no
  new commit yet; the local handoff is this file.

## Open work

Take an idle `THEGN_PERF=1` sample on a runnable launch, rank the newly reported
source wake rates, and fix the measured top avoidable producer. The code review
alone cannot establish which source caused the measured 182 wakes/s on the
reported machine.
