# Dependency audit: gix decision gate (THE-673)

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
