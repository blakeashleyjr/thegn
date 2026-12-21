//! State and pure filtering for the daemon-backed launch catalog picker.

use thegn_proto::control_dto::LaunchCatalogEntry;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KindFilter {
    #[default]
    All,
    Preset,
    Agent,
    Tool,
    Shell,
}

impl KindFilter {
    pub const ALL: [Self; 5] = [
        Self::All,
        Self::Preset,
        Self::Agent,
        Self::Tool,
        Self::Shell,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Preset => "Presets",
            Self::Agent => "Agents",
            Self::Tool => "Tools",
            Self::Shell => "Shell",
        }
    }

    fn accepts(self, kind: &str) -> bool {
        match self {
            Self::All => true,
            Self::Preset => kind == "preset",
            Self::Agent => kind == "agent",
            Self::Tool => kind == "tool",
            Self::Shell => kind == "shell",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LaunchState {
    pub entries: Vec<LaunchCatalogEntry>,
    pub filter: crate::ui::text_input::TextInput,
    pub kind: KindFilter,
    pub selected: usize,
    pub top: usize,
    pub loading: bool,
    pub error: Option<String>,
    pub worktree: Option<String>,
    pub generation: u64,
    pub launching: bool,
    /// Session ids already present when this launch was requested. A broken
    /// or stale launch reply must not turn one of those observer panes
    /// interactive.
    pub existing_sessions: Vec<String>,
}

impl LaunchState {
    pub fn filtered(&self) -> Vec<&LaunchCatalogEntry> {
        let query = self.filter.text().to_lowercase();
        let mut rows: Vec<_> = self
            .entries
            .iter()
            .filter(|entry| self.kind.accepts(&entry.kind))
            .filter_map(|entry| score(entry, &query).map(|score| (score, entry)))
            .collect();
        rows.sort_by(|(ascore, a), (bscore, b)| {
            ascore
                .cmp(bscore)
                .then_with(|| a.label.cmp(&b.label))
                .then_with(|| a.id.cmp(&b.id))
        });
        rows.into_iter().map(|(_, entry)| entry).collect()
    }

    pub fn hash_into(&self, h: &mut crate::ui::hash::InputHasher) {
        h.put(&self.filter.text())
            .put(&(self.kind as u8))
            .put(&self.selected)
            .put(&self.top)
            .put(&self.loading)
            .put(&self.error)
            .put(&self.worktree)
            .put(&self.generation)
            .put(&self.launching)
            .put(&self.existing_sessions);
        for entry in &self.entries {
            h.put(&entry.id)
                .put(&entry.label)
                .put(&entry.kind)
                .put(&entry.description)
                .put(&entry.launchable);
        }
    }
}

/// What a failed launch (or catalog) request says, and whether the picker's
/// list is now suspect and should be fetched again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub text: String,
    pub reload: bool,
}

/// Words for a failed `launch.catalog` / `launch.open`, by the daemon's code.
pub fn explain(error: &crate::net::MutationError) -> Failure {
    let detail = error.message.trim();
    let with = |head: &str| {
        if detail.is_empty() {
            head.to_string()
        } else {
            format!("{head}: {detail}")
        }
    };
    let (text, reload) = match error.code.as_deref() {
        Some("no_scope") => (
            "Launching needs the exec scope, which this connection lacks. Pair again with a token that grants it.".to_string(),
            false,
        ),
        Some("forbidden_topic") => (
            "The daemon did not allow the launch catalog on this connection; pair with --allow-topic launch.".to_string(),
            false,
        ),
        // The id came from a catalog the daemon has since changed.
        Some("not_found") => (
            "That entry is no longer in the daemon's launch catalog. The list was reloaded.".to_string(),
            true,
        ),
        Some("failed_precondition") => (with("The daemon refused this launch (its configuration does not allow it)"), false),
        Some("bad_request" | "invalid_argument") => (with("The daemon refused the launch request"), false),
        Some("unavailable" | "rate_limited") => ("The daemon is busy; try the launch again in a moment.".to_string(), false),
        // The reply was lost: the session may exist. Never launch again by
        // reflex; the roster is re-read and the picker waits for it.
        Some("outcome_unknown") => (
            format!("The launch may have started ({}). Check the sidebar before launching again.", crate::net::fault::OUTCOME_UNKNOWN_TEXT),
            false,
        ),
        Some("in_progress") => ("A launch is already running.".to_string(), false),
        Some("gone") => ("That entry no longer exists. The list was reloaded.".to_string(), true),
        _ if error.is_unimplemented() => ("Launching is not available on this daemon.".to_string(), false),
        _ => (if detail.is_empty() { "The launch failed".to_string() } else { detail.to_string() }, false),
    };
    Failure { text, reload }
}

fn score(entry: &LaunchCatalogEntry, query: &str) -> Option<u8> {
    if query.is_empty() {
        return Some(0);
    }
    let label = entry.label.to_lowercase();
    let kind = entry.kind.to_lowercase();
    let description = entry.description.to_lowercase();
    if label == query {
        Some(0)
    } else if label.starts_with(query) {
        Some(1)
    } else if label.split_whitespace().any(|word| word.starts_with(query)) {
        Some(2)
    } else if label.contains(query) {
        Some(3)
    } else if kind.contains(query) {
        Some(4)
    } else if description.contains(query) {
        Some(5)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, kind: &str, label: &str, description: &str) -> LaunchCatalogEntry {
        LaunchCatalogEntry {
            id: id.into(),
            kind: kind.into(),
            label: label.into(),
            description: description.into(),
            launchable: true,
        }
    }

    #[test]
    fn kind_and_text_filters_compose_over_labels_and_descriptions() {
        let state = LaunchState {
            entries: vec![
                entry(
                    "preset:review",
                    "preset",
                    "Review",
                    "Two panes for code review",
                ),
                entry("agent:code", "agent", "Code agent", "Review code"),
                entry("shell", "shell", "Shell", "Interactive command line"),
            ],
            kind: KindFilter::Preset,
            ..LaunchState::default()
        };
        assert_eq!(state.filtered().len(), 1);
        let mut state = state;
        state.kind = KindFilter::All;
        state
            .filter
            .apply(crate::ui::text_input::Edit::Insert("review".into()));
        assert_eq!(state.filtered().len(), 2);
    }

    fn err(code: &str, message: &str) -> crate::net::MutationError {
        crate::net::MutationError {
            code: Some(code.into()),
            message: message.into(),
        }
    }

    #[test]
    fn launch_failures_are_explained_by_code_and_an_unknown_id_reloads_the_list() {
        let scope = explain(&err("no_scope", "missing required scope: exec"));
        assert!(
            scope.text.contains("needs the exec scope") && !scope.reload,
            "{}",
            scope.text
        );
        let gone = explain(&err("not_found", "unknown launch id preset:nope"));
        assert!(
            gone.reload
                && gone
                    .text
                    .contains("no longer in the daemon's launch catalog"),
            "{}",
            gone.text
        );
        assert!(
            explain(&err("failed_precondition", "preset has no commands"))
                .text
                .contains("preset has no commands")
        );
        assert!(
            explain(&err("bad_request", "env key HOME is not allowed"))
                .text
                .contains("HOME")
        );
        assert!(
            explain(&err("forbidden_topic", ""))
                .text
                .contains("--allow-topic launch")
        );
        assert!(explain(&err("unavailable", "")).text.contains("busy"));
        assert!(
            explain(&err("rate_limited", "")).text.contains("busy"),
            "429 is the busy answer now"
        );
        let unknown = explain(&err("outcome_unknown", ""));
        assert!(
            unknown.text.contains("may have started")
                && unknown.text.contains("outcome unknown")
                && !unknown.reload,
            "{}",
            unknown.text
        );
        assert!(
            explain(&err("in_progress", ""))
                .text
                .contains("already running")
        );
        assert!(
            explain(&err("gone", "")).reload,
            "a vanished entry reloads the list"
        );
        assert_eq!(
            explain(&crate::net::MutationError::from("connection reset")).text,
            "connection reset"
        );
    }

    #[test]
    fn filter_ranks_exact_prefix_word_and_description_matches_in_order() {
        let state = LaunchState {
            entries: vec![
                entry("a", "tool", "Code review helper", "misc"),
                entry("b", "agent", "Review assistant", "misc"),
                entry("c", "preset", "Review", "exact"),
                entry("d", "shell", "Terminal", "review this workspace"),
            ],
            ..LaunchState::default()
        };
        let mut state = state;
        state
            .filter
            .apply(crate::ui::text_input::Edit::Insert("review".into()));
        assert_eq!(
            state
                .filtered()
                .into_iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            ["c", "b", "a", "d"]
        );
    }
}
