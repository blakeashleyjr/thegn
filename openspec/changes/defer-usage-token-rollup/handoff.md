# THE-2810 handoff

Base commit: `27b4bddd8b8d4a9dc6c45c7ba47e082fdd82779c`.
Changed sources: `crates/thegn-host/src/actions.rs`, `test/perf/lib/env.sh`,
`test/perf/lib/test_env.sh`, `docs/performance-results.md`, and
`openspec/specs/perf-suite/spec.md`, and `openspec/specs/model-proxy/spec.md`.

## Decision

The first background usage token rollup is delayed for 60 seconds after its
first usage gather. That gather occurs during the startup path when the rollup
is normally first requested. Perf runs redirect provider-specific agent homes
to the temporary tree and set `token_rollups = false` by default. Set
`TG_PERF_TOKEN_ROLLUPS=1` to include that work in a separate perf measurement.
The usage feature's defaults are unchanged.

## Remaining work

The rollup still rescans transcript files when it runs and does not yield between
files. A persistent incremental cache is deferred because totals deduplicate
response identifiers across files; an additive per-file cache would double-count
resumed sessions. The cache should store enough per-response identity to preserve
that behavior, and skip unchanged files using path, mtime, and size metadata.

## Verification

- `rustfmt --edition 2024 crates/thegn-host/src/actions.rs`: passed.
- `bash -n test/perf/lib/env.sh test/perf/lib/test_env.sh`: passed.
- `shellcheck test/perf/lib/env.sh test/perf/lib/test_env.sh`: passed.
- `git diff --check`: passed.
- The Mac bridge could not ship this worktree: OpenSSH rejected the permissive
  `/home/blake/.ssh/config`; a private temporary config retry then failed to
  connect to the Mac host because the sandbox could not resolve its hostname.
  Targeted Rust tests and `thegn-host` clippy therefore remain unverified. No
  local cargo command was run.

AgentMemory and the Linear issue handoff tools are not available in this
session. This file records the implementation decision, verification limits,
and the remaining cache question.
