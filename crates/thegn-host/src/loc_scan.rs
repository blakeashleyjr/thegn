//! The `tokei` walk behind the bottom-bar `LOC` chip: turn a worktree path into
//! a per-language [`LocReport`]. Lives off the hydration god-file; the caller is
//! `measure::loc`, which owns the DB cache and the scheduling around it. tokei
//! walks the whole tree, so this runs on the background measurement lane and
//! must never be called on the loop or on the interactive hydration lane.

use std::path::Path;
use std::sync::LazyLock;

use rayon::ThreadPool;
use thegn_core::loc::{LocLang, LocReport};

static LOC_POOL: LazyLock<Option<ThreadPool>> = LazyLock::new(|| {
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    match rayon::ThreadPoolBuilder::new()
        .num_threads(loc_pool_threads(cpus))
        .thread_name(|index| format!("thegn-loc-{index}"))
        .start_handler(|_| {
            crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
        })
        .build()
    {
        Ok(pool) => Some(pool),
        Err(error) => {
            tracing::debug!(target: "thegn::measure", %error, "could not build LOC rayon pool; using caller thread");
            None
        }
    }
});

/// Tokei threads: an eighth of the CPUs, at most two. Counting is a background
/// prefetch (only the active worktree's count is ever shown), so it must never
/// compete with the foreground for more than two cores.
pub(crate) fn loc_pool_threads(cpus: usize) -> usize {
    (cpus / 8).clamp(1, 2)
}

fn run_in_loc_pool<R: Send>(f: impl FnOnce() -> R + Send) -> R {
    match LOC_POOL.as_ref() {
        Some(pool) => pool.install(f),
        None => f(),
    }
}

/// Result of one filesystem count. A partial report is useful for diagnostics,
/// but must never be published as a fresh complete cache row.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ScanOutcome {
    /// The root is absent or is not a directory.
    Unavailable,
    /// No language parse failure was surfaced by Tokei. `None` means there was
    /// nothing measurable. Tokei's ignore walker logs directory errors and does
    /// not expose them in `Languages`, so this is not a certification that every
    /// directory was traversed; that observability gap remains explicit here.
    Complete(Option<LocReport>),
    /// Tokei parsed some data but marked at least one language inaccurate.
    /// The report is retained only for tests/diagnostics; callers must not cache it.
    Incomplete(LocReport),
}

/// Count lines under `path` with tokei and fold into a sorted [`LocReport`].
/// Doc strings count as comments (matching the previous behavior).
///
/// `Unavailable` when `path` isn't a readable directory, and `Complete(None)`
/// when the walk finds nothing countable. Without that distinction tokei on a
/// missing or remote path returned a default report and the bottom bar rendered
/// a confident `0 LOC` — the chip must hide instead of asserting an empty tree.
pub(crate) fn scan(path: &Path) -> ScanOutcome {
    let boundaries = path
        .join(".gitmodules")
        .is_file()
        .then(|| {
            std::fs::read_to_string(path.join(".gitmodules"))
                .ok()
                .and_then(|text| thegn_core::submodule::parse_gitmodules_loc_boundaries(&text).ok())
        })
        .flatten()
        .unwrap_or_default();
    scan_excluding(path, &boundaries)
}

/// Count a worktree while excluding each normalized submodule directory and
/// all of its descendants. The boundary list is repository-relative and is
/// compared component-wise by the core helper before it is joined to root.
pub(crate) fn scan_excluding(path: &Path, submodule_paths: &[String]) -> ScanOutcome {
    if !path.is_dir() {
        return ScanOutcome::Unavailable;
    }
    // Prune boundary paths using native components before handing the remaining
    // roots to Tokei. Glob strings cannot represent non-UTF-8 Unix components,
    // and globset's separator normalization makes native Windows paths brittle.
    let root = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let boundaries: Vec<std::path::PathBuf> = submodule_paths
        .iter()
        .map(|candidate| candidate.trim())
        .filter(|candidate| thegn_core::submodule::validate_submodule_path(candidate).is_ok())
        .map(std::path::PathBuf::from)
        .collect();
    let roots = scan_roots_excluding(&root, &boundaries);
    let mut languages = tokei::Languages::new();
    let config = tokei::Config {
        treat_doc_strings_as_comments: Some(true),
        ..Default::default()
    };
    run_in_loc_pool(|| languages.get_statistics(&roots, &[], &config));
    outcome_from_languages(&languages)
}

/// Return Tokei roots that cannot contain any submodule boundary. Only parents
/// of boundaries are descended; all other paths retain Tokei's normal ignore
/// handling. Equality and prefix checks are native path-component operations.
///
/// A walker never filters the roots it is handed, so each descended level is
/// listed through the same hidden/gitignore/`.tokeignore` rules Tokei applies
/// below a root. A plain `read_dir` here made `.git/` and a gitignored
/// `target/` explicit roots, walked in full on every count.
fn scan_roots_excluding(root: &Path, boundaries: &[std::path::PathBuf]) -> Vec<std::path::PathBuf> {
    fn visit(
        root: &Path,
        relative: &Path,
        boundaries: &[std::path::PathBuf],
        roots: &mut Vec<std::path::PathBuf>,
    ) {
        let directory = root.join(relative);
        let entries = ignore::WalkBuilder::new(&directory)
            .max_depth(Some(1))
            .add_custom_ignore_filename(".tokeignore")
            .build()
            .flatten()
            .filter(|entry| entry.depth() == 1);
        for entry in entries {
            let name = entry.file_name().to_os_string();
            let child = relative.join(name);
            if boundaries.iter().any(|boundary| boundary == &child) {
                continue;
            }
            if boundaries
                .iter()
                .any(|boundary| boundary.starts_with(&child))
            {
                if entry.file_type().is_some_and(|kind| kind.is_dir()) {
                    visit(root, &child, boundaries, roots);
                } else {
                    roots.push(entry.path().to_path_buf());
                }
            } else {
                roots.push(entry.path().to_path_buf());
            }
        }
    }

    if boundaries.is_empty() {
        return vec![root.to_path_buf()];
    }
    let mut roots = Vec::new();
    visit(root, Path::new(""), boundaries, &mut roots);
    roots
}

/// Convert Tokei's aggregate while retaining its completeness marker. A
/// language can be marked inaccurate after every attempted file read failed,
/// leaving no positive line count to survive the row filter.
fn outcome_from_languages(languages: &tokei::Languages) -> ScanOutcome {
    // Check this before filtering zero-line languages.
    let incomplete = languages.iter().any(|(_, lang)| lang.inaccurate);
    let langs: Vec<LocLang> = languages
        .iter()
        .filter(|(_, lang)| lang.lines() > 0)
        .map(|(ty, lang)| LocLang {
            name: ty.name().to_string(),
            files: lang.reports.len(),
            lines: lang.lines(),
            code: lang.code,
            comments: lang.comments,
            blanks: lang.blanks,
        })
        .collect();
    let report = LocReport::from_langs(langs);
    if incomplete {
        ScanOutcome::Incomplete(report)
    } else {
        ScanOutcome::Complete(report.is_measurable().then_some(report))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rayon::prelude::*;

    #[test]
    fn loc_pool_is_small_and_never_zero() {
        for (cpus, want) in [(1, 1), (4, 1), (8, 1), (16, 2), (24, 2), (64, 2), (128, 2)] {
            assert_eq!(loc_pool_threads(cpus), want, "cpus={cpus}");
        }
    }

    #[test]
    fn loc_pool_work_runs_on_named_pool_threads() {
        let names = run_in_loc_pool(|| {
            (0..64)
                .into_par_iter()
                .map(|_| std::thread::current().name().map(str::to_owned))
                .collect::<Vec<_>>()
        });
        assert!(
            names.iter().all(|name| name
                .as_deref()
                .is_some_and(|name| name.starts_with("thegn-loc-"))),
            "unexpected worker names: {names:?}"
        );
    }

    #[test]
    fn scans_this_crate_and_detects_rust() {
        // Scan this crate's own `src/` — a real tree that always has Rust.
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let ScanOutcome::Complete(Some(report)) = scan(&src) else {
            panic!("this crate's src/ is countable");
        };
        assert!(report.total_code > 0, "expected some code lines");
        let rust = report.langs.iter().find(|l| l.name == "Rust");
        let rust = rust.expect("Rust should be detected");
        assert!(rust.files > 0 && rust.code > 0);
        // Totals are consistent with the per-language rows.
        assert_eq!(
            report.total_code,
            report.langs.iter().map(|l| l.code).sum::<usize>()
        );
    }

    /// The "0 LOC" bug: a path that isn't there must yield nothing to render,
    /// not a zeroed report the chip would print as a real count.
    #[test]
    fn a_missing_or_empty_path_is_not_measurable() {
        let missing = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("no-such-dir");
        assert_eq!(scan(&missing), ScanOutcome::Unavailable);

        // A file, not a directory.
        let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        assert_eq!(scan(&file), ScanOutcome::Unavailable);

        // A real but empty directory has nothing countable in it.
        let empty = std::env::temp_dir().join(format!("tg-loc-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&empty); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
        std::fs::create_dir_all(&empty).unwrap();
        assert_eq!(scan(&empty), ScanOutcome::Complete(None));
        let _ = std::fs::remove_dir_all(&empty); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn scan_excludes_submodule_source_but_keeps_superproject_source() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::create_dir_all(dir.path().join("vendor/lib/src")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(
            dir.path().join("vendor/lib/src/lib.rs"),
            "fn vendored() {}\n",
        )
        .unwrap();

        let ScanOutcome::Complete(Some(report)) =
            scan_excluding(dir.path(), &["vendor/lib".into()])
        else {
            panic!("superproject source is countable");
        };
        assert_eq!(report.langs.iter().map(|lang| lang.files).sum::<usize>(), 1);
        assert!(report.total_code > 0);
    }

    /// A submodule boundary is a repository-relative path, not a basename: a
    /// submodule at `lib` must not also hide the superproject's `src/lib/`
    /// (nor a `vendor/lib` boundary an unrelated `x/vendor/lib`).
    #[test]
    fn scan_excludes_only_gitmodules_boundaries_with_native_paths() {
        // Not a hidden `.tmp*` name: the mirrored suffix below must stay
        // visible to the walker, which skips hidden directories.
        let dir = tempfile::Builder::new()
            .prefix("loc-scan")
            .tempdir()
            .unwrap();
        for (file, body) in [
            ("lib/sub.rs", "fn sub() {}\n"),
            ("src/lib/own.rs", "fn own() {}\nfn own2() {}\n"),
            ("vendor/lib/v.rs", "fn v() {}\n"),
            (
                "x/vendor/lib/keep.rs",
                "fn keep() {}\nfn keep2() {}\nfn keep3() {}\n",
            ),
            // A glob metacharacter in a boundary is a literal path component.
            ("ext[1]/e.rs", "fn excluded() {}\n"),
            (
                "ext1/keep.rs",
                "fn keep() {}\nfn keep2() {}\nfn keep3() {}\nfn keep4() {}\nfn keep5() {}\n",
            ),
        ] {
            let path = dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        // Recreate the walked root's absolute suffix below an unrelated
        // directory (for example `/tmp/wt/mirror/tmp/wt/lib`).
        #[cfg(unix)]
        {
            let repeated = dir
                .path()
                .join("mirror")
                .join(
                    dir.path()
                        .components()
                        .skip(1)
                        .collect::<std::path::PathBuf>(),
                )
                .join("lib/keep.rs");
            std::fs::create_dir_all(repeated.parent().unwrap()).unwrap();
            std::fs::write(
                repeated,
                "fn repeated() {}\nfn repeated2() {}\nfn repeated3() {}\nfn repeated4() {}\n",
            )
            .unwrap();
        }
        std::fs::write(
            dir.path().join(".gitmodules"),
            concat!(
                "[submodule \"root-lib\"]\npath = lib\nurl = example\n",
                "[submodule \"vendor-lib\"]\npath = vendor/lib\nurl = example\n",
                "[submodule \"literal-bracket\"]\npath = ext[1]\nurl = example\n",
            ),
        )
        .unwrap();
        let ScanOutcome::Complete(Some(report)) = scan(dir.path()) else {
            panic!("superproject source is countable");
        };
        assert_eq!(
            report.langs.iter().map(|lang| lang.files).sum::<usize>(),
            4,
            "only source outside exact .gitmodules boundaries is counted"
        );
        // own.rs 2 + x/vendor/lib/keep.rs 3 + ext1/keep.rs 5 + the mirrored
        // lib/keep.rs 4; a glob reading of `ext[1]` would swap ext1 (5) for ext[1] (1).
        #[cfg(unix)]
        assert_eq!(
            report.total_code, 14,
            "distinct line totals catch bracket glob errors"
        );
        #[cfg(windows)]
        assert_eq!(
            report.total_code, 14,
            "distinct line totals catch bracket glob errors"
        );
    }

    #[cfg(unix)]
    #[test]
    fn scan_excludes_submodule_beneath_non_utf8_root() {
        use std::os::unix::ffi::OsStrExt;

        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join(std::ffi::OsStr::from_bytes(b"wt-\xff"));
        std::fs::create_dir_all(root.join("vendor/lib")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join(".gitmodules"),
            "[submodule \"vendor\"]\npath = vendor/lib\nurl = example\n",
        )
        .unwrap();
        std::fs::write(root.join("vendor/lib/sub.rs"), "fn excluded() {}\n").unwrap();
        std::fs::write(root.join("src/keep.rs"), "fn kept() {}\nfn kept2() {}\n").unwrap();

        let ScanOutcome::Complete(Some(report)) = scan(&root) else {
            panic!("source outside the submodule is countable");
        };
        assert_eq!(report.total_code, 2);
        assert_eq!(report.langs.iter().map(|lang| lang.files).sum::<usize>(), 1);
    }

    /// Pruning around a submodule hands Tokei the boundary's siblings as
    /// explicit roots, and a walker never filters its own roots. So a repo
    /// with any submodule had its `.git/` object store and its gitignored
    /// `target/` walked (and counted) on every LOC refresh; the pruned scan
    /// must skip exactly what the unpruned walk skips.
    #[test]
    fn pruned_scan_skips_hidden_and_gitignored_siblings_of_a_boundary() {
        let dir = tempfile::Builder::new()
            .prefix("loc-scan")
            .tempdir()
            .unwrap();
        for (file, body) in [
            ("src/main.rs", "fn main() {}\n"),
            ("vendor/lib/v.rs", "fn v() {}\n"),
            (".git/hooks/h.rs", "fn hidden() {}\n"),
            ("target/debug/build/out.rs", "fn generated() {}\n"),
            ("vendor/cache/c.rs", "fn ignored_below() {}\n"),
        ] {
            let path = dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        std::fs::write(dir.path().join(".gitignore"), "/target\n").unwrap();
        std::fs::write(dir.path().join("vendor/.gitignore"), "cache/\n").unwrap();
        std::fs::write(
            dir.path().join(".gitmodules"),
            "[submodule \"lib\"]\npath = vendor/lib\nurl = example\n",
        )
        .unwrap();
        let ScanOutcome::Complete(Some(report)) = scan(dir.path()) else {
            panic!("superproject source is countable");
        };
        assert_eq!(
            report.langs.iter().map(|lang| lang.files).sum::<usize>(),
            1,
            "only src/main.rs: .git, gitignored target/ and vendor/cache stay unwalked"
        );
    }

    #[test]
    fn malformed_gitmodules_does_not_create_an_unsafe_boundary() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("vendor/lib")).unwrap();
        std::fs::write(
            dir.path().join(".gitmodules"),
            "[submodule \"lib\"]\npath = ../escape\nurl = x\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("vendor/lib/lib.rs"), "fn vendored() {}\n").unwrap();
        assert!(matches!(scan(dir.path()), ScanOutcome::Complete(Some(_))));
    }

    fn synthetic_language(code: usize, inaccurate: bool) -> tokei::Language {
        tokei::Language {
            code,
            reports: vec![tokei::Report::new("fixture.rs".into())],
            inaccurate,
            ..Default::default()
        }
    }

    #[test]
    fn inaccurate_positive_language_is_not_a_complete_report() {
        let mut languages = tokei::Languages::new();
        languages.insert(tokei::LanguageType::Rust, synthetic_language(4, false));
        languages.insert(tokei::LanguageType::Python, synthetic_language(2, true));

        // A valid count cannot make a report look fresh when another language
        // failed, even though the failed language has no usable row.
        let ScanOutcome::Incomplete(report) = outcome_from_languages(&languages) else {
            panic!("an inaccurate language must invalidate the report");
        };
        assert!(report.total_code > 0);
    }

    #[test]
    fn inaccurate_zero_line_language_is_seen_before_filtering() {
        let mut languages = tokei::Languages::new();
        languages.insert(tokei::LanguageType::Rust, synthetic_language(4, false));
        languages.insert(
            tokei::LanguageType::Python,
            tokei::Language {
                inaccurate: true,
                ..Default::default()
            },
        );
        let ScanOutcome::Incomplete(report) = outcome_from_languages(&languages) else {
            panic!("a zero-line inaccurate language must invalidate the report");
        };
        assert_eq!(
            report.langs.len(),
            1,
            "failed zero-line language has no row"
        );
    }

    /// On a non-root Unix test runner, an unreadable source file exercises the
    /// real Tokei parse-error path. Root can still read mode-000 files, so that
    /// environment is an explicit skip rather than a false failure.
    #[test]
    fn unreadable_source_is_not_published_as_complete() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("secret.rs");
        std::fs::write(&source, "fn secret() {}\n").unwrap();
        // The platform helper changes permissions and checks the boundary
        // independently of the scan result. A complete empty result is not
        // evidence that this test exercised a read failure: root can bypass
        // mode bits.
        if !crate::platform::test_make_unreadable(&source) {
            return;
        }
        let outcome = scan(dir.path());
        assert!(matches!(outcome, ScanOutcome::Incomplete(_)));
    }
}
