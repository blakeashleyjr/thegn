//! Micro-benchmarks for the per-worktree git hot path.
//!
//! `is_dirty` / `ahead_behind` / `current_branch` are what the 2s model-refresh
//! ticker fans across every worktree (`hydrate.rs`) — the dominant idle cost
//! the perf investigation traced. These benches make that cost A/B-able:
//!   * each op individually, and the combined "model scan" (all three), which
//!     is exactly what the ticker does per worktree;
//!   * parametrized by worktree count (1 / 4 / 14) to expose scaling;
//!   * gix-native (`GixGit`) vs subprocess (`CliGit`) so the provider choice is
//!     a measured number, not folklore.
//!   * worktree status, file preview, and numstat on a 2,000-file repo. The
//!     status and numstat groups compare gix-native reads with the CLI; file
//!     previews currently use the CLI through both backends.
//!
//! Run all groups with `cargo bench -p thegn-svc --bench git_hot`; run only the
//! diff comparisons with `cargo bench -p thegn-svc --bench git_hot -- diff_operations`.
//! Debug-vs-release is `cargo bench` (release) vs `cargo bench --profile dev`.

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use std::hint::black_box;
use thegn_core::remote::GitLoc;
use thegn_svc::git::{CliGit, GitBackend, GixGit};

#[path = "support/fixture.rs"]
mod fixture;

const COUNTS: [usize; 3] = [1, 4, 14];

/// One full per-worktree scan, as the ticker fans it: dirty + ahead/behind +
/// current branch for every worktree.
fn model_scan<G: GitBackend>(git: &G, locs: &[GitLoc]) {
    for loc in locs {
        black_box(git.is_dirty(loc).unwrap_or(false));
        black_box(git.ahead_behind(loc).ok().flatten().unwrap_or((0, 0)));
        black_box(git.current_branch(loc).ok());
    }
}

fn bench_git_hot(c: &mut Criterion) {
    // Build one fixture per worktree count up front; the ops are read-only so a
    // single fixture is reused across all iterations.
    let fixtures: Vec<(usize, fixture::GitFixture)> = COUNTS
        .iter()
        .map(|&n| (n, fixture::build(n, n.min(2))))
        .collect();

    let gix = GixGit::new();

    let mut single = c.benchmark_group("gix_ops_14wt");
    if let Some((_, f)) = fixtures.iter().find(|(n, _)| *n == 14) {
        single.bench_function("is_dirty", |b| {
            b.iter(|| {
                for loc in &f.worktrees {
                    black_box(gix.is_dirty(loc).unwrap_or(false));
                }
            })
        });
        single.bench_function("ahead_behind", |b| {
            b.iter(|| {
                for loc in &f.worktrees {
                    black_box(gix.ahead_behind(loc).ok().flatten());
                }
            })
        });
        single.bench_function("current_branch", |b| {
            b.iter(|| {
                for loc in &f.worktrees {
                    black_box(gix.current_branch(loc).ok());
                }
            })
        });
    }
    single.finish();

    // The full model scan, parametrized by worktree count — gix vs CLI.
    let mut scan = c.benchmark_group("model_scan");
    for (n, f) in &fixtures {
        scan.bench_with_input(BenchmarkId::new("gix", n), n, |b, _| {
            b.iter(|| model_scan(&gix, &f.worktrees))
        });
        scan.bench_with_input(BenchmarkId::new("cli", n), n, |b, _| {
            b.iter(|| model_scan(&CliGit, &f.worktrees))
        });
    }
    scan.finish();

    // A medium repository exercises the actual working-tree paths without
    // spending most of the run constructing fixtures.
    let n = 2_000;
    let f = fixture::build_diff(n);
    let loc = &f.worktrees[0];
    let empty_bin = f.dir.path().join("empty-bin");
    std::fs::create_dir(&empty_bin).unwrap();
    let original_path = std::env::var_os("PATH");

    let cli_status = CliGit.dirty_and_count(loc, u32::MAX).unwrap();
    unsafe {
        std::env::set_var("PATH", &empty_bin);
    }
    let gix_status = gix.dirty_and_count(loc, u32::MAX).unwrap();
    unsafe {
        match &original_path {
            Some(path) => std::env::set_var("PATH", path),
            None => std::env::remove_var("PATH"),
        }
    }
    assert_eq!(gix_status, cli_status, "native status differs from CLI");

    let cli_rows = CliGit.diff_files(loc, "HEAD").unwrap();
    unsafe {
        std::env::set_var("PATH", &empty_bin);
    }
    let gix_rows = gix.diff_files(loc, "HEAD").unwrap();
    let numstat = |rows: &[thegn_svc::git::DiffEntry]| {
        rows.iter()
            .map(|row| (row.path.clone(), row.added, row.deleted, row.binary))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        numstat(&gix_rows),
        numstat(&cli_rows),
        "native numstat rows differ from CLI"
    );

    let mut operations = c.benchmark_group("diff_operations");
    operations.bench_function("worktree_status/gix_native", |b| {
        b.iter(|| black_box(gix.dirty_and_count(loc, u32::MAX).unwrap()))
    });
    unsafe {
        match &original_path {
            Some(path) => std::env::set_var("PATH", path),
            None => std::env::remove_var("PATH"),
        }
    }
    operations.bench_function("worktree_status/git_cli", |b| {
        b.iter(|| black_box(CliGit.dirty_and_count(loc, u32::MAX).unwrap()))
    });
    // `diff_hunks` is the inline file preview. GitBackend's default method
    // uses `git diff` even on GixGit, so measure the real CLI route once.
    operations.bench_function("file_diff/git_cli", |b| {
        b.iter(|| {
            black_box(
                CliGit
                    .diff_hunks(loc, "HEAD", "src/0/f_0.txt", 200)
                    .unwrap(),
            )
        })
    });
    unsafe {
        std::env::set_var("PATH", &empty_bin);
    }
    operations.bench_function("numstat/gix_native_warm", |b| {
        b.iter(|| black_box(gix.diff_files(loc, "HEAD").unwrap()))
    });
    unsafe {
        match original_path {
            Some(path) => std::env::set_var("PATH", path),
            None => std::env::remove_var("PATH"),
        }
    }
    operations.bench_function("numstat/git_cli", |b| {
        b.iter(|| black_box(CliGit.diff_files(loc, "HEAD").unwrap()))
    });
    operations.finish();
}

criterion_group!(benches, bench_git_hot);
criterion_main!(benches);
