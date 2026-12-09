# DEPS-LATEST build gate report

Fix commit: `53ed318e83` (`fix(DEPS-LATEST): gate API migrations`).

## Clippy/compiler errors

- `thegn-cas`: Schemars 1 derives `Digest` through its Serde `try_from` representation, so `WireDigest` also needs `JsonSchema`. Added that derive.
- `thegn-metrics` Linux proc backend: sysinfo 0.40 makes `System::uptime()` fallible. The process-age path now uses zero when uptime is unavailable; its subtraction is saturating.
- `thegn-metrics/src/cpu_freq.rs`: sysinfo renamed `CpuRefreshKind::with_cpu_usage` to `with_usage`. Updated both platform branches. Its test fixtures now handle the fallible `System::new()` result.
- `thegn-metrics/src/procs.rs`: sysinfo system construction is fallible. The sampler and reset path now report initialization failures with descriptive `expect` messages.
- `thegn-metrics/src/sample.rs`: system identity, load average, and uptime probes now map errors to unavailable values. System, network, disk, and component sampler constructors now report initialization failures.
- `thegn-core/src/activity.rs`: sysinfo process scanning now returns an empty sample if system initialization fails.
- `thegn-core/src/util.rs`: hostname lookup now maps the sysinfo error to the existing `Option` fallback path.
- `thegn-core` Schemars migrations: Schemars 1 replaces the old `schema` object API with `Schema` JSON values and moves `SchemaGenerator` and `Schema`. Updated custom `JsonSchema` implementations and generator call sites. Added `schema_compat.rs`, a Draft 7 schema walker model, so config duration and strict validation retain their current traversal behavior.
- Config schema traversal tests/helpers: Schemars 1's default schema uses `$defs`; updated schema consumers that inspect default generated schemas. Plugin and control wire snapshot generators explicitly use Draft 7 and retain their `definitions` output.
- `thegn-core/src/search.rs` and `thegn-host/src/fff_backend.rs`: neo-frizbee 0.13 moved list matching from the free `match_list` function to `Matcher::match_list`. Migrated both call sites.
- `thegn-job-spec`: Schemars 1's `schema_for!` returns `schemars::Schema`; updated both schema function return types.

## Tests and checks

- The supplied gate output contained no failing-test panic details.
- Did not run Cargo, Just, Nix, rustc, or any build/test command, as requested.
- `git diff --check` passed before the fix commit.

## Open questions

- The central test suite was not rerun here. In particular, any schema snapshots beyond the supplied gate output remain unverified against the new dependency versions.
- Git printed a `packed-refs.lock` read-only warning during commit hooks, but the commit was created and `git status` showed a clean worktree afterward.
