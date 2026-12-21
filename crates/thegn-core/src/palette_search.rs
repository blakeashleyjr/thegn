//! Pure, snapshot-based ranking primitives for the command palette.
//!
//! Providers receive already available data and do no I/O. The host can run
//! them synchronously for small snapshots or off the event loop for other data.

use std::cmp::Ordering;

/// A query. A leading `?` requests help-only results and lifts the all-mode
/// help cap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    text: String,
    help_only: bool,
}

impl Query {
    pub fn new(text: impl Into<String>) -> Self {
        let text = text.into();
        let help_only = text.starts_with('?');
        let text = if help_only {
            text[1..].trim_start().to_owned()
        } else {
            text
        };
        Self { text, help_only }
    }

    /// Construct a query that treats a leading `?` as ordinary search text.
    /// The host uses this until the interactive help-only mode is wired up.
    pub fn literal(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            help_only: false,
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty()
    }

    pub fn help_only(&self) -> bool {
        self.help_only
    }
}

/// Maximum number of rows a provider should return for a query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    pub limit: usize,
}

impl Budget {
    pub const fn new(limit: usize) -> Self {
        Self { limit }
    }
}

/// The fixed section order used by the universal palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Source {
    Actions,
    Worktrees,
    Files,
    TerminalOutput,
    PullRequests,
    Issues,
    Settings,
    Help,
}

/// Match quality. The discriminants are ordered from weakest to strongest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ScoreClass {
    Fuzzy,
    WordPrefix,
    LabelPrefix,
    Exact,
}

/// One provider result. `detail` is searchable for ordinary sources; terminal
/// output and issue bodies are constrained to literal smart-case matching.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub source: Source,
    pub key: String,
    pub label: String,
    pub detail: Option<String>,
    pub score: ScoreClass,
    pub action: bool,
    pub frecency: f64,
}

impl Hit {
    pub fn new(source: Source, key: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            source,
            key: key.into(),
            label: label.into(),
            detail: None,
            score: ScoreClass::Fuzzy,
            action: source == Source::Actions,
            frecency: 0.0,
        }
    }

    #[must_use]
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    #[must_use]
    /// A NaN frecency carries no usage signal, so it is stored as 0.0.
    pub fn with_frecency(mut self, value: f64) -> Self {
        self.frecency = if value.is_nan() { 0.0 } else { value };
        self
    }
}

/// A synchronous provider over an in-memory snapshot.
pub trait SearchProvider {
    fn query(&self, q: &Query, budget: Budget) -> Vec<Hit>;
}

/// An immutable in-memory provider suitable for action, worktree, project,
/// settings, and help snapshots.
#[derive(Debug, Clone)]
pub struct SnapshotProvider {
    source: Source,
    hits: Vec<Hit>,
}

impl SnapshotProvider {
    pub fn new(source: Source, mut hits: Vec<Hit>) -> Self {
        for hit in &mut hits {
            hit.source = source;
            hit.action = source == Source::Actions;
        }
        Self { source, hits }
    }
}

macro_rules! local_provider {
    ($name:ident, $source:ident) => {
        /// In-memory snapshot provider for this palette source.
        #[derive(Debug, Clone)]
        pub struct $name(SnapshotProvider);

        impl $name {
            pub fn new(hits: Vec<Hit>) -> Self {
                Self(SnapshotProvider::new(Source::$source, hits))
            }
        }

        impl SearchProvider for $name {
            fn query(&self, q: &Query, budget: Budget) -> Vec<Hit> {
                self.0.query(q, budget)
            }
        }
    };
}

local_provider!(ActionProvider, Actions);
local_provider!(WorktreeProvider, Worktrees);
local_provider!(TabProvider, Worktrees);
local_provider!(ProjectProvider, Worktrees);
local_provider!(SettingsProvider, Settings);
local_provider!(HelpTopicProvider, Help);

impl SearchProvider for SnapshotProvider {
    fn query(&self, q: &Query, budget: Budget) -> Vec<Hit> {
        if budget.limit == 0 {
            return Vec::new();
        }
        if q.help_only() && self.source != Source::Help {
            return Vec::new();
        }
        let mut hits = self
            .hits
            .iter()
            .filter_map(|hit| {
                let score = match_hit(q.text(), hit)?;
                let mut hit = hit.clone();
                hit.score = score;
                Some(hit)
            })
            .collect::<Vec<_>>();
        sort_hits(&mut hits);
        hits.truncate(budget.limit);
        hits
    }
}

/// Merge provider results into the fixed section order and apply all-mode
/// caps. Help is suppressed while an action or worktree has a word-prefix (or
/// better) match. A help-only query returns only help without the cap.
pub fn merge_hits(q: &Query, hits: impl IntoIterator<Item = Hit>) -> Vec<Hit> {
    let mut sections: [Vec<Hit>; 8] = std::array::from_fn(|_| Vec::new());
    for hit in hits {
        if q.help_only() && hit.source != Source::Help {
            continue;
        }
        sections[source_index(hit.source)].push(hit);
    }
    for section in &mut sections {
        sort_hits(section);
    }

    if !q.help_only()
        && sections[0]
            .iter()
            .chain(sections[1].iter())
            .any(|hit| hit.score >= ScoreClass::WordPrefix)
    {
        sections[7].clear();
    }

    let caps = if q.help_only() {
        [0, 0, 0, 0, 0, 0, 0, usize::MAX]
    } else {
        [6, 4, 4, 3, 3, 3, 3, 2]
    };
    sections
        .into_iter()
        .zip(caps)
        .flat_map(|(mut section, cap)| {
            section.truncate(cap);
            section
        })
        .collect()
}

/// Return matching action indices in rank order, preserving input order for an
/// empty query.
pub fn rank_action_indices(q: &Query, hits: &[Hit]) -> Vec<usize> {
    if q.help_only() {
        return Vec::new();
    }
    if q.is_empty() {
        return (0..hits.len()).collect();
    }
    let mut ranked = hits
        .iter()
        .enumerate()
        .filter_map(|(index, hit)| {
            match_hit(q.text(), hit)
                .map(|score| (index, score, comparable_frecency(hit.frecency)))
        })
        .collect::<Vec<_>>();
    ranked.sort_by(|left, right| {
        right
            .1
            .cmp(&left.1)
            .then_with(|| right.2.total_cmp(&left.2))
    });
    ranked.into_iter().map(|(index, _, _)| index).collect()
}

/// Rank the mixed main palette: strong action matches precede every other
/// source, while other rows keep their normal match class and frecency order.
pub fn rank_main_palette_indices(q: &Query, hits: &[Hit]) -> Vec<usize> {
    if q.help_only() {
        return Vec::new();
    }
    if q.is_empty() {
        return (0..hits.len()).collect();
    }
    let mut ranked = hits
        .iter()
        .enumerate()
        .filter_map(|(index, hit)| match_hit(q.text(), hit).map(|score| (index, hit, score)))
        .collect::<Vec<_>>();
    ranked.sort_by(|(_, left, left_score), (_, right, right_score)| {
        let left_strong_action = left.action && *left_score >= ScoreClass::WordPrefix;
        let right_strong_action = right.action && *right_score >= ScoreClass::WordPrefix;
        right_strong_action
            .cmp(&left_strong_action)
            .then_with(|| right_score.cmp(left_score))
            .then_with(|| {
                comparable_frecency(right.frecency).total_cmp(&comparable_frecency(left.frecency))
            })
    });
    ranked.into_iter().map(|(index, _, _)| index).collect()
}

fn source_index(source: Source) -> usize {
    match source {
        Source::Actions => 0,
        Source::Worktrees => 1,
        Source::Files => 2,
        Source::TerminalOutput => 3,
        Source::PullRequests => 4,
        Source::Issues => 5,
        Source::Settings => 6,
        Source::Help => 7,
    }
}

fn sort_hits(hits: &mut [Hit]) {
    hits.sort_by(compare_hits);
}

fn comparable_frecency(value: f64) -> f64 {
    if value.is_nan() { 0.0 } else { value }
}

fn compare_hits(left: &Hit, right: &Hit) -> Ordering {
    right
        .score
        .cmp(&left.score)
        .then_with(|| {
            comparable_frecency(right.frecency).total_cmp(&comparable_frecency(left.frecency))
        })
}

fn match_hit(query: &str, hit: &Hit) -> Option<ScoreClass> {
    if query.trim().is_empty() {
        return Some(ScoreClass::Fuzzy);
    }
    if hit.source == Source::TerminalOutput {
        let detail = hit.detail.as_deref().unwrap_or("");
        return literal_smart_case(query, detail).then_some(ScoreClass::Fuzzy);
    }
    let label_class = score_label(query, &hit.label);
    let detail_class = hit.detail.as_deref().and_then(|detail| {
        if hit.source == Source::Issues {
            literal_smart_case(query, detail).then_some(ScoreClass::Fuzzy)
        } else {
            score_alias(query, detail)
        }
    });
    label_class.into_iter().chain(detail_class).max()
}

/// Hidden aliases widen discovery but cannot claim the label's exact or prefix
/// classes; those classes describe text the user can see.
fn score_alias(query: &str, alias: &str) -> Option<ScoreClass> {
    score_label(query, alias).map(|class| class.min(ScoreClass::WordPrefix))
}

fn score_label(query: &str, label: &str) -> Option<ScoreClass> {
    if query_eq(query, label) {
        return Some(ScoreClass::Exact);
    }
    if starts_with_smart_case(label, query) {
        return Some(ScoreClass::LabelPrefix);
    }
    // Smart case is decided by the whole query, so "New pane" stays
    // case-sensitive for every token, matching the other passes.
    let sensitive = smart_case_sensitive(query);
    let tokens = query.split_whitespace().collect::<Vec<_>>();
    if !tokens.is_empty()
        && tokens.iter().all(|token| {
            label
                .split(|c: char| !c.is_alphanumeric())
                .any(|word| starts_with_case(word, token, sensitive))
        })
    {
        return Some(ScoreClass::WordPrefix);
    }
    subsequence(query, label).then_some(ScoreClass::Fuzzy)
}

fn smart_case_sensitive(query: &str) -> bool {
    query.chars().any(char::is_uppercase)
}

fn query_eq(query: &str, value: &str) -> bool {
    if smart_case_sensitive(query) {
        value == query
    } else {
        value.to_lowercase() == query.to_lowercase()
    }
}

fn starts_with_smart_case(value: &str, query: &str) -> bool {
    starts_with_case(value, query, smart_case_sensitive(query))
}

fn starts_with_case(value: &str, query: &str, sensitive: bool) -> bool {
    if sensitive {
        value.starts_with(query)
    } else {
        value.to_lowercase().starts_with(&query.to_lowercase())
    }
}

fn literal_smart_case(query: &str, text: &str) -> bool {
    if smart_case_sensitive(query) {
        text.contains(query)
    } else {
        text.to_lowercase().contains(&query.to_lowercase())
    }
}

fn subsequence(query: &str, label: &str) -> bool {
    let q = query.chars().collect::<Vec<_>>();
    let sensitive = smart_case_sensitive(query);
    let mut next = 0;
    for ch in label.chars() {
        if next < q.len() {
            let matches_query_char = if sensitive {
                ch == q[next]
            } else {
                ch.to_lowercase().to_string() == q[next].to_lowercase().to_string()
            };
            if matches_query_char {
                next += 1;
            }
        }
    }
    next == q.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(source: Source, key: &str, label: &str, frecency: f64) -> Hit {
        Hit::new(source, key, label).with_frecency(frecency)
    }

    #[test]
    fn new_pane_ranks_action_first_and_limits_help() {
        let q = Query::new("new pane");
        let actions = ActionProvider::new(vec![hit(Source::Actions, "new-pane", "New pane", 0.0)])
            .query(&q, Budget::new(6));
        let help = HelpTopicProvider::new(
            (0..8)
                .map(|n| hit(Source::Help, &format!("h{n}"), "New pane guide", 0.0))
                .collect(),
        )
        .query(&q, Budget::new(30));
        let merged = merge_hits(&q, actions.into_iter().chain(help));
        assert_eq!(merged[0].key, "new-pane");
        assert!(!merged.iter().any(|hit| hit.source == Source::Help));
    }

    #[test]
    fn help_is_capped_in_all_mode_and_unbounded_for_question_query() {
        let help = (0..30)
            .map(|n| hit(Source::Help, &format!("h{n}"), "Palette guide", 0.0))
            .collect::<Vec<_>>();
        assert_eq!(merge_hits(&Query::new("palette"), help.clone()).len(), 2);
        let q = Query::new("?palette");
        assert_eq!(merge_hits(&q, help).len(), 30);
    }

    #[test]
    fn help_provider_respects_budget_for_help_only_queries() {
        let provider = HelpTopicProvider::new(
            (0..30)
                .map(|n| hit(Source::Help, &format!("h{n}"), "Palette guide", 0.0))
                .collect(),
        );
        let q = Query::new("?palette");
        assert!(provider.query(&q, Budget::new(0)).is_empty());
        assert_eq!(provider.query(&q, Budget::new(30)).len(), 30);
    }

    #[test]
    fn help_only_query_filters_other_rows_and_returns_all_matching_help() {
        let q = Query::new("?");
        let provider_hits = ActionProvider::new(vec![hit(Source::Actions, "act", "", 0.0)])
            .query(&q, Budget::new(1))
            .into_iter()
            .chain(
                HelpTopicProvider::new(
                    (0..30)
                        .map(|n| hit(Source::Help, &format!("h{n}"), "Guide", 0.0))
                        .collect(),
                )
                .query(&q, Budget::new(30)),
            );
        let merged = merge_hits(&q, provider_hits);
        assert_eq!(merged.len(), 30);
        assert!(merged.iter().all(|hit| hit.source == Source::Help));
    }

    #[test]
    fn help_gate_uses_same_query_for_action_and_worktree_providers() {
        let q = Query::new("new pane");
        let help = HelpTopicProvider::new(vec![hit(Source::Help, "help", "New pane guide", 0.0)])
            .query(&q, Budget::new(30));
        let action = ActionProvider::new(vec![hit(Source::Actions, "new-pane", "New pane", 0.0)])
            .query(&q, Budget::new(30));
        let merged = merge_hits(&q, action.into_iter().chain(help.clone()));
        assert!(!merged.iter().any(|hit| hit.source == Source::Help));

        let worktree = WorktreeProvider::new(vec![hit(
            Source::Worktrees,
            "tab:smart",
            "New pane tab",
            0.0,
        )])
        .query(&q, Budget::new(30));
        let merged = merge_hits(&q, worktree.into_iter().chain(help));
        assert!(!merged.iter().any(|hit| hit.source == Source::Help));

        let fuzzy_q = Query::new("npe");
        let weak_hits = ActionProvider::new(vec![hit(Source::Actions, "weak", "New pane", 0.0)])
            .query(&fuzzy_q, Budget::new(30))
            .into_iter()
            .chain(
                WorktreeProvider::new(vec![hit(Source::Worktrees, "weak-wt", "New pane", 0.0)])
                    .query(&fuzzy_q, Budget::new(30)),
            )
            .chain(
                HelpTopicProvider::new(vec![
                    hit(Source::Help, "h1", "New pane guide", 0.0),
                    hit(Source::Help, "h2", "New pane help", 0.0),
                ])
                .query(&fuzzy_q, Budget::new(30)),
            );
        assert_eq!(
            merge_hits(&fuzzy_q, weak_hits)
                .iter()
                .filter(|hit| hit.source == Source::Help)
                .count(),
            2
        );
    }

    #[test]
    fn help_prefix_is_checked_before_empty_query_shortcut() {
        for q in [Query::new("?"), Query::new("?split")] {
            assert!(
                rank_action_indices(&q, &[hit(Source::Actions, "split", "Split pane", 0.0)])
                    .is_empty()
            );
        }
    }

    #[test]
    fn frecency_does_not_raise_fuzzy_above_prefix() {
        let hits = vec![
            hit(Source::Actions, "fuzzy", "Saved panel", 1000.0),
            hit(Source::Actions, "prefix", "Split pane", 0.0),
        ];
        let ranked = rank_action_indices(&Query::new("spl"), &hits);
        assert_eq!(hits[ranked[0]].key, "prefix");
    }

    /// THE-3406: an uppercase letter anywhere makes the whole query
    /// case-sensitive, including the per-word pass.
    #[test]
    fn word_prefix_pass_uses_whole_query_smart_case() {
        assert_eq!(score_label("New pane", "New Pane"), None);
        assert_eq!(score_label("pane New", "New Pane"), None);
        assert_eq!(
            score_label("Pane New", "New Pane"),
            Some(ScoreClass::WordPrefix)
        );
        assert_eq!(
            score_label("pane new", "New Pane"),
            Some(ScoreClass::WordPrefix)
        );
    }

    /// THE-3406: NaN frecency must not make the hit order intransitive
    /// (`sort_by` may panic on a non-total order).
    #[test]
    fn nan_frecency_keeps_a_total_order() {
        assert_eq!(
            Hit::new(Source::Actions, "k", "K")
                .with_frecency(f64::NAN)
                .frecency,
            0.0
        );
        let mut hits = [1.0, f64::NAN, 0.0]
            .into_iter()
            .map(|frecency| {
                let mut hit = Hit::new(Source::Actions, "k", "K");
                hit.frecency = frecency;
                hit.score = ScoreClass::Fuzzy;
                hit
            })
            .collect::<Vec<_>>();
        for a in &hits {
            for b in &hits {
                for c in &hits {
                    let ab = compare_hits(a, b);
                    let bc = compare_hits(b, c);
                    if ab == bc && ab != Ordering::Equal {
                        assert_eq!(compare_hits(a, c), ab);
                    }
                    if ab == Ordering::Equal && bc == Ordering::Equal {
                        assert_eq!(compare_hits(a, c), Ordering::Equal);
                    }
                }
            }
        }
        sort_hits(&mut hits);
    }

    #[test]
    fn directly_assigned_nan_frecency_compares_like_zero() {
        let mut nan = Hit::new(Source::Actions, "nan", "Same");
        let mut zero = Hit::new(Source::Actions, "zero", "Same");
        nan.frecency = f64::NAN;
        zero.frecency = 0.0;
        assert_eq!(compare_hits(&nan, &zero), Ordering::Equal);
        assert_eq!(compare_hits(&zero, &nan), Ordering::Equal);
        let query = Query::new("Same");
        assert_eq!(
            rank_action_indices(&query, &[nan.clone(), zero.clone()]),
            vec![0, 1]
        );
        assert_eq!(
            rank_action_indices(&query, &[zero.clone(), nan.clone()]),
            vec![0, 1]
        );
        assert_eq!(
            rank_main_palette_indices(&query, &[nan.clone(), zero.clone()]),
            vec![0, 1]
        );
        assert_eq!(rank_main_palette_indices(&query, &[zero, nan]), vec![0, 1]);
    }

    #[test]
    fn empty_query_preserves_frecency_input_order() {
        let hits = vec![
            hit(Source::Actions, "first", "First", 1.0),
            hit(Source::Actions, "second", "Second", 100.0),
        ];
        let ranked = rank_action_indices(&Query::new(""), &hits);
        assert_eq!(hits[ranked[0]].key, "first");
    }

    #[test]
    fn long_text_requires_literal_smart_case_substring() {
        let provider = SnapshotProvider::new(
            Source::TerminalOutput,
            vec![
                hit(Source::TerminalOutput, "line", "terminal line", 0.0)
                    .with_detail("the quick brown fox"),
            ],
        );
        assert!(
            provider
                .query(&Query::new("qbf"), Budget::new(10))
                .is_empty()
        );
        assert_eq!(
            provider.query(&Query::new("quick"), Budget::new(10)).len(),
            1
        );
        assert!(
            provider
                .query(&Query::new("Quick"), Budget::new(10))
                .is_empty()
        );
        let issue = SnapshotProvider::new(
            Source::Issues,
            vec![
                hit(Source::Issues, "issue", "SSH connection", 0.0)
                    .with_detail("the quick brown fox"),
            ],
        );
        assert_eq!(issue.query(&Query::new("ssh"), Budget::new(10)).len(), 1);
        assert!(issue.query(&Query::new("qbf"), Budget::new(10)).is_empty());
        assert_eq!(issue.query(&Query::new("quick"), Budget::new(10)).len(), 1);
    }

    #[test]
    fn ranking_large_action_and_worktree_snapshot_is_bounded() {
        let actions = (0..170)
            .map(|n| {
                hit(
                    Source::Actions,
                    &format!("a{n}"),
                    &format!("Action {n}"),
                    0.0,
                )
            })
            .collect::<Vec<_>>();
        let worktrees = (0..200)
            .map(|n| {
                hit(
                    Source::Worktrees,
                    &format!("w{n}"),
                    &format!("Action Worktree {n}"),
                    0.0,
                )
            })
            .collect::<Vec<_>>();
        let start = std::time::Instant::now();
        let q = Query::new("action 1");
        let action_hits = ActionProvider::new(actions).query(&q, Budget::new(170));
        let worktree_hits = WorktreeProvider::new(worktrees).query(&q, Budget::new(200));
        let merged = merge_hits(&q, action_hits.into_iter().chain(worktree_hits));
        assert_eq!(merged.len(), 10);
        assert!(start.elapsed() < std::time::Duration::from_millis(160));
    }

    #[test]
    fn merge_applies_order_and_caps_to_all_eight_sections() {
        let q = Query::new("rw");
        let sources = [
            Source::Actions,
            Source::Worktrees,
            Source::Files,
            Source::TerminalOutput,
            Source::PullRequests,
            Source::Issues,
            Source::Settings,
            Source::Help,
        ];
        let caps = [6, 4, 4, 3, 3, 3, 3, 2];
        let hits = sources.into_iter().flat_map(|source| {
            (0..caps[source_index(source)] + 2).map(move |n| {
                let hit = hit(source, &format!("{source:?}-{n}"), "Row", n as f64);
                if source == Source::TerminalOutput {
                    hit.with_detail("rw")
                } else {
                    hit
                }
            })
        });
        let merged = merge_hits(&q, hits);
        let actual_sources: Vec<Source> = merged.iter().map(|hit| hit.source).collect();
        let expected_sources: Vec<Source> = sources
            .into_iter()
            .zip(caps)
            .flat_map(|(source, cap)| std::iter::repeat_n(source, cap))
            .collect();
        assert_eq!(actual_sources, expected_sources);
        let expected_keys: Vec<String> = sources
            .into_iter()
            .zip(caps)
            .flat_map(|(source, cap)| {
                (0..cap + 2)
                    .rev()
                    .take(cap)
                    .map(move |n| format!("{source:?}-{n}"))
            })
            .collect();
        assert_eq!(
            merged.iter().map(|hit| hit.key.clone()).collect::<Vec<_>>(),
            expected_keys
        );
        for (source, cap) in sources.into_iter().zip(caps) {
            assert_eq!(
                merged.iter().filter(|hit| hit.source == source).count(),
                cap
            );
        }
    }

    #[test]
    fn hidden_aliases_do_not_outscore_visible_label_prefix_and_case_is_consistent() {
        let q = Query::new("split");
        let hits = vec![
            hit(Source::Actions, "zoom", "Zoom", 100.0).with_detail("split"),
            hit(Source::Actions, "split", "Split pane", 0.0),
        ];
        let ranked = rank_action_indices(&q, &hits);
        assert_eq!(hits[ranked[0]].key, "split");

        let exact = ActionProvider::new(vec![hit(Source::Actions, "accent", "Éclair", 0.0)])
            .query(&Query::new("éclair"), Budget::new(5));
        assert_eq!(exact[0].score, ScoreClass::Exact);
    }
}
