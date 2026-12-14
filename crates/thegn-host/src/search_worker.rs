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

use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ignore::WalkBuilder;
use termwiz::terminal::TerminalWaker;
use tokio::sync::mpsc::UnboundedSender;

use thegn_core::search_replace::{Match, Matcher, SearchSpec, WalkFilter, scan_content};

/// How many matches to accumulate before flushing a batch to the loop.
const BATCH: usize = 64;
/// Skip files larger than this — search & replace is textual; a huge blob is
/// almost always a binary/artifact and would balloon memory.
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// A NUL in this prefix window ⇒ treat the file as binary and skip it.
const BINARY_SNIFF: usize = 8_192;

fn read_bounded(mut reader: impl Read) -> std::io::Result<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    reader
        .by_ref()
        .take(MAX_FILE_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        Ok(None)
    } else {
        Ok(Some(bytes))
    }
}

/// One streamed batch of results, tagged with the generation it belongs to.
pub struct SearchBatch {
    pub sg: u64,
    pub matches: Vec<Match>,
    /// This is the final batch for `sg`.
    pub done: bool,
    /// The result cap was hit — more matches exist than are shown.
    pub truncated: bool,
    /// Filesystem walk or file-read errors encountered in this search.
    pub skipped_errors: usize,
}

/// Walk `root` honoring `filter`, invoking `on_file(rel, content)` for each
/// selected, readable, text file. `on_file` returns `false` to stop the walk;
/// `cancelled` is polled between files so a superseded search stops early.
fn walk<F, C>(root: &Path, filter: &WalkFilter, on_file: F, cancelled: C) -> usize
where
    F: FnMut(String, String) -> bool,
    C: Fn() -> bool,
{
    walk_with_open(
        root,
        filter,
        on_file,
        cancelled,
        |path: &Path| std::fs::File::open(path),
    )
}

fn walk_with_open<F, C, O>(
    root: &Path,
    filter: &WalkFilter,
    mut on_file: F,
    cancelled: C,
    mut open_file: O,
) -> usize
where
    F: FnMut(String, String) -> bool,
    C: Fn() -> bool,
    O: FnMut(&Path) -> std::io::Result<std::fs::File>,
{
    let mut skipped_errors = 0usize;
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
            return skipped_errors;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                skipped_errors = skipped_errors.saturating_add(1);
                continue;
            }
        };
        // Only regular files: with follow_links(false), a symlink's file_type is
        // the symlink itself, so `is_file()` is false — symlinks are skipped.
        match entry.file_type() {
            Some(file_type) if file_type.is_file() => {}
            Some(_) | None => continue,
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
        let file = match open_file(path) {
            Ok(file) => file,
            Err(_) => {
                skipped_errors = skipped_errors.saturating_add(1);
                continue;
            }
        };
        if file
            .metadata()
            .map(|metadata| metadata.len() > MAX_FILE_BYTES)
            .unwrap_or(false)
        {
            continue;
        }
        let bytes = match read_bounded(file) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => continue,
            Err(_) => {
                skipped_errors = skipped_errors.saturating_add(1);
                continue;
            }
        };
        // Binary sniff.
        if bytes.iter().take(BINARY_SNIFF).any(|&b| b == 0) {
            continue;
        }
        let Ok(content) = String::from_utf8(bytes) else {
            continue;
        };
        if !on_file(rel, content) {
            return skipped_errors;
        }
    }
    skipped_errors
}

/// Synchronous walk+scan for the CLI. Returns
/// `(matches, truncated, skipped_errors)`; an invalid regex is a caller-visible
/// error. Blocking.
pub fn search_collect(
    root: &Path,
    spec: &SearchSpec,
    filter: &WalkFilter,
    max_results: usize,
) -> Result<(Vec<Match>, bool, usize), String> {
    let matcher = Matcher::build(spec)?;
    let mut all: Vec<Match> = Vec::new();
    let mut truncated = false;
    let skipped_errors = walk(
        root,
        filter,
        |rel, content| {
            let remaining = if max_results == 0 {
                0
            } else {
                max_results.saturating_sub(all.len())
            };
            // Keep scanning after exactly filling the cap. Ask for one
            // sentinel hit so truncation means a match was actually omitted.
            let scan_limit = if max_results == 0 {
                0
            } else {
                remaining.saturating_add(1)
            };
            let mut hits = scan_content(&rel, &content, &matcher, scan_limit);
            if max_results != 0 && hits.len() > remaining {
                hits.truncate(remaining);
                truncated = true;
            }
            all.extend(hits);
            !truncated
        },
        || false,
    );
    if max_results != 0 && all.len() > max_results {
        all.truncate(max_results);
        truncated = true;
    }
    Ok((all, truncated, skipped_errors))
}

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
                    skipped_errors: 0,
                });
                let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
                return;
            }
        };
        let is_stale = || current.load(Ordering::Acquire) != sg;
        let mut batch: Vec<Match> = Vec::new();
        let mut total = 0usize;
        let mut truncated = false;

        let skipped_errors = walk(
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
                let scan_limit = if max_results == 0 {
                    0
                } else {
                    remaining.saturating_add(1)
                };
                let mut hits = scan_content(&rel, &content, &matcher, scan_limit);
                if max_results != 0 && hits.len() > remaining {
                    hits.truncate(remaining);
                    truncated = true;
                }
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
                            skipped_errors: 0,
                        })
                        .is_err()
                    {
                        return false; // receiver gone
                    }
                    let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
                }
                !truncated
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
            skipped_errors,
        });
        let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
    });
}

#[cfg(test)]
mod collect_tests {
    use super::search_collect;
    use thegn_core::search_replace::{SearchMode, SearchSpec, WalkFilter};

    #[test]
    fn search_collect_finds_an_extra_hit_in_a_later_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hit\n").unwrap();
        std::fs::write(dir.path().join("b.txt"), "hit\n").unwrap();
        let spec = SearchSpec {
            query: "hit".into(),
            mode: SearchMode::Literal,
            case_sensitive: true,
            whole_word: false,
        };
        let filter = WalkFilter {
            include_globs: Vec::new(),
            exclude_globs: Vec::new(),
            respect_gitignore: false,
            include_hidden: false,
        };

        let (matches, truncated, _) = search_collect(dir.path(), &spec, &filter, 1).unwrap();
        assert_eq!(matches.len(), 1);
        assert!(truncated, "the second file has a discarded hit");
    }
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
        let (matches, truncated, _) =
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
        let (matches, truncated, _) =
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
        let (matches, _, _) = search_collect(&root, &spec("foo"), &WalkFilter::default(), 0).unwrap();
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
        let (matches, _, _) = search_collect(&root, &spec("foo"), &filter, 0).unwrap();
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

    #[test]
    fn collect_reports_walk_errors() {
        let parent = tmpdir();
        let root = parent.join("missing-root");
        let (_, _, skipped_errors) =
            search_collect(&root, &spec("foo"), &WalkFilter::default(), 0).unwrap();
        assert!(skipped_errors > 0);
        std::fs::remove_dir_all(&parent).ok(); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn collect_reports_file_open_errors_and_keeps_other_matches() {
        let root = tmpdir();
        std::fs::write(root.join("unreadable.txt"), "hit\n").unwrap();
        std::fs::write(root.join("readable.txt"), "hit\n").unwrap();
        let matcher = Matcher::build(&spec("hit")).unwrap();
        let mut matches = Vec::new();
        let skipped_errors = walk_with_open(
            &root,
            &WalkFilter::default(),
            |rel, content| {
                matches.extend(scan_content(&rel, &content, &matcher, 0));
                true
            },
            || false,
            |path| {
                if path
                    .file_name()
                    .is_some_and(|name| name == "unreadable.txt")
                {
                    Err(std::io::Error::other("injected open failure"))
                } else {
                    std::fs::File::open(path)
                }
            },
        );
        assert_eq!(skipped_errors, 1);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].path, "readable.txt");
        std::fs::remove_dir_all(&root).ok(); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn bounded_read_stops_after_the_overflow_byte() {
        struct GrowingReader {
            remaining: u64,
            consumed: u64,
        }

        impl std::io::Read for GrowingReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = (self.remaining as usize).min(buf.len());
                buf[..n].fill(b'x');
                self.remaining -= n as u64;
                self.consumed += n as u64;
                Ok(n)
            }
        }

        let mut reader = GrowingReader {
            remaining: MAX_FILE_BYTES + 1024,
            consumed: 0,
        };
        assert!(read_bounded(&mut reader).unwrap().is_none());
        assert_eq!(reader.consumed, MAX_FILE_BYTES + 1);
    }
}
