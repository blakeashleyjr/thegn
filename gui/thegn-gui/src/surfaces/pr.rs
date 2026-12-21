//! Pull request data decisions shared by the panel and review surfaces.
//!
//! The daemon's current `PrView` contains number, title, branch, state, URL and
//! draft status only. Rich review data is represented here as a proposed DTO;
//! callers must gate it on `review.v1` and show an unavailable state otherwise.

/// The fields needed to render a complete read-only PR page.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PullRequest {
    pub number: u64,
    pub title: String,
    pub state: String,
    pub head: String,
    pub base: String,
    pub url: String,
    pub draft: bool,
    pub mergeability: Option<String>,
    pub labels: Vec<String>,
    pub description: String,
    pub reviewers: Vec<Reviewer>,
    pub comments: Vec<Comment>,
    /// Review threads grouped and resolved by the daemon's `review.v1` topic.
    #[serde(default)]
    pub threads: Vec<crate::net::review::ReviewThread>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Reviewer {
    pub name: String,
    /// Provider decision word, retained as supplied (`APPROVED`, `CHANGES_REQUESTED`, …).
    pub state: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Comment {
    pub author: String,
    pub body: String,
    pub created_at: String,
}

/// Selection and browser-link state for the PR detail overlay.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PrState {
    pub worktree: String,
    pub pull_request: Option<PullRequest>,
    pub unavailable: Option<String>,
    pub scroll: usize,
    pub thread_filter: ThreadFilter,
    /// The link of the page the keyboard is on (an index into [`page_links`]).
    pub link: Option<usize>,
    /// When the daemon last fetched the conversation (unix seconds); `0` when
    /// it did not say.
    pub conversation_fetched_at: i64,
    /// The daemon cut the conversation to fit its reply: comments or threads
    /// are missing, and the page says so.
    pub truncated: bool,
    /// Where the page's links were last painted, for a key to scroll to one.
    pub metrics: std::cell::RefCell<PageMetrics>,
}

/// What the painter learned about the page, for the keys to use.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PageMetrics {
    /// Each link's top, in px from the top of the scrolling column.
    pub link_tops: Vec<f32>,
    /// A body line's height, in px (the scroll unit).
    pub line_h: f32,
    /// The scrolling column's height, in px.
    pub view_h: f32,
}

impl PrState {
    /// The page's links in reading order (see [`page_links`]).
    pub fn links(&self) -> Vec<crate::surfaces::markdown::LinkRef> {
        self.pull_request
            .as_ref()
            .map(|pr| page_links(pr, self.thread_filter))
            .unwrap_or_default()
    }

    /// Move the keyboard to the next (`forward`) or previous link, wrapping,
    /// and scroll it into view. Returns the link now selected.
    pub fn step_link(&mut self, forward: bool) -> Option<usize> {
        let n = self.links().len();
        if n == 0 {
            return None;
        }
        let next = match (self.link, forward) {
            (None, true) => 0,
            (None, false) => n - 1,
            (Some(i), true) => (i + 1) % n,
            (Some(i), false) => (i + n - 1) % n,
        };
        self.link = Some(next);
        self.reveal_link(next);
        self.link
    }

    /// Scroll so link `i` is in the column, by where the painter last put it.
    pub fn reveal_link(&mut self, i: usize) {
        let m = self.metrics.borrow().clone();
        let (Some(top), true) = (m.link_tops.get(i).copied(), m.line_h > 0.0) else {
            return;
        };
        let first = self.scroll as f32 * m.line_h;
        if top < first {
            self.scroll = (top / m.line_h).floor() as usize;
        } else if top + m.line_h > first + m.view_h {
            self.scroll = ((top + m.line_h - m.view_h) / m.line_h).ceil() as usize;
        }
    }
}

/// The text bodies of a pull request page in the order they are painted: the
/// description, then each comment, then each visible thread's comments grouped
/// by file (a file's threads together, files in path order).
pub fn bodies(pr: &PullRequest, filter: ThreadFilter) -> Vec<&str> {
    let mut out = vec![pr.description.as_str()];
    out.extend(pr.comments.iter().map(|c| c.body.as_str()));
    out.extend(
        threads_by_file(pr, filter)
            .into_iter()
            .flat_map(|(_, threads)| threads)
            .flat_map(|t| t.comments.iter().map(|c| c.body.as_str())),
    );
    out
}

/// The visible threads grouped by file, files in path order.
pub fn threads_by_file(
    pr: &PullRequest,
    filter: ThreadFilter,
) -> Vec<(&str, Vec<&crate::net::review::ReviewThread>)> {
    let mut files =
        std::collections::BTreeMap::<&str, Vec<&crate::net::review::ReviewThread>>::new();
    for thread in pr.threads.iter().filter(|t| filter.shows(t.resolved)) {
        files.entry(&thread.path).or_default().push(thread);
    }
    files.into_iter().collect()
}

/// Every link on the page, in reading order. The painter numbers the links it
/// lays out in the same order, so the Nth hit and the Nth entry agree.
pub fn page_links(
    pr: &PullRequest,
    filter: ThreadFilter,
) -> Vec<crate::surfaces::markdown::LinkRef> {
    bodies(pr, filter)
        .into_iter()
        .flat_map(|b| crate::surfaces::markdown::links_of(&crate::surfaces::markdown::parse(b)))
        .collect()
}

impl PrState {
    pub fn hash_into(&self, h: &mut crate::ui::hash::InputHasher) {
        h.put(&self.worktree)
            .put(&self.scroll)
            .put(&self.thread_filter)
            .put(&self.unavailable)
            .put(&self.link)
            .put(&self.conversation_fetched_at)
            .put(&self.truncated);
        if let Some(pr) = &self.pull_request {
            h.put(&pr.number)
                .put(&pr.title)
                .put(&pr.state)
                .put(&pr.head)
                .put(&pr.base)
                .put(&pr.url)
                .put(&pr.draft)
                .put(&pr.mergeability)
                .put(&pr.labels)
                .put(&pr.description);
            for reviewer in &pr.reviewers {
                h.put(&reviewer.name).put(&reviewer.state);
            }
            for comment in &pr.comments {
                h.put(&comment.author)
                    .put(&comment.body)
                    .put(&comment.created_at);
            }
            for thread in &pr.threads {
                h.put(&thread.id)
                    .put(&thread.path)
                    .put(&thread.line)
                    .put(&thread.resolved);
                for comment in &thread.comments {
                    h.put(&comment.author)
                        .put(&comment.body)
                        .put(&comment.created_at);
                }
            }
        }
    }
}

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum ThreadFilter {
    #[default]
    All,
    Unresolved,
    Resolved,
}

impl ThreadFilter {
    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All threads",
            Self::Unresolved => "Unresolved",
            Self::Resolved => "Resolved",
        }
    }
    pub fn next(self) -> Self {
        match self {
            Self::All => Self::Unresolved,
            Self::Unresolved => Self::Resolved,
            Self::Resolved => Self::All,
        }
    }
    pub fn shows(self, resolved: bool) -> bool {
        match self {
            Self::All => true,
            Self::Unresolved => !resolved,
            Self::Resolved => resolved,
        }
    }
}

pub fn browser_url(pr: &PullRequest) -> &str {
    &pr.url
}

/// Content state for fields absent from today's panel body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Detail<T> {
    Available(T),
    Unavailable(&'static str),
}

/// True only when the daemon explicitly advertised the proposed feature.
pub fn feature_available(features: &[String], feature: &str) -> bool {
    features.iter().any(|f| f == feature)
}

/// A safe display classification for provider state words.
pub fn state_label(state: &str, draft: bool) -> &'static str {
    match state.to_ascii_uppercase().as_str() {
        "MERGED" => "merged",
        "CLOSED" => "closed",
        "OPEN" if draft => "draft",
        "OPEN" => "open",
        _ => "unknown state",
    }
}

/// Existing availability reason used when the daemon has no `review.v1` topic.
pub const MISSING_REVIEW_DTO: &str = "not available on this daemon";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_words_are_classified_without_guessing_unknown_values() {
        assert_eq!(state_label("OPEN", true), "draft");
        assert_eq!(state_label("open", false), "open");
        assert_eq!(state_label("MERGED", false), "merged");
        assert_eq!(state_label("CLOSED", false), "closed");
        assert_eq!(state_label("future", false), "unknown state");
    }

    #[test]
    fn feature_requires_an_exact_hello_token() {
        let features = vec!["review.v1".to_owned(), "review.v10".to_owned()];
        assert!(feature_available(&features, "review.v1"));
        assert!(!feature_available(&features, "review.v"));
        assert!(!feature_available(&[], "review.v1"));
    }

    #[test]
    fn thread_filter_cycles_and_selects_resolved_state_exactly() {
        assert!(ThreadFilter::All.shows(true) && ThreadFilter::All.shows(false));
        assert!(ThreadFilter::Unresolved.shows(false) && !ThreadFilter::Unresolved.shows(true));
        assert!(ThreadFilter::Resolved.shows(true) && !ThreadFilter::Resolved.shows(false));
        assert_eq!(ThreadFilter::All.next(), ThreadFilter::Unresolved);
        assert_eq!(ThreadFilter::Unresolved.next(), ThreadFilter::Resolved);
        assert_eq!(ThreadFilter::Resolved.next(), ThreadFilter::All);
    }
}
