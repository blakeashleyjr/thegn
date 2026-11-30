# Defer the usage token rollup and isolate perf runs

The first usage gather currently starts a transcript scan immediately. On a
machine with a large Claude transcript tree, that work can consume a core
during launch. The perf harness can also inherit provider-home overrides that
escape its isolated `HOME`, invalidating idle measurements.

Defer the first background rollup until at least 60 seconds after the first
usage gather. Redirect agent homes into the perf temporary directory and disable
token rollups by default in perf configs, with an explicit opt-in for rollup
measurements. Existing usage defaults stay unchanged.

The per-file incremental cache is not part of this slice: safe incremental
aggregation must preserve cross-file response deduplication.
