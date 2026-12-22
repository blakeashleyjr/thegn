//! Search across the panes this client holds: the TUI's `search-global`.
//!
//! The TUI searches the retained history of every pane of the active
//! worktree, ranks the newest lines first, and says which pane each line came
//! from. This client searches what it legitimately has: the scrollback and
//! screen its emulators hold for the panes it has opened (a pane in a tab
//! this client never showed has no history here, and the daemon has no verb
//! that searches a session's scrollback: `sessions.snapshot` is the current
//! screen only). Everything here is pure; gathering the text is the app's.

use std::collections::BinaryHeap;

use thegn_ui_core::PaneId;

/// Most hits listed (the TUI's `[search] max_results` default is larger; the
/// palette this renders in lists a screenful at a time).
pub const MAX_HITS: usize = 200;
/// Most lines read from one pane's history.
pub const MAX_LINES_PER_PANE: usize = 20_000;

/// Which panes contribute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// The focused pane alone.
    Pane,
    /// Every pane of the shown tab.
    Tab,
    /// Every pane of every tab of the shown worktree (the TUI's default for
    /// this action).
    Worktree,
}

impl Scope {
    /// The word the caption shows (the TUI's scope pill).
    pub fn label(self) -> &'static str {
        match self {
            Self::Pane => "pane",
            Self::Tab => "tab",
            Self::Worktree => "worktree",
        }
    }

    /// The next wider scope, wrapping from the widest to the narrowest.
    #[must_use]
    pub fn widen(self) -> Self {
        match self {
            Self::Pane => Self::Tab,
            Self::Tab => Self::Worktree,
            Self::Worktree => Self::Pane,
        }
    }

    /// The next narrower scope, wrapping from the narrowest to the widest.
    #[must_use]
    pub fn narrow(self) -> Self {
        match self {
            Self::Pane => Self::Worktree,
            Self::Tab => Self::Pane,
            Self::Worktree => Self::Tab,
        }
    }
}

/// One pane's history, oldest line first, with a lower-cased copy made once
/// (when the search opens, not per keystroke).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    /// The pane.
    pub pane: PaneId,
    /// Where it is, as a row says it (`tab 2 · bash`).
    pub label: String,
    /// Its lines.
    pub lines: Vec<String>,
    lower: Vec<String>,
}

impl Source {
    /// A source over `lines` (oldest first).
    pub fn new(pane: PaneId, label: String, lines: Vec<String>) -> Self {
        let lower = lines.iter().map(|l| l.to_lowercase()).collect();
        Self {
            pane,
            label,
            lines,
            lower,
        }
    }
}

/// One matching line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    /// The pane it is in.
    pub pane: PaneId,
    /// Where that pane is.
    pub label: String,
    /// The line, trimmed of trailing space.
    pub line: String,
    /// Lines between it and its pane's newest line (0 = the newest).
    pub from_tail: usize,
}

/// The lines of `sources` that contain `query` (all non-blank lines when it
/// is empty, so opening the search is useful before the first key), newest
/// first, at most `max`. Equal ages keep the sources' order. Smart case: a
/// query with an uppercase letter matches case-sensitively, any other ignores
/// case. Only the best `max` candidates are ever kept (a bounded heap), so a
/// query that matches everything costs no more memory than one that matches
/// 200 lines.
pub fn search(sources: &[Source], query: &str, max: usize) -> Vec<Hit> {
    if max == 0 {
        return Vec::new();
    }
    let query = query.trim();
    let sensitive = query.chars().any(char::is_uppercase);
    let needle = query.to_lowercase();
    // (from_tail, source order, line index): the largest is the worst kept.
    let mut best: BinaryHeap<(usize, usize, usize)> = BinaryHeap::with_capacity(max + 1);
    for (order, source) in sources.iter().enumerate() {
        let last = source.lines.len().saturating_sub(1);
        for (i, raw) in source.lines.iter().enumerate() {
            if raw.trim().is_empty() {
                continue;
            }
            let hit = query.is_empty()
                || if sensitive {
                    raw.contains(query)
                } else {
                    source.lower[i].contains(&needle)
                };
            if !hit {
                continue;
            }
            let key = (last - i, order, i);
            if best.len() < max {
                best.push(key);
            } else if best.peek().is_some_and(|worst| key < *worst) {
                best.pop();
                best.push(key);
            }
        }
    }
    best.into_sorted_vec()
        .into_iter()
        .map(|(from_tail, order, i)| {
            let source = &sources[order];
            Hit {
                pane: source.pane,
                label: source.label.clone(),
                line: source.lines[i].trim_end().to_string(),
                from_tail,
            }
        })
        .collect()
}

/// The caption beside the query: the scope, how many hits, how many of the
/// scope's panes were actually searched (a pane this window has not shown has
/// no text here), and the key that changes the scope.
pub fn caption(scope: Scope, hits: usize, searched: usize, panes: usize) -> String {
    format!(
        "{} · {hits} hits · {searched} of {panes} panes searched · Alt+S scope",
        scope.label()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(pane: PaneId, label: &str, lines: &[&str]) -> Source {
        Source::new(
            pane,
            label.into(),
            lines.iter().map(|l| (*l).to_string()).collect(),
        )
    }

    fn fixture() -> Vec<Source> {
        vec![
            source(
                1,
                "tab 1 · bash",
                &["cargo build", "error: linker failed", "", "$ "],
            ),
            source(2, "tab 2 · logs", &["Error: boom", "ok", "error again"]),
        ]
    }

    #[test]
    fn a_lowercase_query_ignores_case_and_newest_lines_come_first() {
        let hits = search(&fixture(), "error", 10);
        let got: Vec<(PaneId, &str, usize)> = hits
            .iter()
            .map(|h| (h.pane, h.line.as_str(), h.from_tail))
            .collect();
        assert_eq!(
            got,
            vec![
                (2, "error again", 0),
                (1, "error: linker failed", 2),
                (2, "Error: boom", 2),
            ],
            "ordered by distance from each pane's tail, ties in pane order"
        );
    }

    #[test]
    fn an_uppercase_letter_makes_the_query_case_sensitive() {
        let hits = search(&fixture(), "Error", 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, "Error: boom");
        assert_eq!(hits[0].label, "tab 2 · logs");
    }

    #[test]
    fn an_empty_query_lists_the_newest_non_blank_lines() {
        let hits = search(&fixture(), "", 3);
        assert_eq!(hits.len(), 3);
        assert_eq!(hits[0].line, "$");
        assert!(hits.iter().all(|h| !h.line.trim().is_empty()));
    }

    #[test]
    fn results_are_capped_and_a_query_with_no_match_is_empty() {
        assert_eq!(search(&fixture(), "e", 2).len(), 2);
        assert!(search(&fixture(), "zzz", 10).is_empty());
        assert!(search(&[], "x", 10).is_empty());
    }

    #[test]
    fn the_scope_cycles_both_ways_and_names_itself() {
        let mut s = Scope::Worktree;
        for want in [Scope::Pane, Scope::Tab, Scope::Worktree] {
            s = s.widen();
            assert_eq!(s, want);
        }
        for want in [Scope::Tab, Scope::Pane, Scope::Worktree] {
            s = s.narrow();
            assert_eq!(s, want);
        }
        assert_eq!(
            caption(Scope::Tab, 3, 2, 4),
            "tab · 3 hits · 2 of 4 panes searched · Alt+S scope"
        );
    }

    #[test]
    fn only_the_newest_max_hits_are_kept_however_many_match() {
        let lines: Vec<String> = (0..5_000).map(|i| format!("row {i} needle")).collect();
        let sources = [
            Source::new(1, "tab 1 · a".into(), lines.clone()),
            Source::new(2, "tab 2 · b".into(), lines),
        ];
        let hits = search(&sources, "needle", MAX_HITS);
        assert_eq!(hits.len(), MAX_HITS, "the cap holds");
        assert!(
            hits.iter().all(|h| h.from_tail < MAX_HITS / 2),
            "the survivors are the newest of each pane"
        );
        assert_eq!(hits[0].from_tail, 0);
        assert_eq!(
            hits.iter().map(|h| h.from_tail).collect::<Vec<_>>(),
            {
                let mut sorted: Vec<usize> = hits.iter().map(|h| h.from_tail).collect();
                sorted.sort_unstable();
                sorted
            },
            "newest first"
        );
        assert_eq!(search(&sources, "needle", 0), vec![]);
    }
}
