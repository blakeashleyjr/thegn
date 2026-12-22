Verdict: done

## Fixed

- `crates/thegn-core/src/repo.rs`: `main_worktree_from_files` returned the Git admin directory for a `.git` file with no `commondir` (a separate git dir or submodule) instead of the working tree root. It now verifies the admin dir's `objects`/`refs` and returns the canonical working tree. Test: `repo::tests::main_worktree_of_a_separate_git_dir_is_the_working_tree`.
- `crates/thegn-core/src/remote_health.rs` and `crates/thegn-core/src/remote_table.rs`: a positive cgroup v2 `oom_kill` counter without dmesg OOM lines was ignored by `level`, reboot-pressure classification, and `RemoteRow::flagged`/`severity` (the OOM cell already used it). All now count it as OOM evidence. Tests: `remote_health::tests::cgroup_oom_counter_warns_without_kernel_log_lines`, `remote_table::tests::cgroup_oom_counter_flags_a_row_without_kernel_log_lines`.
- `crates/thegn-core/src/remote_health.rs`: `parse_probe` accepted malformed `net` lines with non-numeric tokens around two numbers (`net 5000 x 700`) and negative `psi_mem` values, contrary to its malformed-line-skipped contract. Tests: `remote_health::tests::malformed_numeric_facts_are_ignored`.
- `crates/thegn-core/src/remote_health.rs`: `HealthReading::cpu_series` mapped `cpus = Some(0)` to 0% load, while `load_per_core` and `Thresholds::load` treat a non-positive core count as unknown (one core). It now uses the raw load. Test: `remote_health::tests::cpu_series_treats_zero_cpus_as_unknown_core_count`.
- `crates/thegn-core/src/remote_table.rs`: `rows_from_fleet` discarded the cached reading for recorded-but-gone remotes, contradicting the module contract that a row that is not running keeps its last sample. It now derives the cache key from a synthetic `FleetRow` built from `RecordedSandbox` and attaches any reading. Test: `remote_table::tests::gone_remote_keeps_its_last_health_sample`.

## Findings

### Same-boot cgroup OOM kills still emit no OomKilled event when dmesg is unreadable
- Severity: medium
- File: `crates/thegn-core/src/remote_health.rs:319-366` (`classify`, `common_prefix_tail`)
- How it goes wrong: with restricted `dmesg`, `oom_kills` is empty while `cgroup_oom_kills` rises from 0 to 1 between two same-boot samples. The level/row flag now warn, but `classify` only diffs `prev.oom_kills`/`cur.oom_kills` lines, so it returns no event: no OOM warning, notification or journal row, despite the design's stated fallback to the cgroup counter.
- Suggested fix: when the boot id is unchanged and `cgroup_oom_kills` rises, emit an OOM event that carries the counter delta and a truthful "process details unavailable" warning (without inventing a process name), deduplicating it against named dmesg lines already reported.

### Subdirectory fallback still maps separate git dirs/submodules to the admin directory
- Severity: medium
- File: `crates/thegn-core/src/repo.rs:207-242` (`main_worktree_from_git`, `root_of_common_dir`)
- How it goes wrong: the file fast path now answers a separate-git-dir/submodule worktree root correctly, but `main_worktree` called on a subdirectory of the same checkout has no `<dir>/.git` entry and falls through to `git rev-parse --git-common-dir`, whose path is `/admin` (not `<checkout>/.git`). `root_of_common_dir` then returns the admin directory, so `main_worktree("/wt/sub")` differs from `main_worktree("/wt")`, breaking worktree-creation/registry paths that pass a cwd or nested path.
- Suggested fix: when the common dir basename is not `.git`, distinguish a bare repo (`--is-bare-repository`) from a checkout and resolve the latter's working tree (`--show-toplevel`) instead of returning the admin directory.

### Git metadata reads can block forever on FIFOs/devices
- Severity: medium
- File: `crates/thegn-core/src/repo.rs:266` (also `git_memo.rs:103`, `:115`, `:130`, `:723-735`)
- How it goes wrong: `std::fs::read_to_string(gitdir.join("commondir"))` and the `.git` pointer reads open arbitrary paths without checking they are regular files or bounding size. A hostile checkout with a FIFO at `.git` or in the admin dir blocks the caller (including host hydration paths that call `main_worktree`) indefinitely and an oversized file can allocate without bound.
- Suggested fix: read these metadata files through the bounded regular-file seam (`fsperm::open_regular_file_following` plus a small size cap, rejecting non-regular files) in both `repo.rs` and `git_memo.rs`.

### `fleet remotes` CLI still does not load stored health for gone remotes
- Severity: low
- File: `crates/thegn-host/src/cmd/fleet_remotes.rs:38-63` (`stored_readings`)
- How it goes wrong: the core table now asks the `HealthSource` for a key for each `view.missing` record, but `stored_readings` only loops `view.rows`, so `fleet remotes` has no stored entry for a recorded-but-gone sandbox and still shows dashes for it, unlike the UI cache and the documented keep-last-sample behavior.
- Suggested fix: read stored health for both `view.rows` and `view.missing` (keying missing records by `sandbox_key(&rec.env, &rec.id)`).

### `rate` renders 1000.0K / 1000.0M just below the next unit
- Severity: low
- File: `crates/thegn-core/src/remote_table.rs:552-562`
- How it goes wrong: `rate(999_950)` prints `"1000.0K"` and `rate(999_950_000)` prints `"1000.0M"` because the unit switch happens at an exact 1e6/1e9 while formatting rounds to one decimal. Network rates near 1 MB/s therefore render with a non-normalized unit.
- Suggested fix: choose the unit from the rounded value (or use thresholds at the rounding boundary) so values that round to 1000 promote to the next unit.

### `HealthSample::memory` uses the VM total when cgroup limit is set but current is missing
- Severity: low
- File: `crates/thegn-core/src/remote_health.rs:128-139`
- How it goes wrong: a partial probe with `cg_mem_max 4000` and no `cg_mem_current`, plus meminfo, returns `(MemTotal - MemAvailable, MemTotal)` instead of treating the cgroup-limited usage as unknown. `memory_percent` then compares VM usage against the VM total while the OOM killer uses the cgroup limit.
- Suggested fix: when `cgroup_mem_max_bytes` is present but `cgroup_mem_current_bytes` is absent, return `None` (or explicitly pair the cgroup limit with an appropriate used value) rather than falling back to the VM total as if no cgroup limit were set.

## Checked

- Read all six area files with their tests and callers, plus `placement/fleet_cost.rs`, `config_remote.rs`, `remote.rs`, `config_resolve.rs`, `git_memo.rs`, `fsperm.rs`, `store/trust.rs`, `docs/help/cli.md`, `docs/help/configuration.md`, `openspec/changes/remote-sandbox-visibility/`, and `openspec/specs/semantic-graph/spec.md`; `remote_tune.rs`, `repo_map.rs` (ranking/budget/grouping math), `repo_trust.rs` matching logic, and `repo.rs` discovery/broad-root/path-fidelity logic look sound.
- Known low-severity findings in this area already covered by the parallel security hunt (repo-map text terminal-control sanitization, repo-trust canonical key order, lossy repo-slug keys) were not duplicated here.
- Ran the lane ratchet script: it reports 716 pre-existing stale-ratchet `ERROR` lines in unrelated host files (same baseline as adjacent lanes); none reference `remote_health.rs`, `remote_table.rs`, `remote_tune.rs`, `repo.rs`, `repo_map.rs`, or `repo_trust.rs`.

## Unsure

- Could not build or run tests per lane rules. The new `repo.rs` test constructs the separate-git-dir admin layout by hand (HEAD, objects, refs) rather than invoking `git init --separate-git-dir`, so it proves the file reader branch but not a full Git binary layout.
- The `remote_table.rs` gone-remote test relies on `placement::fleet_cost::FleetRow`'s public fields and `Default` derive; both were checked in `fleet_cost.rs`.
- The cgroup-counter changes assume a non-zero `cgroup_oom_kills` counter means an OOM kill during the current sandbox/cgroup lifetime (same assumption the existing OOM table cell already makes).
