# Proposal — THE-3316 metrics hunt follow-ups

Fix four HUNT-metrics-7 findings in `thegn-metrics`:

- A collector that newly enters monitor demand is sampled on the next tick
  instead of waiting up to one full cadence period for its phase slot
  (opening the CPU tab left CPU topology empty for up to 29 ticks).
- GPU helper failures distinguish malformed output from a helper the runner
  could not supervise or reap, so health text names the real cause.
- AMD hybrid core classification splits Zen5/Zen5c on the largest max-frequency
  gap, so preferred-core ranking on the big cores no longer forces Uniform.
- The CPU frequency probe rediscovers per-CPU files when the online CPU set
  changes, so CPUs onlined after startup join the mean.

## Impact

`crates/thegn-metrics` only. No config, CLI, or help-page changes.
