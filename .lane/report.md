Verdict: done

## Fixed
- `crates/thegn-host/src/monitor/procs_query.rs`: `cpu=12.3` never matched an f32 CPU sample because the f64 threshold was compared with a widened f32. The threshold is now rounded to f32 (`cpu_threshold`), except when rounding would underflow a nonzero value to zero or overflow to infinity, where the f64 value is kept. Tests: `cpu_equality_matches_an_f32_sample`, `cpu_inequalities_use_f32_precision_at_a_fractional_boundary`, `cpu_tiny_or_huge_thresholds_keep_their_class` (measured-zero sample vs `1e-50`, huge `1e50`).
- `openspec/specs/system-monitor/spec.md`: added scenario "Decimal CPU comparison precision".

## Findings
None confirmed.

## Checked
`procs_query.rs` parse/match paths and callers (`procs_view.rs` QueryRow impls, `thegn-metrics` ProcSample cpu field). Not compiled or run: no build allowed here.
