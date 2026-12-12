# THE-2811: Make release flood measurements trustworthy

The alpha.150 claim run exposed unreliable flood-pane startup and correctness
gates, too few switch samples, and cleanup/reporting gaps. The harness will
confirm that each flood command started before navigating away, report the
failed pane and marker with its expected and observed history, collect at least
100 switch observations, and preserve flood failures while finishing the
claim summary and stopping its isolated daemon.

## Scope

This change is limited to the release and flood performance harness. It does
not change latency or resource ceilings.

## Source evidence

- `test/perf/flood.sh`
- `test/perf/claim-run.sh`
- `openspec/specs/perf-suite/spec.md`
- Base commit: `9125ae8725070e78a0531ec07aa7c52afccd127e`
