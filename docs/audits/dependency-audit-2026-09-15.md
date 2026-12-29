# Dependency audit: gix decision gate (THE-673)

## THE-680 version-drift reconciliation — 2026-12-19

The September table is stale for five version targets. Five rows already resolve
at or above their target; `chrono-tz` remains at 0.9 for the documented duplicate
database reason. No version changes are needed in this worktree:

| Dependency    | Manifest | Locked | Disposition                                                                                                                                                    |
| ------------- | -------- | ------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `gix`         | 0.91     | 0.91.0 | Keep pending THE-673's benchmark recommendation; re-check by 2027-03-01.                                                                                       |
| `tonic`       | 0.14     | 0.14.9 | September's 0.14.6 target is already exceeded.                                                                                                                 |
| `tree-sitter` | 0.27     | 0.27.2 | September's 0.27.0 target is already exceeded; grammar crates remain at their separate manifest lines (Rust 0.24, TypeScript 0.23, JavaScript/Python/Go 0.25). |
| `chrono-tz`   | 0.9      | 0.9.0  | Retain to avoid a duplicate full IANA database through tokei/tera; Cargo.toml records the reason and 2027-03-01 re-check.                                      |
| `neo_frizbee` | 0.13     | 0.13.3 | September's 0.13.1 target is already exceeded.                                                                                                                 |
| `iroh`        | 1.6      | 1.6.0  | Current manifest and lock exceed the September 1.2.0 target.                                                                                                   |

The direct dependency closure delta for this reconciliation is zero because no
manifest or lockfile dependency changed. A fresh Cargo dependency-tree closure
measurement was not run in this lane, which forbids Cargo commands; the listed
resolved versions were checked directly in Cargo.lock. Downstream build and
test impact is therefore unchanged by this lane, but no compile or test result
is claimed.

## Run status — 2026-12-11

No benchmark or panel run was performed for this update. This lane is restricted
from running builds and benchmarks, and no quiet measurement host was available
to it. The source revision prepared for the next run is
`16447fe722ad99206aca5b4e88e5b6d01e3eed4f` plus the uncommitted changes in the
THE-673 worktree.

The `thegn-checkout` dataset is a disposable clone of the source worktree at
`HEAD`, with 100 tracked Rust/Markdown files edited. The named
`large-20k-worktree` dataset has 20,000 tracked files and 10,000 edited files.
Within each dataset, native and CLI read the same `HEAD` revision and edits.
The paired runner and its cache definitions are documented in
[`../performance-results.md`](../performance-results.md).

Reproduction command on a quiet machine:

```sh
just bench-git-diff --sample-size 10 --measurement-time 10 --warm-up-time 2
```

Record the date, hostname, CPU, RAM, OS, Rust toolchain, checked-out source
revision, Criterion output for both datasets, and active-panel refresh samples
for both configured Git backends. For each backend, include the refresh count,
`panel_diff_files_calls` distribution, `panel_git_cache_hit` share for
`panel_refresh_kind=active`, and `panel_publish_ms` median/p95 on cache misses.
Do not derive a keep-or-retire recommendation from standalone timings before
comparing those panel observations.

## Recommendation

Undetermined. Keep THE-673 open until the paired quiet-machine timings and panel
measurements are recorded. No dependency decision or performance claim is made
by this audit entry.
