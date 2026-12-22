Verdict: done

## Review fix pass

- Reverted the `repo.rs` separate-Git-dir change to Findings: returning the working tree only from the file fast path made `/wt`, `/wt/sub` and linked worktrees disagree (`/wt` versus `/admin`). Resolving one correct main root through all paths needs a careful `core.worktree`/Git probe design and a real `git init --separate-git-dir` regression covering nested and linked checkouts.
- Reverted the `remote_table.rs` gone-remote reading lookup to Findings: the production cache is keyed by worktree path, not sandbox identity, so attaching a reading by worktree can show sandbox A's sample or OOM flag as sandbox B's after a binding change. Safe identity-aware handling needs a wider host change.
- Expanded the two inline `HealthSample` struct literals in `remote_health.rs` and `remote_table.rs` for rustfmt.

## Fixed

- `crates/thegn-core/src/remote_health.rs` and `crates/thegn-core/src/remote_table.rs`: a positive cgroup v2 `oom_kill` counter without dmesg OOM lines was ignored by `level`, reboot-pressure classification, and `RemoteRow::flagged`/`severity` (the OOM cell already used it). All now count it as OOM evidence. Tests: `remote_health::tests::cgroup_oom_counter_warns_without_kernel_log_lines`, `remote_table::tests::cgroup_oom_counter_flags_a_row_without_kernel_log_lines`.
- `crates/thegn-core/src/remote_health.rs`: `parse_probe` accepted malformed `net` lines with non-numeric tokens around two numbers (`net 5000 x 700`) and negative `psi_mem` values, contrary to its malformed-line-skipped contract. Test: `remote_health::tests::malformed_numeric_facts_are_ignored`.
- `crates/thegn-core/src/remote_health.rs`: `HealthReading::cpu_series` mapped `cpus = Some(0)` to 0% load, while `load_per_core` and `Thresholds::load` treat a non-positive core count as unknown (one core). It now uses the raw load. Test: `remote_health::tests::cpu_series_treats_zero_cpus_as_unknown_core_count`.

## Findings

### Same-boot cgroup OOM kills still emit no OomKilled event when dmesg is unreadable
- Severity: medium
- File: `crates/thegn-core/src/remote_health.rs:319-366` (`classify`, `common_prefix_tail`)
- How it goes wrong: with restricted `dmesg`, `oom_kills` is empty while `cgroup_oom_kills` rises from 0 to 1 between two same-boot samples. The level/row flag now warn, but `classify` only diffs `prev.oom_kills`/`cur.oom_kills` lines, so it returns no event: no OOM warning, notification or journal row, despite the design's stated fallback to the cgroup counter.
- Suggested fix: when the boot id is unchanged and `cgroup_oom_kills` rises, emit an OOM event that carries the counter delta and a truthful "process details unavailable" warning (without inventing a process name), deduplicating it against named dmesg lines already reported.

### Separate git dirs and submodules resolve the main worktree to the admin directory
- Severity: medium
- File: `crates/thegn-core/src/repo.rs:207-242` (`main_worktree_from_git`, `root_of_common_dir`), `crates/thegn-core/src/repo.rs:251-297` (`main_worktree_from_files`)
- How it goes wrong: for a repository initialized with a separate Git directory `/admin` and working tree `/wt`, `main_worktree` returns `/admin` from the checkout, from a nested directory `/wt/sub` (via `git rev-parse --git-common-dir`) and from a linked worktree whose `commondir` points to `/admin`. That is not the working tree root and breaks canonical workspace lookup in callers such as `info_facts.rs`; resolving only the file fast path to `/wt` makes the three locations disagree. A naive `--show-toplevel` fallback would also select the linked checkout itself.
- Suggested fix: resolve the main worktree through one shared path for all three locations, for example by reading the common dir's `core.worktree` (or the main worktree list) for a non-`.git` common dir while preserving the bare-repo case, with a real `git init --separate-git-dir` regression covering nested and linked checkouts.

### Gone remote rows lose their cached health, and worktree-keyed health cannot identify a sandbox
- Severity: medium
- File: `crates/thegn-core/src/remote_table.rs:223-236` (`rows_from_fleet`), with `crates/thegn-core/src/remote_health.rs:633-695` (`HealthCache`)
- How it goes wrong: `rows_from_fleet` returns `reading: None` for every `view.missing` record, so a recorded-but-gone remote shows dashes instead of its last greyed sample as `docs/help/cli.md` describes. Attaching the reading by worktree path is unsafe: the production popup passes `r.worktree.clone()` (`crates/thegn-host/src/detail/fleet.rs:350`) and the sampler records by worktree path (`crates/thegn-host/src/remote_health_sampler.rs:299,315-321`), while `HealthCache` has no sandbox identity and the sampler only visits listed rows. If sandbox A was sampled at `/wt/b` and `/wt/b` is rebound to sandbox B, which finishes provisioning and disappears before its first sample, `fleet_read` admits B to `view.missing` via its provisioning marker and a worktree-keyed lookup would show A's sample and OOM flag as B's.
- Suggested fix: key health readings by sandbox identity (env/id or provider/id) end to end, or store the sandbox identity in each cached reading and invalidate on binding changes, then use the identity-aware lookup for `view.missing` rows.

### Git metadata reads can block forever on FIFOs/devices
- Severity: medium
- File: `crates/thegn-core/src/repo.rs:266` (also `git_memo.rs:103`, `:115`, `:130`, `:723-735`)
- How it goes wrong: `std::fs::read_to_string(gitdir.join("commondir"))` and the `.git` pointer reads open arbitrary paths without checking they are regular files or bounding size. A hostile checkout with a FIFO at `.git` or in the admin dir blocks the caller (including host hydration paths that call `main_worktree`) indefinitely and an oversized file can allocate without bound.
- Suggested fix: read these metadata files through the bounded regular-file seam (`fsperm::open_regular_file_following` plus a small size cap, rejecting non-regular files) in both `repo.rs` and `git_memo.rs`.

### `fleet remotes` CLI still does not load stored health for gone remotes
- Severity: low
- File: `crates/thegn-host/src/cmd/fleet_remotes.rs:38-63` (`stored_readings`)
- How it goes wrong: `stored_readings` only loops `view.rows`, so `fleet remotes` has no stored entry for a recorded-but-gone sandbox and still shows dashes for it, unlike the documented keep-last-sample behavior. This must be fixed alongside the identity-aware gone-row lookup above.
- Suggested fix: read stored health for both `view.rows` and `view.missing`, keying missing records by `sandbox_key(&rec.env, &rec.id)` once the core lookup uses sandbox identity.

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
- Ran the lane ratchet script: it reports pre-existing stale-ratchet `ERROR` lines in unrelated host files; none reference `remote_health.rs`, `remote_table.rs`, `remote_tune.rs`, `repo.rs`, `repo_map.rs`, or `repo_trust.rs`.

## Unsure

- Could not build or run tests per lane rules. The remaining changes are the three previously reviewed `remote_health.rs`/`remote_table.rs` fixes plus formatting-only edits to two test struct literals.
- The reverted `repo.rs` and `remote_table.rs` changes leave no test changes in the working tree; the deferred findings above describe the missing regressions they need.
