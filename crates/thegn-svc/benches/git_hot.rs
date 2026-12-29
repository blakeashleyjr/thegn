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

#[allow(clippy::disallowed_macros)] // paired timings are reported on stderr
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

    // Paired numstat datasets: this checkout at HEAD and a substantially larger
    // named fixture. Each pair shares one revision and one deterministic edit set.
    // Cold samples get a fresh worktree from Criterion's untimed setup closure;
    // this starts the native memo empty and the gix repository object cache new.
    // The OS page cache is intentionally not flushed and may be warm.
    #[derive(Clone)]
    enum Dataset {
        Thegn {
            source: std::path::PathBuf,
            edits: usize,
        },
        LargeSynthetic {
            files: usize,
        },
    }
    let cwd = std::env::current_dir().expect("benchmark current directory");
    let source = thegn_core::util::git_cmd(&cwd)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .expect("locate thegn checkout");
    assert!(
        source.status.success(),
        "benchmark must run in the thegn checkout"
    );
    let source = std::path::PathBuf::from(
        String::from_utf8(source.stdout)
            .expect("UTF-8 checkout path")
            .trim(),
    );
    let datasets = [
        ("thegn-checkout", Dataset::Thegn { source, edits: 100 }),
        (
            "large-20k-worktree",
            Dataset::LargeSynthetic { files: 20_000 },
        ),
    ];
    let original_path = std::env::var_os("PATH");
    let numstat = |rows: &[thegn_svc::git::DiffEntry]| {
        rows.iter()
            .map(|row| (row.path.clone(), row.added, row.deleted, row.binary))
            .collect::<Vec<_>>()
    };
    let mut operations = c.benchmark_group("diff_operations");
    let status_fixture = fixture::build_diff(2_000);
    let status_loc = &status_fixture.worktrees[0];
    let status_empty_bin = status_fixture.dir.path().join("empty-bin");
    std::fs::create_dir(&status_empty_bin).unwrap();
    let cli_status = CliGit.dirty_and_count(status_loc, u32::MAX).unwrap();
    unsafe { std::env::set_var("PATH", &status_empty_bin) };
    let gix_status = gix.dirty_and_count(status_loc, u32::MAX).unwrap();
    unsafe {
        match &original_path {
            Some(path) => std::env::set_var("PATH", path),
            None => std::env::remove_var("PATH"),
        }
    }
    assert_eq!(gix_status, cli_status, "native status differs from CLI");
    unsafe { std::env::set_var("PATH", &status_empty_bin) };
    operations.bench_function("worktree_status/gix_native", |b| {
        b.iter(|| black_box(gix.dirty_and_count(status_loc, u32::MAX).unwrap()))
    });
    unsafe {
        match &original_path {
            Some(path) => std::env::set_var("PATH", path),
            None => std::env::remove_var("PATH"),
        }
    }
    operations.bench_function("worktree_status/git_cli", |b| {
        b.iter(|| black_box(CliGit.dirty_and_count(status_loc, u32::MAX).unwrap()))
    });
    operations.bench_function("file_diff/git_cli", |b| {
        b.iter(|| {
            black_box(
                CliGit
                    .diff_hunks(status_loc, "HEAD", "src/0/f_0.txt", 200)
                    .unwrap(),
            )
        })
    });
    for (name, dataset) in datasets {
        let build_fixture = |dataset: &Dataset| match dataset {
            Dataset::Thegn { source, edits } => fixture::build_diff_from_repo(source, *edits),
            Dataset::LargeSynthetic { files } => fixture::build_diff(*files),
        };
        let warm = build_fixture(&dataset);
        let loc = &warm.worktrees[0];
        let empty_bin = warm.dir.path().join("empty-bin");
        std::fs::create_dir(&empty_bin).unwrap();

        // The memo excludes files modified in its two-second racy window.
        // Wait once, then the first native read populates it and the next read
        // must increment the memo-hit counter for every changed file.
        std::thread::sleep(std::time::Duration::from_secs(3));
        let cli_rows = CliGit.diff_files(loc, "HEAD").unwrap();
        unsafe { std::env::set_var("PATH", &empty_bin) };
        let cold_rows = gix.diff_files(loc, "HEAD").unwrap();
        assert_eq!(
            numstat(&cold_rows),
            numstat(&cli_rows),
            "numstat parity: {name}"
        );
        let hits_before = thegn_svc::git::native_diff_memo_hits();
        let warm_rows = gix.diff_files(loc, "HEAD").unwrap();
        let hits_after = thegn_svc::git::native_diff_memo_hits();
        assert_eq!(
            numstat(&warm_rows),
            numstat(&cli_rows),
            "warm numstat parity: {name}"
        );
        assert!(hits_after > hits_before, "native memo was not hit: {name}");
        unsafe {
            match &original_path {
                Some(path) => std::env::set_var("PATH", path),
                None => std::env::remove_var("PATH"),
            }
        }

        unsafe { std::env::set_var("PATH", &empty_bin) };
        operations.bench_function(BenchmarkId::new("numstat/native_warm", name), |b| {
            b.iter(|| {
                let before = thegn_svc::git::native_diff_memo_hits();
                let rows = gix.diff_files(loc, "HEAD").unwrap();
                assert!(thegn_svc::git::native_diff_memo_hits() > before);
                black_box(rows)
            })
        });
        unsafe {
            match &original_path {
                Some(path) => std::env::set_var("PATH", path),
                None => std::env::remove_var("PATH"),
            }
        }
        operations.bench_function(BenchmarkId::new("numstat/cli_warm", name), |b| {
            b.iter(|| black_box(CliGit.diff_files(loc, "HEAD").unwrap()))
        });

        operations.bench_function(BenchmarkId::new("numstat/cold_paired", name), |b| {
            b.iter_custom(|iterations| {
                let mut native_total = std::time::Duration::ZERO;
                let mut cli_total = std::time::Duration::ZERO;
                for _ in 0..iterations {
                    // Both backends see this exact HEAD and the same edits.
                    let sample = build_fixture(&dataset);
                    let sample_loc = &sample.worktrees[0];
                    let sample_bin = sample.dir.path().join("empty-bin");
                    std::fs::create_dir(&sample_bin).unwrap();
                    unsafe { std::env::set_var("PATH", &sample_bin) };
                    let started = std::time::Instant::now();
                    black_box(gix.diff_files(sample_loc, "HEAD").unwrap());
                    native_total += started.elapsed();
                    unsafe {
                        match &original_path {
                            Some(path) => std::env::set_var("PATH", path),
                            None => std::env::remove_var("PATH"),
                        }
                    }
                    let started = std::time::Instant::now();
                    black_box(CliGit.diff_files(sample_loc, "HEAD").unwrap());
                    cli_total += started.elapsed();
                }
                eprintln!(
                    "paired cold numstat {name}: native={:.3}ms/sample \
                     cli={:.3}ms/sample ({iterations} pairs)",
                    native_total.as_secs_f64() * 1_000.0 / iterations as f64,
                    cli_total.as_secs_f64() * 1_000.0 / iterations as f64,
                );
                native_total + cli_total
            })
        });
    }
    operations.finish();
}

criterion_group!(benches, bench_git_hot);
criterion_main!(benches);
