//! The store the chrome is derived from: one entry per topic, replaced whole.
//!
//! The network driver turns whatever it receives (the daemon's view stream,
//! a poll of the list endpoints, the demo's script) into
//! [`NetEvent::View`](crate::net::NetEvent) bodies; the app puts them here and
//! derives the sidebar, the masthead counts and the panel sections from what
//! the store holds. Nothing in the app reads a driver's result directly.
//!
//! # Ordering
//!
//! A body carries `(epoch, rev)`. It replaces the held one when it is newer
//! (a higher epoch, or the same epoch and a higher revision); an equal or
//! older body is [`Applied::Stale`] and changes nothing. Revision `0` is an
//! unversioned body (a test, a hand-built snapshot) and always applies. The
//! store never asks for a resynchronisation: bodies are whole, so a gap in
//! the revisions loses nothing, and a stream that coalesces or repeats frames
//! is fine. (The driver's own cache resubscribes on a broken chain.)
//!
//! # Keying
//!
//! Panel entries are keyed by `(worktree, section)`. Consumers ask for
//! [`ViewStore::panel`] by worktree only and get the parts assembled, so the
//! daemon splitting the panel into per-section topics changes what arrives,
//! not who reads it.

use std::collections::HashMap;

use thegn_client::SessionInfo;
use thegn_proto::control_dto::WorktreeInfo;

use crate::net::{
    PanelData, PanelErr, PanelErrKind, PanelPart, PanelSection, StatusSummary, Topic, ViewBody,
};

/// What [`ViewStore::apply`] did with a body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Applied {
    /// The topic's value changed.
    Updated,
    /// The body was not newer than the one held, or was of a topic this build
    /// does not know: nothing changed.
    Stale,
    /// The daemon's body for a known topic could not be decoded: the topic is
    /// now marked unreadable and what was held (if anything) is marked stale.
    Unreadable,
}

#[derive(Debug)]
struct Entry {
    epoch: u64,
    rev: u64,
    stale: Option<bool>,
    stale_since_ms: Option<u64>,
    body: ViewBody,
}

/// Every topic's current value.
#[derive(Debug, Default)]
pub struct ViewStore {
    entries: HashMap<Topic, Entry>,
    /// Bodies of unknown topics seen (counted, never stored).
    unknown: u64,
    /// Topics whose newest body could not be decoded, with that body's
    /// `(epoch, rev)`. Whatever was held before stays in `entries`, marked
    /// stale; a decodable body that is newer than the marker clears it.
    malformed: HashMap<Topic, (u64, u64)>,
}

impl ViewStore {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Put `body` in as `topic`'s value if it is newer than the one held.
    pub fn apply(&mut self, topic: Topic, epoch: u64, rev: u64, body: ViewBody) -> Applied {
        self.apply_with_staleness(topic, epoch, rev, None, None, body)
    }

    /// Apply a body with optional freshness provenance from the wire.
    pub fn apply_with_staleness(
        &mut self,
        topic: Topic,
        epoch: u64,
        rev: u64,
        stale: Option<bool>,
        stale_since_ms: Option<u64>,
        body: ViewBody,
    ) -> Applied {
        if !topic.is_known() || matches!(body, ViewBody::Unknown) {
            self.unknown += 1;
            return Applied::Stale;
        }
        if matches!(body, ViewBody::Malformed) {
            return self.apply_malformed(topic, epoch, rev, stale_since_ms);
        }
        // A decodable body that is not newer than the unreadable one that was
        // seen is an older copy of the topic: it must not hide the marker.
        if rev != 0
            && let Some(marker) = self.malformed.get(&topic)
            && (epoch, rev) < *marker
        {
            return Applied::Stale;
        }
        self.malformed.remove(&topic);
        if rev != 0
            && let Some(held) = self.entries.get(&topic)
            && held.rev != 0
            && (epoch, rev) <= (held.epoch, held.rev)
        {
            // The same version confirmed live (a reconnect's snapshot of what
            // was held, no longer stale) is news: it lifts the stale mark.
            let confirmed = (epoch, rev) == (held.epoch, held.rev)
                && held.stale == Some(true)
                && stale != Some(true);
            if !confirmed {
                return Applied::Stale;
            }
        }
        self.entries.insert(
            topic,
            Entry {
                epoch,
                rev,
                stale,
                stale_since_ms,
                body,
            },
        );
        Applied::Updated
    }

    fn apply_malformed(
        &mut self,
        topic: Topic,
        epoch: u64,
        rev: u64,
        stale_since_ms: Option<u64>,
    ) -> Applied {
        let newest = [
            self.malformed.get(&topic).copied(),
            self.entries.get(&topic).map(|e| (e.epoch, e.rev)),
        ]
        .into_iter()
        .flatten()
        .max();
        if rev != 0 && newest.is_some_and(|held| (epoch, rev) <= held) {
            return Applied::Stale;
        }
        self.malformed.insert(topic.clone(), (epoch, rev));
        // The stale rules: what was drawn before stays, dimmed and marked as
        // the last good copy, until a readable body replaces it.
        if let Some(held) = self.entries.get_mut(&topic) {
            held.stale = Some(true);
            held.stale_since_ms
                .get_or_insert(stale_since_ms.unwrap_or(0));
        }
        Applied::Unreadable
    }

    /// Whether the newest body of `topic` could not be decoded (a daemon newer
    /// than this build). The held body, if any, is the last readable one.
    pub fn unreadable(&self, topic: &Topic) -> bool {
        self.malformed.contains_key(topic)
    }

    /// Every topic currently unreadable.
    pub fn unreadable_topics(&self) -> impl Iterator<Item = &Topic> {
        self.malformed.keys()
    }

    /// Staleness is unknown when the serving daemon predates this metadata.
    pub fn stale(&self, topic: &Topic) -> Option<bool> {
        self.entries.get(topic).and_then(|entry| entry.stale)
    }

    pub fn stale_since_ms(&self, topic: &Topic) -> Option<u64> {
        self.entries
            .get(topic)
            .and_then(|entry| entry.stale_since_ms)
    }

    /// The link to the daemon was lost: everything held is now unconfirmed.
    /// Each entry not already stale is marked, stamped `now_ms` (the moment it
    /// was last known good). Returns how many changed.
    pub fn mark_all_stale(&mut self, now_ms: u64) -> usize {
        let mut changed = 0;
        for entry in self.entries.values_mut() {
            if entry.stale != Some(true) {
                entry.stale = Some(true);
                entry.stale_since_ms.get_or_insert(now_ms);
                changed += 1;
            }
        }
        changed
    }

    /// Forget `topic` (it ended). `true` when it was held.
    pub fn remove(&mut self, topic: &Topic) -> bool {
        let marked = self.malformed.remove(topic).is_some();
        self.entries.remove(topic).is_some() || marked
    }

    /// `(epoch, rev)` of the body held for `topic`.
    pub fn version(&self, topic: &Topic) -> Option<(u64, u64)> {
        self.entries.get(topic).map(|e| (e.epoch, e.rev))
    }

    /// Bodies of topics this build does not know, seen so far.
    pub fn unknown_seen(&self) -> u64 {
        self.unknown
    }

    /// How many topics are held.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether nothing is held.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The session roster, once received.
    pub fn sessions(&self) -> Option<&[SessionInfo]> {
        match &self.entries.get(&Topic::Sessions)?.body {
            ViewBody::Sessions(v) => Some(v),
            _ => None,
        }
    }

    /// The worktrees, once received.
    pub fn worktrees(&self) -> Option<&[WorktreeInfo]> {
        match &self.entries.get(&Topic::Worktrees)?.body {
            ViewBody::Worktrees(v) => Some(v),
            _ => None,
        }
    }

    /// The sidebar's detail, once the daemon has published it.
    pub fn sidebar(&self) -> Option<&crate::sidebar_state::SidebarDetail> {
        match &self.entries.get(&Topic::Sidebar)?.body {
            ViewBody::Sidebar(v) => Some(v),
            _ => None,
        }
    }

    /// The daemon's status, once received.
    pub fn status(&self) -> Option<&StatusSummary> {
        match &self.entries.get(&Topic::Status)?.body {
            ViewBody::Status(v) => Some(v),
            _ => None,
        }
    }

    /// The daemon's resolved theme, once received.
    pub fn config_theme(&self) -> Option<&crate::net::DaemonTheme> {
        self.config_keybinds()?.theme.as_ref()
    }

    /// The daemon's full normal keybinding projection, once received.
    pub fn config_keybinds(&self) -> Option<&crate::net::ConfigData> {
        match &self.entries.get(&Topic::Config)?.body {
            ViewBody::Config(v) => Some(v),
            _ => None,
        }
    }

    /// The weather reading, once the daemon has one (`None` also while weather
    /// is off: the topic's body then carries no reading).
    pub fn weather(&self) -> Option<&crate::net::facts::WeatherFacts> {
        match &self.entries.get(&Topic::Weather)?.body {
            ViewBody::Weather(v) => v.as_ref(),
            _ => None,
        }
    }

    /// The metrics scrape, once received.
    pub fn metrics(&self) -> Option<&crate::net::facts::MetricsFacts> {
        match &self.entries.get(&Topic::Metrics)?.body {
            ViewBody::Metrics(v) => Some(v),
            _ => None,
        }
    }

    /// Plugin status-bar segments, once received.
    pub fn plugins(&self) -> Option<&crate::net::facts::PluginsFacts> {
        match &self.entries.get(&Topic::Plugins)?.body {
            ViewBody::Plugins(v) => Some(v),
            _ => None,
        }
    }

    /// AI usage, once received.
    pub fn usage(&self) -> Option<&crate::net::facts::UsageFacts> {
        match &self.entries.get(&Topic::Usage)?.body {
            ViewBody::Usage(v) => Some(v),
            _ => None,
        }
    }

    /// A requested calendar month, once its topic has been published.
    pub fn calendar(&self, year: i32, month: u32) -> Option<&thegn_proto::view::CalendarView> {
        match &self.entries.get(&Topic::Calendar { year, month })?.body {
            ViewBody::Calendar(v) => Some(v.as_ref()),
            _ => None,
        }
    }

    pub fn pipeline(&self) -> Option<&thegn_proto::view::PipelineView> {
        match &self.entries.get(&Topic::Pipeline)?.body {
            ViewBody::Pipeline(v) => Some(v),
            _ => None,
        }
    }

    pub fn shares(&self) -> Option<&thegn_proto::view::SharesView> {
        match &self.entries.get(&Topic::Shares)?.body {
            ViewBody::Shares(v) => Some(v),
            _ => None,
        }
    }

    /// Daemon notifications, once received.
    pub fn notifications(&self) -> Option<&crate::net::views::NotificationsData> {
        match &self.entries.get(&Topic::Notifications)?.body {
            ViewBody::Notifications(v) => Some(v),
            _ => None,
        }
    }

    /// Rich review topic for a worktree, when its daemon published one.
    pub fn review(&self, worktree: &str) -> Option<&crate::net::review::ReviewSnapshot> {
        match &self
            .entries
            .get(&Topic::Panel {
                worktree: worktree.to_owned(),
                section: PanelSection::Review,
            })?
            .body
        {
            ViewBody::PanelReview(v) => Some(v.as_ref()),
            _ => None,
        }
    }

    /// `worktree`'s panel, assembled from whatever of it is held: the whole
    /// panel when the daemon sends one, else the sections that have arrived (a
    /// section still missing reads as "none"). `None` before anything of it
    /// arrived.
    pub fn panel(&self, worktree: &str) -> Option<PanelData> {
        let key = |section| Topic::Panel {
            worktree: worktree.to_owned(),
            section,
        };
        if let Some(Entry {
            body: ViewBody::Panel(PanelPart::Whole(data)),
            ..
        }) = self.entries.get(&key(PanelSection::Whole))
        {
            return Some(data.clone());
        }
        let git = self
            .entries
            .get(&key(PanelSection::Git))
            .and_then(|e| match &e.body {
                ViewBody::Panel(PanelPart::Git(g)) => Some(g.clone()),
                _ => None,
            });
        let pr = self
            .entries
            .get(&key(PanelSection::Pr))
            .and_then(|e| match &e.body {
                ViewBody::Panel(PanelPart::Pr(p)) => Some(p.clone()),
                _ => None,
            });
        let ci = self
            .entries
            .get(&key(PanelSection::Ci))
            .and_then(|e| match &e.body {
                ViewBody::Panel(PanelPart::Ci(c)) => Some(c.clone()),
                _ => None,
            });
        if git.is_none() && pr.is_none() && ci.is_none() {
            return None;
        }
        let missing = || PanelErr {
            kind: PanelErrKind::None,
            detail: String::new(),
        };
        Some(PanelData {
            git: git
                .as_ref()
                .map(|g| match g {
                    Ok(status) => Ok(status.files.clone()),
                    Err(error) => Err((*error).clone()),
                })
                .unwrap_or_else(|| Err(missing())),
            index_tree: git
                .and_then(Result::ok)
                .and_then(|status| status.index_tree),
            pr: pr.unwrap_or_else(|| Err(missing())),
            ci: ci.unwrap_or_else(|| Err(missing())),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::{CiRun, GitFile};

    #[test]
    fn wire_staleness_and_optional_provenance_survive_storage() {
        let mut store = ViewStore::new();
        let topic = Topic::Panel {
            worktree: "/w".into(),
            section: PanelSection::Git,
        };
        store.apply_with_staleness(
            topic.clone(),
            2,
            3,
            Some(true),
            Some(1_700_000_000_000),
            ViewBody::Panel(PanelPart::Git(Ok(crate::net::GitStatus::default()))),
        );
        assert_eq!(store.stale(&topic), Some(true));
        assert_eq!(store.stale_since_ms(&topic), Some(1_700_000_000_000));
        store.apply(
            topic.clone(),
            2,
            4,
            ViewBody::Panel(PanelPart::Git(Ok(crate::net::GitStatus::default()))),
        );
        assert_eq!(store.stale(&topic), None, "missing metadata stays unknown");
    }

    #[test]
    fn losing_the_link_marks_everything_stale_and_a_live_frame_lifts_it() {
        let mut store = ViewStore::new();
        let topic = Topic::Panel {
            worktree: "/w".into(),
            section: PanelSection::Git,
        };
        let body = || ViewBody::Panel(PanelPart::Git(Ok(crate::net::GitStatus::default())));
        store.apply_with_staleness(topic.clone(), 1, 5, Some(false), None, body());
        store.apply(Topic::Sessions, 1, 1, ViewBody::Sessions(Vec::new()));
        assert_eq!(store.mark_all_stale(1_000), 2);
        assert_eq!(store.stale(&topic), Some(true));
        assert_eq!(store.stale_since_ms(&topic), Some(1_000));
        assert_eq!(
            store.mark_all_stale(2_000),
            0,
            "already stale: nothing to do"
        );
        assert_eq!(
            store.stale_since_ms(&topic),
            Some(1_000),
            "the first moment it went stale is kept"
        );
        // The same version, confirmed live, is accepted and clears the mark.
        let again = store.apply_with_staleness(topic.clone(), 1, 5, Some(false), None, body());
        assert_eq!(again, Applied::Updated);
        assert_eq!(store.stale(&topic), Some(false));
        // An equal version that is still stale changes nothing.
        let held = store.apply_with_staleness(topic.clone(), 1, 5, Some(true), None, body());
        assert_eq!(held, Applied::Stale);
    }

    fn sessions(ids: &[&str]) -> ViewBody {
        ViewBody::Sessions(
            ids.iter()
                .map(|i| SessionInfo {
                    id: (*i).into(),
                    ..Default::default()
                })
                .collect(),
        )
    }

    fn ids(s: &ViewStore) -> Vec<&str> {
        s.sessions()
            .unwrap()
            .iter()
            .map(|i| i.id.as_str())
            .collect()
    }

    #[test]
    fn a_newer_body_replaces_the_whole_topic_and_an_older_one_is_dropped() {
        let mut s = ViewStore::new();
        assert_eq!(
            s.apply(Topic::Sessions, 1, 1, sessions(&["a", "b"])),
            Applied::Updated
        );
        assert_eq!(
            s.apply(Topic::Sessions, 1, 2, sessions(&["c"])),
            Applied::Updated
        );
        assert_eq!(ids(&s), ["c"], "replaced, not merged");
        assert_eq!(
            s.apply(Topic::Sessions, 1, 2, sessions(&["x"])),
            Applied::Stale,
            "a repeat"
        );
        assert_eq!(
            s.apply(Topic::Sessions, 1, 1, sessions(&["y"])),
            Applied::Stale,
            "a late frame"
        );
        assert_eq!(ids(&s), ["c"]);
        assert_eq!(s.version(&Topic::Sessions), Some((1, 2)));
    }

    #[test]
    fn a_gap_in_the_revisions_loses_nothing() {
        let mut s = ViewStore::new();
        s.apply(Topic::Sessions, 1, 1, sessions(&["a"]));
        assert_eq!(
            s.apply(Topic::Sessions, 1, 9, sessions(&["z"])),
            Applied::Updated,
            "bodies are whole: skipping revisions is fine"
        );
        assert_eq!(ids(&s), ["z"]);
    }

    #[test]
    fn a_new_epoch_wins_even_with_a_lower_revision_and_the_old_one_stays_dead() {
        let mut s = ViewStore::new();
        s.apply(Topic::Sessions, 1, 40, sessions(&["old"]));
        assert_eq!(
            s.apply(Topic::Sessions, 2, 1, sessions(&["new"])),
            Applied::Updated,
            "a restarted daemon restarts its revisions"
        );
        assert_eq!(
            s.apply(Topic::Sessions, 1, 41, sessions(&["ghost"])),
            Applied::Stale,
            "a late frame of the old connection"
        );
        assert_eq!(ids(&s), ["new"]);
    }

    /// The gap marks everything stale; a reconnect that lands on a daemon with
    /// a NEW epoch (a restart: revisions start over) lifts that topic by topic
    /// as live bodies arrive, and never from a ghost of the old connection.
    #[test]
    fn a_reconnect_onto_a_new_epoch_replaces_the_stale_bodies_one_topic_at_a_time() {
        let mut s = ViewStore::new();
        s.apply_with_staleness(
            Topic::Sessions,
            1,
            40,
            Some(false),
            None,
            sessions(&["old"]),
        );
        s.apply_with_staleness(
            Topic::Worktrees,
            1,
            7,
            Some(false),
            None,
            ViewBody::Worktrees(Vec::new()),
        );
        assert_eq!(
            s.mark_all_stale(5_000),
            2,
            "the gap: everything held is unconfirmed"
        );
        assert_eq!(s.stale(&Topic::Sessions), Some(true));
        assert_eq!(ids(&s), ["old"], "still shown, as the best thing known");

        // The new daemon first sends a persisted copy of the roster (stale),
        // at revision 1 of its own epoch: it still wins over epoch 1's 40.
        assert_eq!(
            s.apply_with_staleness(
                Topic::Sessions,
                2,
                1,
                Some(true),
                Some(4_000),
                sessions(&["persisted"])
            ),
            Applied::Updated
        );
        assert_eq!(ids(&s), ["persisted"]);
        assert_eq!(
            s.stale(&Topic::Sessions),
            Some(true),
            "a persisted copy is not live"
        );
        assert_eq!(s.stale_since_ms(&Topic::Sessions), Some(4_000));

        // Then the live body: it lifts the mark.
        assert_eq!(
            s.apply_with_staleness(
                Topic::Sessions,
                2,
                2,
                Some(false),
                None,
                sessions(&["live"])
            ),
            Applied::Updated
        );
        assert_eq!(ids(&s), ["live"]);
        assert_eq!(s.stale(&Topic::Sessions), Some(false));
        assert_eq!(s.stale_since_ms(&Topic::Sessions), None);

        // A frame of the old connection arriving late changes nothing.
        assert_eq!(
            s.apply_with_staleness(
                Topic::Sessions,
                1,
                41,
                Some(false),
                None,
                sessions(&["ghost"])
            ),
            Applied::Stale
        );
        assert_eq!(ids(&s), ["live"]);

        // A topic the new daemon has not sent yet is still marked stale.
        assert_eq!(s.stale(&Topic::Worktrees), Some(true));
    }

    #[test]
    fn revision_zero_is_an_unversioned_body_and_always_applies() {
        let mut s = ViewStore::new();
        s.apply(Topic::Sessions, 1, 5, sessions(&["a"]));
        assert_eq!(
            s.apply(Topic::Sessions, 0, 0, sessions(&["b"])),
            Applied::Updated
        );
        assert_eq!(
            s.apply(Topic::Sessions, 0, 0, sessions(&["c"])),
            Applied::Updated
        );
        assert_eq!(ids(&s), ["c"]);
    }

    #[test]
    fn unknown_topics_and_bodies_are_tolerated_and_never_stored() {
        let mut s = ViewStore::new();
        assert_eq!(
            s.apply(Topic::Other("pins".into()), 1, 1, ViewBody::Unknown),
            Applied::Stale
        );
        assert_eq!(
            s.apply(Topic::Sessions, 1, 1, ViewBody::Unknown),
            Applied::Stale
        );
        assert!(s.is_empty());
        assert_eq!(s.unknown_seen(), 2);
    }

    #[test]
    fn an_ended_topic_is_forgotten_and_may_start_over() {
        let mut s = ViewStore::new();
        s.apply(Topic::Sessions, 1, 7, sessions(&["a"]));
        assert!(s.remove(&Topic::Sessions));
        assert!(!s.remove(&Topic::Sessions));
        assert!(s.sessions().is_none());
        assert_eq!(
            s.apply(Topic::Sessions, 1, 1, sessions(&["b"])),
            Applied::Updated,
            "a re-created topic restarts at 1"
        );
    }

    #[test]
    fn the_sidebar_detail_is_held_like_any_other_topic() {
        use crate::sidebar_state::{SidebarDetail, WorktreeDetail};
        let mut s = ViewStore::new();
        assert!(
            s.sidebar().is_none(),
            "nothing until the daemon publishes it"
        );
        let body = |dirty| {
            ViewBody::Sidebar(SidebarDetail {
                worktrees: vec![WorktreeDetail {
                    path: "/w".into(),
                    dirty,
                    ..Default::default()
                }],
                ..Default::default()
            })
        };
        assert_eq!(s.apply(Topic::Sidebar, 1, 1, body(2)), Applied::Updated);
        assert_eq!(s.apply(Topic::Sidebar, 1, 1, body(9)), Applied::Stale);
        assert_eq!(
            s.sidebar().and_then(|d| d.get("/w")).map(|w| w.dirty),
            Some(2)
        );
        assert!(s.remove(&Topic::Sidebar) && s.sidebar().is_none());
    }

    fn whole(file: &str) -> PanelData {
        PanelData {
            index_tree: Some("tree-from-git-topic".into()),
            git: Ok(vec![GitFile {
                code: " M".into(),
                path: file.into(),
                blob: String::new(),
            }]),
            pr: Ok(None),
            ci: Ok(vec![]),
        }
    }

    #[test]
    fn the_panel_reads_the_same_whether_it_arrives_whole_or_in_sections() {
        let mut whole_store = ViewStore::new();
        whole_store.apply(
            Topic::panel("/w"),
            1,
            1,
            ViewBody::Panel(PanelPart::Whole(whole("a.rs"))),
        );
        let mut split = ViewStore::new();
        let sec = |section| Topic::Panel {
            worktree: "/w".into(),
            section,
        };
        assert!(split.panel("/w").is_none(), "nothing yet");
        split.apply(
            sec(PanelSection::Git),
            1,
            1,
            ViewBody::Panel(PanelPart::Git(Ok(crate::net::GitStatus {
                files: whole("a.rs").git.unwrap(),
                index_tree: Some("tree-from-git-topic".into()),
            }))),
        );
        let partial = split.panel("/w").unwrap();
        assert_eq!(partial.git, whole("a.rs").git);
        assert_eq!(partial.index_tree.as_deref(), Some("tree-from-git-topic"));
        assert_eq!(
            partial.pr.unwrap_err().kind,
            PanelErrKind::None,
            "a section not here yet reads as none"
        );
        split.apply(
            sec(PanelSection::Pr),
            1,
            1,
            ViewBody::Panel(PanelPart::Pr(Ok(None))),
        );
        split.apply(
            sec(PanelSection::Ci),
            1,
            1,
            ViewBody::Panel(PanelPart::Ci(Ok(Vec::<CiRun>::new()))),
        );
        assert_eq!(split.panel("/w"), whole_store.panel("/w"));
        assert!(whole_store.panel("/other").is_none());
    }
    #[test]
    fn a_body_that_could_not_be_read_marks_the_topic_and_keeps_the_last_good_copy_stale() {
        let mut s = ViewStore::new();
        s.apply(Topic::Sessions, 1, 1, sessions(&["a"]));
        assert!(!s.unreadable(&Topic::Sessions));
        assert_eq!(
            s.apply_with_staleness(Topic::Sessions, 1, 2, None, Some(7), ViewBody::Malformed),
            Applied::Unreadable
        );
        assert!(s.unreadable(&Topic::Sessions));
        assert_eq!(ids(&s), ["a"], "the last readable body is still held");
        assert_eq!(
            s.stale(&Topic::Sessions),
            Some(true),
            "and drawn by the stale rules"
        );
        assert_eq!(s.stale_since_ms(&Topic::Sessions), Some(7));
        // The same stamp again changes nothing (a retry that gets the same body).
        assert_eq!(
            s.apply(Topic::Sessions, 1, 2, ViewBody::Malformed),
            Applied::Stale
        );
        // An older readable body does not hide the marker.
        assert_eq!(
            s.apply(Topic::Sessions, 1, 1, sessions(&["old"])),
            Applied::Stale
        );
        assert!(s.unreadable(&Topic::Sessions));
        // A newer readable body clears it.
        assert_eq!(
            s.apply(Topic::Sessions, 1, 3, sessions(&["b"])),
            Applied::Updated
        );
        assert!(!s.unreadable(&Topic::Sessions));
        assert_eq!(ids(&s), ["b"]);
    }

    #[test]
    fn an_unreadable_topic_with_nothing_held_is_unreadable_not_empty() {
        let mut s = ViewStore::new();
        assert_eq!(
            s.apply(Topic::Pipeline, 1, 1, ViewBody::Malformed),
            Applied::Unreadable
        );
        assert!(s.unreadable(&Topic::Pipeline));
        assert!(s.pipeline().is_none());
        assert_eq!(s.unreadable_topics().count(), 1);
        assert!(
            s.remove(&Topic::Pipeline),
            "ending the topic forgets the marker"
        );
        assert!(!s.unreadable(&Topic::Pipeline));
    }
}
