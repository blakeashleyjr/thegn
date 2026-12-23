//! Loop-owned state for the docked Media section.

use std::collections::HashSet;
use thegn_core::media::{MAX_QUEUE_ITEMS, MAX_SOURCES, QueuePage};
use thegn_core::media::{MediaCaps, MediaState, QueueItem};

use crate::media_art::ArtMosaic;

pub(crate) type MediaIdentity = (String, Option<String>);

/// A queue row and the player whose snapshot the queue was fetched for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QueueItemLease {
    pub(crate) id: String,
    pub(crate) player: String,
    pub(crate) generation: u64,
}

/// Generation and snapshot identity attached to every asynchronous media
/// request. A matching track alone is not sufficient: it may disappear and
/// return while an older response is still in flight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MediaRequest {
    pub(crate) generation: u64,
    pub(crate) watcher_generation: u64,
    pub(crate) identity: Option<MediaIdentity>,
}

#[derive(Debug)]
pub(crate) struct MediaQueueDelivery {
    pub(crate) request: MediaRequest,
    pub(crate) queue: Result<QueuePage, String>,
}

#[derive(Debug)]
pub(crate) struct MediaSourcesDelivery {
    pub(crate) request: MediaRequest,
    /// Err means the listing failed or timed out; its text is for logs only.
    pub(crate) sources: Result<Vec<String>, String>,
}

/// Source/queue selection and identity-checked asynchronous decoration. Late
/// queue or art deliveries are ignored after a player/track change.
#[derive(Debug, Default)]
pub(crate) struct MediaPanelState {
    pub(crate) sources: Vec<String>,
    pub(crate) sources_truncated: bool,
    pub(crate) sources_unavailable: bool,
    pub(crate) queue: Vec<QueueItem>,
    pub(crate) queue_truncated: usize,
    pub(crate) queue_error: Option<String>,
    pub(crate) art: Option<ArtMosaic>,
    pub(crate) health: crate::media_watch::MediaHealth,
    caps: Option<MediaCaps>,
    generation: u64,
    watcher_generation: u64,
    snapshot_identity: Option<MediaIdentity>,
    queue_identity: Option<MediaIdentity>,
    queue_request: Option<MediaRequest>,
    sources_stale: bool,
    art_identity: Option<String>,
    art_requested: Option<String>,
    art_enabled: bool,
}

impl MediaPanelState {
    fn identity(state: &MediaState) -> (String, Option<String>) {
        (
            state.player.clone(),
            state.track_id.clone().or_else(|| Some(state.now_playing())),
        )
    }

    pub(crate) fn sync_snapshot(
        &mut self,
        state: Option<&MediaState>,
        caps: Option<MediaCaps>,
        watcher_generation: u64,
    ) {
        let watcher_changed = self.watcher_generation != watcher_generation;
        if watcher_changed {
            // A config/player restart invalidates requests even when the old
            // snapshot is still displayed and compares equal to the next one.
            self.watcher_generation = watcher_generation;
            self.generation = self.generation.wrapping_add(1);
            self.clear_queue();
            self.queue_identity = None;
            self.queue_request = state
                .map(Self::identity)
                .map(|identity| self.request_for(Some(identity)));
            self.sources_stale = true;
        }
        let Some(state) = state else {
            // Only a transition into "no player" (or a watcher restart)
            // invalidates the source list. Re-marking it stale on every loop
            // turn respawned the listing each wake and wiped its delivery.
            if watcher_changed || self.snapshot_identity.is_some() {
                self.sources.clear();
                self.sources_truncated = false;
                self.sources_unavailable = false;
                self.sources_stale = true;
            }
            self.clear_queue();
            self.caps = None;
            if self.snapshot_identity.is_some() {
                self.generation = self.generation.wrapping_add(1);
            }
            self.snapshot_identity = None;
            self.art = None;
            self.queue_identity = None;
            self.queue_request = None;
            self.art_identity = None;
            self.art_requested = None;
            return;
        };
        self.caps = caps;
        let identity = Self::identity(state);
        if self.snapshot_identity.as_ref() != Some(&identity) {
            self.generation = self.generation.wrapping_add(1);
            self.snapshot_identity = Some(identity.clone());
            self.clear_queue();
            self.queue_identity = None;
            self.queue_request = Some(self.request_for(Some(identity)));
            self.sources_stale = true;
        }
        if self.art_identity.as_deref() != state.art_url.as_deref() {
            self.art = None;
            self.art_identity = None;
        }
        // Pending fetches track the snapshot URL independently of the cached
        // artwork. In particular, an in-flight URL must be released when the
        // snapshot removes art even though both cached URLs are `None`.
        if self.art_requested.as_deref() != state.art_url.as_deref() {
            self.art_requested = None;
        }
    }

    fn request_for(&self, identity: Option<MediaIdentity>) -> MediaRequest {
        MediaRequest {
            generation: self.generation,
            watcher_generation: self.watcher_generation,
            identity,
        }
    }

    pub(crate) fn begin_request(&mut self, state: Option<&MediaState>) {
        self.generation = self.generation.wrapping_add(1);
        // A refresh of the same player/track keeps the last good rows visible
        // (THE-497); clearing `queue_identity` keeps them non-dispatchable until
        // a fresh page or a failed read re-binds them. Rows only ever belong to
        // `snapshot_identity` (every identity change clears them), so compare
        // against that: `queue_identity` is already `None` while an earlier
        // refresh is in flight, and a second open must not wipe the rows.
        let identity = state.map(Self::identity);
        if self.snapshot_identity != identity {
            self.clear_queue();
        }
        self.snapshot_identity = identity;
        self.queue_identity = None;
        self.queue_request = state
            .map(Self::identity)
            .map(|identity| self.request_for(Some(identity)));
        self.sources_stale = true;
        if let Some(state) = state
            && self.art_identity.as_deref() != state.art_url.as_deref()
        {
            self.art = None;
            self.art_identity = None;
            self.art_requested = None;
        }
        // An explicit panel open is a retry point after a failed fetch, while
        // repeated loop turns must not create duplicate in-flight decoders.
        self.art_requested = None;
    }

    pub(crate) fn cancel_art_request(&mut self) {
        self.art_requested = None;
    }

    pub(crate) fn take_queue_request(
        &mut self,
        state: Option<&MediaState>,
    ) -> Option<MediaRequest> {
        let request = self.queue_request.take()?;
        if request.generation == self.generation
            && request.watcher_generation == self.watcher_generation
            && request.identity.as_ref() == state.map(Self::identity).as_ref()
        {
            Some(request)
        } else {
            None
        }
    }

    pub(crate) fn take_sources_request(
        &mut self,
        state: Option<&MediaState>,
    ) -> Option<MediaRequest> {
        if !self.sources_stale {
            return None;
        }
        self.sources_stale = false;
        Some(self.request_for(state.map(Self::identity)))
    }

    /// Vec-shaped test entry point; delegates to `set_queue_page`.
    #[cfg(test)]
    pub(crate) fn set_queue(
        &mut self,
        request: MediaRequest,
        state: Option<&MediaState>,
        queue: Result<Vec<QueueItem>, String>,
    ) {
        self.set_queue_page(request, state, queue.map(QueuePage::from_rows));
    }

    pub(crate) fn set_queue_page(
        &mut self,
        request: MediaRequest,
        state: Option<&MediaState>,
        page: Result<QueuePage, String>,
    ) {
        let Some(state) = state else { return };
        if request.generation == self.generation
            && request.watcher_generation == self.watcher_generation
            && request.identity.as_ref() == Some(&Self::identity(state))
        {
            self.queue_identity = Some(Self::identity(state));
            match page {
                Ok(mut page) => {
                    self.queue_truncated =
                        page.hidden() + page.items.len().saturating_sub(MAX_QUEUE_ITEMS);
                    page.items.truncate(MAX_QUEUE_ITEMS);
                    self.queue = page.items;
                    self.queue_error = None;
                }
                Err(error) => {
                    // Keep the last known rows visible for this identity, but
                    // mark the read as unavailable and refuse to dispatch them.
                    self.queue_error = Some(error);
                }
            }
        }
    }

    fn clear_queue(&mut self) {
        self.queue.clear();
        self.queue_truncated = 0;
        self.queue_error = None;
    }

    pub(crate) fn set_sources(
        &mut self,
        request: MediaRequest,
        state: Option<&MediaState>,
        sources: Vec<String>,
    ) {
        if !self.accepts_sources(&request, state) {
            return;
        }
        self.sources_unavailable = false;
        let mut unique = Vec::with_capacity(sources.len().min(MAX_SOURCES));
        let mut seen = HashSet::with_capacity(sources.len().min(MAX_SOURCES));
        self.sources_truncated = false;
        for source in &sources {
            if !source.is_empty() && seen.insert(source.as_str()) {
                if unique.len() == MAX_SOURCES {
                    self.sources_truncated = true;
                    break;
                }
                unique.push(source.clone());
            }
        }
        self.sources = unique;
    }

    /// Returns whether a source result still matches the active request and snapshot.
    fn accepts_sources(&self, request: &MediaRequest, state: Option<&MediaState>) -> bool {
        request.generation == self.generation
            && request.watcher_generation == self.watcher_generation
            && request.identity.as_ref() == state.map(Self::identity).as_ref()
    }

    /// Err keeps the last known rows and marks them; stale results are ignored.
    pub(crate) fn set_sources_result(
        &mut self,
        request: MediaRequest,
        state: Option<&MediaState>,
        sources: Result<Vec<String>, String>,
    ) {
        match sources {
            Ok(sources) => self.set_sources(request, state, sources),
            Err(_) if self.accepts_sources(&request, state) => {
                self.sources_unavailable = true;
            }
            Err(_) => {}
        }
    }

    pub(crate) fn set_art(&mut self, state: Option<&MediaState>, art: ArtMosaic) {
        if state.and_then(|s| s.art_url.as_deref()) == Some(art.url.as_str()) {
            self.art_requested = None;
            self.art_identity = Some(art.url.clone());
            self.art = Some(art);
        }
    }

    pub(crate) fn set_art_enabled(&mut self, enabled: bool) {
        self.art_enabled = enabled;
        if !enabled {
            self.art = None;
            self.art_identity = None;
            self.art_requested = None;
        }
    }

    pub(crate) fn art_visible(&self) -> bool {
        self.art_enabled
    }

    pub(crate) fn wants_art(
        &mut self,
        state: Option<&MediaState>,
        show_art: bool,
    ) -> Option<String> {
        if !show_art || !self.art_enabled {
            return None;
        }
        let url = state?.art_url.as_ref()?;
        if url.len() > crate::media_art::MAX_URL_LEN {
            return None;
        }
        if self.art_identity.as_deref() == Some(url.as_str())
            || self.art_requested.as_deref() == Some(url.as_str())
        {
            return None;
        }
        self.art_requested = Some(url.clone());
        Some(url.clone())
    }

    #[cfg(test)]
    pub(crate) fn needs_queue(&self, state: Option<&MediaState>) -> bool {
        state.is_some() && self.queue_request.is_some()
    }

    pub(crate) fn caps(&self) -> Option<MediaCaps> {
        self.caps
    }

    pub(crate) fn source_at(&self, index: usize) -> Option<&str> {
        self.sources.get(index).map(String::as_str)
    }

    pub(crate) fn queue_at(&self, index: usize) -> Option<&QueueItem> {
        index
            .checked_sub(self.sources.len())
            .and_then(|i| self.queue.get(i))
    }

    pub(crate) fn queue_lease_at(&self, index: usize) -> Option<QueueItemLease> {
        if self.queue_error.is_some() {
            return None;
        }
        let item = self.queue_at(index)?;
        let (player, _) = self.queue_identity.as_ref()?;
        Some(QueueItemLease {
            id: item.id.clone(),
            player: player.clone(),
            generation: self.watcher_generation,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> MediaState {
        MediaState {
            player: "player".into(),
            title: "track".into(),
            art_url: Some("file:///cover.jpg".into()),
            ..Default::default()
        }
    }

    #[test]
    fn queue_request_is_single_flight_per_snapshot_identity() {
        let mut panel = MediaPanelState::default();
        let current = state();
        panel.sync_snapshot(Some(&current), Some(MediaCaps::default()), 0);
        assert!(panel.needs_queue(Some(&current)));
        panel.begin_request(Some(&current));
        let _ = panel.take_queue_request(Some(&current));
        assert!(!panel.needs_queue(Some(&current)));
        let mut changed = current.clone();
        changed.track_id = Some("next".into());
        panel.sync_snapshot(Some(&changed), Some(MediaCaps::default()), 0);
        assert!(panel.needs_queue(Some(&changed)));
    }

    #[test]
    fn artwork_request_is_single_flight_until_delivery_or_reopen() {
        let mut panel = MediaPanelState::default();
        let current = state();
        panel.set_art_enabled(true);
        assert!(panel.wants_art(Some(&current), true).is_some());
        assert!(panel.wants_art(Some(&current), true).is_none());
        panel.begin_request(Some(&current));
        assert!(panel.wants_art(Some(&current), true).is_some());
    }

    /// Regression: every loop turn calls `sync_snapshot` before `wants_art`.
    /// While the first fetch was in flight that cleared `art_requested`, so
    /// each wake respawned the fetch (superseding the previous one).
    #[test]
    fn steady_snapshot_keeps_the_in_flight_art_request() {
        let mut panel = MediaPanelState::default();
        let current = state();
        panel.set_art_enabled(true);
        panel.sync_snapshot(Some(&current), Some(MediaCaps::default()), 0);
        assert!(panel.wants_art(Some(&current), true).is_some());
        panel.sync_snapshot(Some(&current), Some(MediaCaps::default()), 0);
        assert!(panel.wants_art(Some(&current), true).is_none());

        let changed = MediaState {
            art_url: Some("file:///other.jpg".into()),
            ..current
        };
        panel.sync_snapshot(Some(&changed), Some(MediaCaps::default()), 0);
        assert_eq!(
            panel.wants_art(Some(&changed), true).as_deref(),
            Some("file:///other.jpg")
        );
    }

    #[test]
    fn removed_art_url_releases_request_and_allows_a_returning_url() {
        let mut panel = MediaPanelState::default();
        let current = state();
        panel.set_art_enabled(true);
        panel.sync_snapshot(Some(&current), Some(MediaCaps::default()), 0);
        assert_eq!(
            panel.wants_art(Some(&current), true).as_deref(),
            Some("file:///cover.jpg")
        );

        let removed = MediaState {
            art_url: None,
            ..current.clone()
        };
        panel.sync_snapshot(Some(&removed), Some(MediaCaps::default()), 0);
        assert!(panel.art_requested.is_none());
        panel.set_art(
            Some(&removed),
            ArtMosaic {
                url: "file:///cover.jpg".into(),
                lines: Vec::new(),
            },
        );
        assert!(panel.art.is_none());

        panel.sync_snapshot(Some(&current), Some(MediaCaps::default()), 0);
        assert_eq!(
            panel.wants_art(Some(&current), true).as_deref(),
            Some("file:///cover.jpg")
        );
    }

    /// Regression: with no player, every loop turn's `sync_snapshot(None)`
    /// cleared the delivered source list and re-armed the listing request, so
    /// the open Media section respawned a listing on each wake.
    #[test]
    fn steady_no_player_snapshot_keeps_sources_and_does_not_relist() {
        let mut panel = MediaPanelState::default();
        panel.sync_snapshot(None, None, 0);
        panel.begin_request(None);
        let request = panel.take_sources_request(None).expect("first listing");
        panel.set_sources(request, None, vec!["mpd".into()]);
        panel.sync_snapshot(None, None, 0);
        assert_eq!(panel.sources, ["mpd"]);
        assert!(panel.take_sources_request(None).is_none());

        // A watcher restart still invalidates the list.
        panel.sync_snapshot(None, None, 1);
        assert!(panel.sources.is_empty());
        assert!(panel.take_sources_request(None).is_some());
    }

    #[test]
    fn oversized_art_url_is_not_requested_or_retained() {
        let mut panel = MediaPanelState::default();
        panel.set_art_enabled(true);
        let oversized = MediaState {
            art_url: Some(format!(
                "https://example.com/{}",
                "a".repeat(crate::media_art::MAX_URL_LEN)
            )),
            ..state()
        };
        assert!(panel.wants_art(Some(&oversized), true).is_none());
        assert!(panel.art_requested.is_none());
    }

    #[test]
    fn disabling_art_clears_cached_art_and_hides_it() {
        let mut panel = MediaPanelState::default();
        assert!(!panel.art_visible());
        panel.set_art_enabled(true);
        assert!(panel.art_visible());
        panel.set_art_enabled(false);
        assert!(!panel.art_visible());
        assert!(panel.art.is_none());
    }

    #[test]
    fn source_delivery_is_deduplicated_and_is_identity_checked() {
        let mut panel = MediaPanelState::default();
        let first = state();
        panel.sync_snapshot(Some(&first), Some(MediaCaps::default()), 0);
        let request = panel.take_sources_request(Some(&first)).unwrap();
        panel.set_sources(
            request.clone(),
            Some(&first),
            vec!["one".into(), "one".into(), "two".into(), String::new()],
        );
        assert_eq!(panel.sources, ["one", "two"]);

        let mut returned = first.clone();
        returned.track_id = Some("next".into());
        panel.sync_snapshot(Some(&returned), Some(MediaCaps::default()), 0);
        let current = panel.take_sources_request(Some(&returned)).unwrap();
        panel.set_sources(request, Some(&returned), vec!["stale".into()]);
        assert_eq!(panel.sources, ["one", "two"]);
        panel.set_sources(current, Some(&returned), vec!["new".into(), "new".into()]);
        assert_eq!(panel.sources, ["new"]);
    }

    #[test]
    fn source_delivery_caps_unique_rows_in_first_seen_order() {
        let mut panel = MediaPanelState::default();
        let current = state();
        panel.sync_snapshot(Some(&current), Some(MediaCaps::default()), 0);
        let request = panel.take_sources_request(Some(&current)).unwrap();
        let sources = (0..MAX_SOURCES + 10)
            .map(|index| format!("source-{index}"))
            .collect();
        panel.set_sources(request, Some(&current), sources);

        assert_eq!(panel.sources.len(), MAX_SOURCES);
        assert!(panel.sources_truncated);
        assert_eq!(panel.sources.first().map(String::as_str), Some("source-0"));
        assert_eq!(
            panel.sources[MAX_SOURCES - 1],
            format!("source-{}", MAX_SOURCES - 1)
        );
    }

    #[test]
    fn queue_delivery_caps_rows_and_records_dropped_count() {
        let mut panel = MediaPanelState::default();
        let current = state();
        panel.begin_request(Some(&current));
        let request = panel.take_queue_request(Some(&current)).unwrap();
        let queue = (0..MAX_QUEUE_ITEMS * 2)
            .map(|index| QueueItem {
                id: index.to_string(),
                ..Default::default()
            })
            .collect();
        panel.set_queue(request, Some(&current), Ok(queue));

        assert_eq!(panel.queue.len(), MAX_QUEUE_ITEMS);
        assert_eq!(panel.queue_truncated, MAX_QUEUE_ITEMS);
    }

    #[test]
    fn queue_lease_carries_the_player_that_listed_the_queue() {
        let mut panel = MediaPanelState::default();
        let current = state();
        panel.begin_request(Some(&current));
        let request = panel.take_queue_request(Some(&current)).unwrap();
        panel.set_queue(
            request,
            Some(&current),
            Ok(vec![QueueItem {
                id: "q1".into(),
                ..Default::default()
            }]),
        );

        assert_eq!(
            panel.queue_lease_at(0),
            Some(QueueItemLease {
                id: "q1".into(),
                player: "player".into(),
                generation: 0,
            })
        );
    }

    #[test]
    fn queue_lease_is_none_after_the_player_changes() {
        let mut panel = MediaPanelState::default();
        let current = state();
        panel.begin_request(Some(&current));
        let request = panel.take_queue_request(Some(&current)).unwrap();
        panel.set_queue(
            request,
            Some(&current),
            Ok(vec![QueueItem {
                id: "q1".into(),
                ..Default::default()
            }]),
        );

        let changed = MediaState {
            player: "other".into(),
            ..current
        };
        panel.sync_snapshot(Some(&changed), Some(MediaCaps::default()), 0);

        assert_eq!(panel.queue_lease_at(0), None);
    }

    #[test]
    fn same_identity_after_generation_change_rejects_old_queue_delivery() {
        let mut panel = MediaPanelState::default();
        let current = state();
        panel.sync_snapshot(Some(&current), Some(MediaCaps::default()), 0);
        let old = panel.take_queue_request(Some(&current)).unwrap();
        panel.begin_request(Some(&current));
        let fresh = panel.take_queue_request(Some(&current)).unwrap();
        panel.set_queue(
            old,
            Some(&current),
            Ok(vec![QueueItem {
                title: "stale".into(),
                ..Default::default()
            }]),
        );
        assert!(panel.queue.is_empty());
        panel.set_queue(
            fresh,
            Some(&current),
            Ok(vec![QueueItem {
                title: "fresh".into(),
                ..Default::default()
            }]),
        );
        assert_eq!(panel.queue[0].title, "fresh");
    }

    #[test]
    fn watcher_restart_rejects_old_queue_and_source_deliveries() {
        let mut panel = MediaPanelState::default();
        let current = state();
        panel.sync_snapshot(Some(&current), Some(MediaCaps::default()), 1);
        let old_queue = panel.take_queue_request(Some(&current)).unwrap();
        let old_sources = panel.take_sources_request(Some(&current)).unwrap();

        // The displayed snapshot has not changed yet, but the selected
        // provider/config has restarted the watcher.
        panel.sync_snapshot(Some(&current), Some(MediaCaps::default()), 2);
        panel.set_queue(
            old_queue,
            Some(&current),
            Ok(vec![QueueItem {
                title: "stale".into(),
                ..Default::default()
            }]),
        );
        panel.set_sources(old_sources, Some(&current), vec!["stale".into()]);
        assert!(panel.queue.is_empty());
        assert!(panel.sources.is_empty());
    }

    #[test]
    fn queue_page_delivery_reports_backend_hidden_rows() {
        let mut panel = MediaPanelState::default();
        let current = state();
        panel.begin_request(Some(&current));
        let request = panel.take_queue_request(Some(&current)).unwrap();
        panel.set_queue_page(
            request,
            Some(&current),
            Ok(QueuePage {
                items: (0..3)
                    .map(|index| QueueItem {
                        id: format!("row-{index}"),
                        ..Default::default()
                    })
                    .collect(),
                total: 900,
            }),
        );

        assert_eq!(panel.queue.len(), 3);
        assert_eq!(panel.queue_truncated, 897);
    }

    #[test]
    fn failed_queue_refresh_keeps_last_good_rows_but_disables_them() {
        let mut panel = MediaPanelState::default();
        let current = state();
        panel.begin_request(Some(&current));
        let first = panel.take_queue_request(Some(&current)).unwrap();
        panel.set_queue(
            first,
            Some(&current),
            Ok(vec![QueueItem {
                id: "q1".into(),
                ..Default::default()
            }]),
        );

        panel.begin_request(Some(&current));
        let refresh = panel.take_queue_request(Some(&current)).unwrap();
        panel.set_queue_page(refresh, Some(&current), Err("provider unavailable".into()));

        assert_eq!(panel.queue.len(), 1);
        assert_eq!(panel.queue[0].id, "q1");
        assert_eq!(panel.queue_error.as_deref(), Some("provider unavailable"));
        assert_eq!(panel.queue_lease_at(0), None);

        panel.begin_request(Some(&current));
        let empty_refresh = panel.take_queue_request(Some(&current)).unwrap();
        panel.set_queue_page(
            empty_refresh,
            Some(&current),
            Ok(QueuePage {
                items: Vec::new(),
                total: 0,
            }),
        );
        assert!(panel.queue.is_empty());
        assert_eq!(panel.queue_error, None);
    }

    /// Regression: a second panel open while the first refresh was still in
    /// flight saw `queue_identity == None` and cleared the kept rows, so the
    /// queue flashed empty until the new page arrived (THE-497).
    #[test]
    fn repeated_open_before_delivery_keeps_last_good_rows() {
        let mut panel = MediaPanelState::default();
        let current = state();
        panel.begin_request(Some(&current));
        let first = panel.take_queue_request(Some(&current)).unwrap();
        panel.set_queue(
            first,
            Some(&current),
            Ok(vec![QueueItem {
                id: "q1".into(),
                ..Default::default()
            }]),
        );

        panel.begin_request(Some(&current));
        let _in_flight = panel.take_queue_request(Some(&current)).unwrap();
        panel.begin_request(Some(&current));
        assert_eq!(panel.queue.len(), 1);
        assert_eq!(panel.queue[0].id, "q1");
        assert_eq!(panel.queue_lease_at(0), None);

        // A different track still drops the old rows.
        let mut changed = current.clone();
        changed.track_id = Some("next".into());
        panel.begin_request(Some(&changed));
        assert!(panel.queue.is_empty());
    }

    #[test]
    fn failed_source_listing_keeps_last_known_sources_and_marks_them() {
        let mut panel = MediaPanelState::default();
        let current = state();
        panel.sync_snapshot(Some(&current), Some(MediaCaps::default()), 0);
        let initial = panel.take_sources_request(Some(&current)).unwrap();
        panel.set_sources(initial, Some(&current), vec!["one".into()]);

        panel.begin_request(Some(&current));
        let request = panel.take_sources_request(Some(&current)).unwrap();
        panel.set_sources_result(request, Some(&current), Err("boom".into()));

        assert_eq!(panel.sources, ["one"]);
        assert!(panel.sources_unavailable);
    }

    #[test]
    fn stale_failed_source_delivery_is_ignored() {
        let mut panel = MediaPanelState::default();
        let current = state();
        panel.sync_snapshot(Some(&current), Some(MediaCaps::default()), 0);
        let request = panel.take_sources_request(Some(&current)).unwrap();

        let mut changed = current.clone();
        changed.track_id = Some("next".into());
        panel.sync_snapshot(Some(&changed), Some(MediaCaps::default()), 0);
        panel.set_sources_result(request, Some(&changed), Err("boom".into()));

        assert!(!panel.sources_unavailable);
    }

    #[test]
    fn successful_source_delivery_clears_the_unavailable_mark() {
        let mut panel = MediaPanelState::default();
        let current = state();
        panel.sync_snapshot(Some(&current), Some(MediaCaps::default()), 0);
        let failed = panel.take_sources_request(Some(&current)).unwrap();
        panel.set_sources_result(failed, Some(&current), Err("boom".into()));
        assert!(panel.sources_unavailable);

        panel.begin_request(Some(&current));
        let successful = panel.take_sources_request(Some(&current)).unwrap();
        panel.set_sources_result(successful, Some(&current), Ok(vec!["two".into()]));
        assert_eq!(panel.sources, ["two"]);
        assert!(!panel.sources_unavailable);

        panel.sync_snapshot(None, None, 0);
        assert!(!panel.sources_unavailable);
    }
}
