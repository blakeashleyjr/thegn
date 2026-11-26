//! The workspace search worker (THE-5): off the event loop, streamed in bounded
//! batches, and cancellable via a shared generation token.
//!
//! [`spawn_search`] runs the whole walk+scan inside `spawn_blocking`, sends
//! bounded [`SearchBatch`]es over an unbounded channel, and pulses the
//! `TerminalWaker` per batch — the 0%-idle streaming pattern. It observes
//! cancellation **between files** by comparing its own generation to the shared
//! `current` token, so an abandoned search (the query was edited, or the overlay
//! closed) stops consuming CPU at the next file boundary rather than running to
//! completion. The overlay additionally discards any stale-generation batch at
//! the drain.
//!
//! [`search_collect`] is the synchronous sibling the CLI uses (same walk+scan,
//! no channel).
//!
//! File selection is the `ignore` crate walker: `.git/` is always excluded, and
//! symlinks are never followed (no escape out of the worktree). Globs and the
//! gitignore/hidden toggles come from [`WalkFilter`].

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ignore::WalkBuilder;
use termwiz::terminal::TerminalWaker;
use tokio::sync::mpsc::UnboundedSender;

use thegn_core::search_replace::{
    Match, Matcher, SearchSpec, WalkFilter, scan_content, scan_content_capped,
};

/// How many matches to accumulate before flushing a batch to the loop.
const BATCH: usize = 64;
/// Skip files larger than this — search & replace is textual; a huge blob is
/// almost always a binary/artifact and would balloon memory.
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// A NUL in this prefix window ⇒ treat the file as binary and skip it.
const BINARY_SNIFF: usize = 8_192;

/// One streamed batch of results, tagged with the generation it belongs to.
pub struct SearchBatch {
    pub sg: u64,
    pub matches: Vec<Match>,
    /// This is the final batch for `sg`.
    pub done: bool,
    /// The result cap was hit — more matches exist than are shown.
    pub truncated: bool,
}

/// Walk `root` honoring `filter`, invoking `on_file(rel, content)` for each
/// selected, readable, text file. `on_file` returns `false` to stop the walk;
/// `cancelled` is polled between files so a superseded search stops early.
fn walk<F, C>(root: &Path, filter: &WalkFilter, mut on_file: F, cancelled: C)
where
    F: FnMut(String, String) -> bool,
    C: Fn() -> bool,
{
    walk_capped(root, filter, MAX_FILE_BYTES, &mut on_file, cancelled);
}

/// [`walk`] with the per-file size cap chosen by the caller (the daemon's
/// remote-facing search reads far less than the interactive overlay does).
fn walk_capped<F, C>(
    root: &Path,
    filter: &WalkFilter,
    max_file_bytes: u64,
    mut on_file: F,
    cancelled: C,
) where
    F: FnMut(String, String) -> bool,
    C: Fn() -> bool,
{
    let walker = WalkBuilder::new(root)
        // `hidden(true)` means *skip* hidden entries.
        .hidden(!filter.include_hidden)
        .git_ignore(filter.respect_gitignore)
        .git_global(filter.respect_gitignore)
        .git_exclude(filter.respect_gitignore)
        .ignore(filter.respect_gitignore)
        .parents(filter.respect_gitignore)
        // Never follow symlinks — a link out of the worktree is not descended.
        .follow_links(false)
        // `.git/` is always excluded, even with include_hidden.
        .filter_entry(|e| e.file_name() != std::ffi::OsStr::new(".git"))
        .build();

    for entry in walker {
        if cancelled() {
            return;
        }
        let Ok(entry) = entry else { continue };
        // Only regular files: with follow_links(false), a symlink's file_type is
        // the symlink itself, so `is_file()` is false — symlinks are skipped.
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let path = entry.path();
        let Ok(relp) = path.strip_prefix(root) else {
            continue;
        };
        let rel = relp.to_string_lossy().replace('\\', "/");
        if !filter.path_selected(&rel) {
            continue;
        }
        // Size cap.
        if let Ok(meta) = entry.metadata()
            && meta.len() > max_file_bytes
        {
            continue;
        }
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        // Binary sniff.
        if bytes.iter().take(BINARY_SNIFF).any(|&b| b == 0) {
            continue;
        }
        let Ok(content) = String::from_utf8(bytes) else {
            continue;
        };
        if !on_file(rel, content) {
            return;
        }
    }
}

/// Synchronous walk+scan for the CLI. Returns `(matches, truncated)`; an invalid
/// regex is a caller-visible error. Blocking.
pub fn search_collect(
    root: &Path,
    spec: &SearchSpec,
    filter: &WalkFilter,
    max_results: usize,
) -> Result<(Vec<Match>, bool), String> {
    search_collect_cancellable(root, spec, filter, max_results, || false)
}

/// Synchronous search with a caller-owned cancellation predicate. The daemon
/// binds it to the HTTP request lifetime so a disconnected client stops the
/// walk at the next file boundary.
pub fn search_collect_cancellable<C>(
    root: &Path,
    spec: &SearchSpec,
    filter: &WalkFilter,
    max_results: usize,
    cancelled: C,
) -> Result<(Vec<Match>, bool), String>
where
    C: Fn() -> bool,
{
    let matcher = Matcher::build(spec)?;
    let mut all: Vec<Match> = Vec::new();
    let mut truncated = false;
    walk(
        root,
        filter,
        |rel, content| {
            let remaining = if max_results == 0 {
                0
            } else {
                max_results.saturating_sub(all.len())
            };
            if max_results != 0 && remaining == 0 {
                truncated = true;
                return false;
            }
            let hits = scan_content(&rel, &content, &matcher, remaining);
            all.extend(hits);
            if max_results != 0 && all.len() >= max_results {
                truncated = true;
                return false;
            }
            true
        },
        cancelled,
    );
    if max_results != 0 && all.len() > max_results {
        all.truncate(max_results);
        truncated = true;
    }
    Ok((all, truncated))
}

/// Resource bounds for a search whose caller is a remote client. Every bound
/// is a hard stop, never a hint: a search that hits one returns what it has
/// with `truncated` set and never keeps walking.
#[derive(Debug, Clone, Copy)]
pub struct BoundedSearch {
    /// Stop after this many matches.
    pub max_results: usize,
    /// Stop once the accumulated match text (clipped line + captures) passes
    /// this many bytes; checked after every file.
    pub max_match_bytes: usize,
    /// Skip files larger than this.
    pub max_file_bytes: u64,
    /// Longest `line_text` a hit carries.
    pub line_cap: usize,
}

/// What [`search_collect_bounded`] found.
#[derive(Debug, Default)]
pub struct BoundedOutcome {
    pub matches: Vec<Match>,
    /// SHA-256 of the exact bytes each hit file was scanned from, by relative
    /// path: a replacement plan binds these, so the plan describes the same
    /// bytes the matches were computed from (not a second read of the file).
    pub file_digests: std::collections::BTreeMap<String, [u8; 32]>,
    /// A bound was hit: more matches may exist than are returned.
    pub truncated: bool,
}

/// Synchronous walk+scan with hard resource bounds, for the daemon's remote
/// search routes. `cancelled` is polled between files (it carries both the
/// client-went-away flag and the wall-clock deadline).
pub fn search_collect_bounded<C>(
    root: &Path,
    spec: &SearchSpec,
    filter: &WalkFilter,
    bounds: BoundedSearch,
    cancelled: C,
) -> Result<BoundedOutcome, String>
where
    C: Fn() -> bool,
{
    use sha2::{Digest, Sha256};
    let matcher = Matcher::build(spec)?;
    // Every capture group copies its text into every match: bound the fan-out
    // so a pattern cannot multiply a long match by a thousand groups.
    if matcher.capture_groups() > MAX_CAPTURE_GROUPS {
        return Err(format!(
            "regex has {} capture groups; at most {MAX_CAPTURE_GROUPS} are allowed",
            matcher.capture_groups()
        ));
    }
    let mut out = BoundedOutcome::default();
    let mut bytes = 0usize;
    walk_capped(
        root,
        filter,
        bounds.max_file_bytes,
        |rel, content| {
            let remaining = bounds.max_results.saturating_sub(out.matches.len());
            if remaining == 0 {
                out.truncated = true;
                return false;
            }
            let hits = scan_content_capped(&rel, &content, &matcher, remaining, bounds.line_cap);
            if !hits.is_empty() {
                out.file_digests
                    .insert(rel, Sha256::digest(content.as_bytes()).into());
                bytes = bytes.saturating_add(
                    hits.iter()
                        .map(|m| {
                            m.line_text.len() + m.captures.iter().map(String::len).sum::<usize>()
                        })
                        .sum::<usize>(),
                );
                out.matches.extend(hits);
            }
            if out.matches.len() >= bounds.max_results || bytes > bounds.max_match_bytes {
                out.truncated = true;
                return false;
            }
            true
        },
        cancelled,
    );
    Ok(out)
}

/// Most capture groups a remote-facing regex may record per match.
pub const MAX_CAPTURE_GROUPS: usize = 16;

/// Spawn the streamed, cancellable search worker (the overlay path). `sg` is
/// this search's generation; `current` is the shared token the overlay bumps on
/// every query/option edit — the worker stops as soon as they differ.
#[allow(clippy::too_many_arguments)]
pub fn spawn_search(
    root: std::path::PathBuf,
    spec: SearchSpec,
    filter: WalkFilter,
    sg: u64,
    current: Arc<AtomicU64>,
    max_results: usize,
    tx: UnboundedSender<SearchBatch>,
    waker: TerminalWaker,
) {
    tokio::task::spawn_blocking(move || {
        let matcher = match Matcher::build(&spec) {
            Ok(m) => m,
            Err(_) => {
                // An invalid spec shouldn't reach here (the overlay validates),
                // but never leave the spinner hanging: signal an empty done.
                // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
                let _ = tx.send(SearchBatch {
                    sg,
                    matches: Vec::new(),
                    done: true,
                    truncated: false,
                });
                let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
                return;
            }
        };
        let is_stale = || current.load(Ordering::Acquire) != sg;
        let mut batch: Vec<Match> = Vec::new();
        let mut total = 0usize;
        let mut truncated = false;

        walk(
            &root,
            &filter,
            |rel, content| {
                if is_stale() {
                    return false;
                }
                let remaining = if max_results == 0 {
                    0
                } else {
                    max_results.saturating_sub(total)
                };
                if max_results != 0 && remaining == 0 {
                    truncated = true;
                    return false;
                }
                let hits = scan_content(&rel, &content, &matcher, remaining);
                total += hits.len();
                batch.extend(hits);
                if batch.len() >= BATCH {
                    let b = std::mem::take(&mut batch);
                    if tx
                        .send(SearchBatch {
                            sg,
                            matches: b,
                            done: false,
                            truncated: false,
                        })
                        .is_err()
                    {
                        return false; // receiver gone
                    }
                    let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
                }
                if max_results != 0 && total >= max_results {
                    truncated = true;
                    return false;
                }
                true
            },
            is_stale,
        );

        // Don't emit a terminal `done` for a superseded search — the newer
        // generation owns the surface now.
        if is_stale() {
            return;
        }
        // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
        let _ = tx.send(SearchBatch {
            sg,
            matches: std::mem::take(&mut batch),
            done: true,
            truncated,
        });
        let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::search_replace::SearchMode;

    fn spec(q: &str) -> SearchSpec {
        SearchSpec {
            query: q.into(),
            mode: SearchMode::Literal,
            case_sensitive: false,
            whole_word: false,
        }
    }

    fn tmpdir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!(
            "thegn-sw-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn collect_finds_matches_and_excludes_git() {
        let root = tmpdir();
        std::fs::write(root.join("a.txt"), "hello foo\nfoo again\n").unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git").join("config"), "foo secret\n").unwrap();
        let (matches, truncated) =
            search_collect(&root, &spec("foo"), &WalkFilter::default(), 0).unwrap();
        // Two hits in a.txt; nothing from `.git/`.
        assert_eq!(matches.len(), 2);
        assert!(matches.iter().all(|m| m.path == "a.txt"));
        assert!(!truncated);
        std::fs::remove_dir_all(&root).ok(); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn collect_truncates_at_max() {
        let root = tmpdir();
        std::fs::write(root.join("a.txt"), "x x x x x\n").unwrap();
        let (matches, truncated) =
            search_collect(&root, &spec("x"), &WalkFilter::default(), 2).unwrap();
        assert_eq!(matches.len(), 2);
        assert!(truncated);
        std::fs::remove_dir_all(&root).ok(); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn collect_skips_binary() {
        let root = tmpdir();
        std::fs::write(root.join("bin"), b"foo\x00\x01bar").unwrap();
        std::fs::write(root.join("txt"), "foo\n").unwrap();
        let (matches, _) = search_collect(&root, &spec("foo"), &WalkFilter::default(), 0).unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].path, "txt");
        std::fs::remove_dir_all(&root).ok(); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn collect_glob_include_exclude() {
        let root = tmpdir();
        std::fs::write(root.join("a.rs"), "foo\n").unwrap();
        std::fs::write(root.join("a.md"), "foo\n").unwrap();
        let filter = WalkFilter {
            include_globs: vec!["*.rs".into()],
            ..WalkFilter::default()
        };
        let (matches, _) = search_collect(&root, &spec("foo"), &filter, 0).unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].path, "a.rs");
        std::fs::remove_dir_all(&root).ok(); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn collect_invalid_regex_errors() {
        let root = tmpdir();
        let bad = SearchSpec {
            query: "(".into(),
            mode: SearchMode::Regex,
            case_sensitive: true,
            whole_word: false,
        };
        assert!(search_collect(&root, &bad, &WalkFilter::default(), 0).is_err());
        std::fs::remove_dir_all(&root).ok(); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    fn bounds() -> BoundedSearch {
        BoundedSearch {
            max_results: 50,
            max_match_bytes: 1 << 20,
            max_file_bytes: 1 << 20,
            line_cap: 16,
        }
    }

    #[test]
    fn bounded_search_clips_previews_and_digests_the_scanned_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let long = format!("{}needle", "y".repeat(200));
        std::fs::write(dir.path().join("a.txt"), &long).unwrap();
        let out = search_collect_bounded(
            dir.path(),
            &spec("needle"),
            &WalkFilter::default(),
            bounds(),
            || false,
        )
        .unwrap();
        assert_eq!(out.matches.len(), 1);
        assert_eq!(out.matches[0].line_text.len(), 16);
        assert_eq!(out.matches[0].byte_start, 200);
        assert!(!out.truncated);
        use sha2::{Digest, Sha256};
        let want: [u8; 32] = Sha256::digest(long.as_bytes()).into();
        assert_eq!(out.file_digests["a.txt"], want);
    }

    #[test]
    fn bounded_search_stops_on_results_bytes_file_size_and_cancel() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "x ".repeat(500)).unwrap();
        let out = search_collect_bounded(
            dir.path(),
            &spec("x"),
            &WalkFilter::default(),
            bounds(),
            || false,
        )
        .unwrap();
        assert_eq!(out.matches.len(), 50);
        assert!(out.truncated);

        // A byte budget smaller than one file's hits stops after that file.
        let tight = BoundedSearch {
            max_match_bytes: 8,
            ..bounds()
        };
        let out = search_collect_bounded(
            dir.path(),
            &spec("x"),
            &WalkFilter::default(),
            tight,
            || false,
        )
        .unwrap();
        assert!(out.truncated);

        // A file over the size cap is skipped, not read.
        let small = BoundedSearch {
            max_file_bytes: 10,
            ..bounds()
        };
        let out = search_collect_bounded(
            dir.path(),
            &spec("x"),
            &WalkFilter::default(),
            small,
            || false,
        )
        .unwrap();
        assert!(out.matches.is_empty() && !out.truncated);

        // A cancelled search reads nothing.
        let out = search_collect_bounded(
            dir.path(),
            &spec("x"),
            &WalkFilter::default(),
            bounds(),
            || true,
        )
        .unwrap();
        assert!(out.matches.is_empty());
    }

    #[test]
    fn bounded_regex_with_too_many_capture_groups_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let many = "(a)".repeat(MAX_CAPTURE_GROUPS + 1);
        let spec = SearchSpec {
            query: many,
            mode: SearchMode::Regex,
            case_sensitive: true,
            whole_word: false,
        };
        let err =
            search_collect_bounded(dir.path(), &spec, &WalkFilter::default(), bounds(), || {
                false
            })
            .unwrap_err();
        assert!(err.contains("capture groups"), "{err}");
    }

    #[test]
    fn bounded_search_never_follows_a_symlink_out_of_the_tree() {
        if !crate::platform::test_symlink_supported() {
            return;
        }
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "needle\n").unwrap();
        let dir = tempfile::tempdir().unwrap();
        crate::platform::test_symlink(outside.path(), &dir.path().join("link")).unwrap();
        crate::platform::test_symlink(
            &outside.path().join("secret.txt"),
            &dir.path().join("file-link"),
        )
        .unwrap();
        let out = search_collect_bounded(
            dir.path(),
            &spec("needle"),
            &WalkFilter::default(),
            bounds(),
            || false,
        )
        .unwrap();
        assert!(out.matches.is_empty(), "{:?}", out.matches);
    }
}
