//! Pure decoders for Windows SMTC values — no `windows` dependency, so they
//! compile and unit-test on a Linux CI box. The Windows-only `smtc` backend
//! passes the raw WinRT enum discriminants + `TimeSpan` tick counts in here.

use std::time::Duration;

use crate::model::{LoopMode, MediaKind, MediaState, PlaybackState};
use crate::{MediaCaps, MediaError};

/// Largest position or delta representable by a WinRT `TimeSpan` (100 ns
/// ticks). Inputs beyond this signed range are rejected instead of clamped.
pub(crate) const MAX_SMTC_TICKS: u128 = i64::MAX as u128;

/// Fold raw SMTC metadata into the normalized state while it is still in the
/// pure, Linux-testable decoder. WinRT's `HSTRING` values are provider input;
/// clip them before they cross into the rest of the media pipeline.
#[allow(clippy::too_many_arguments)] // pure decoder mirrors the WinRT reads 1:1
pub(crate) fn decode_metadata(
    player: &str,
    title: &str,
    artist: &str,
    album: &str,
    state: PlaybackState,
    position: Option<Duration>,
    length: Option<Duration>,
    shuffle: Option<bool>,
    loop_mode: Option<LoopMode>,
    caps: SessionCaps,
    playback_type: Option<i32>,
) -> MediaState {
    let player = crate::helper::clip_field(player);
    let kind = match playback_type {
        // MediaPlaybackType: Unknown=0, Music=1, Video=2, Image=3.
        Some(0 | 3) => MediaKind::Unknown,
        Some(2) => MediaKind::Video,
        Some(1) => MediaKind::Audio,
        _ => MediaKind::from_hints(&player, None, None),
    };
    MediaState {
        player: player.clone(),
        title: crate::helper::clip_field(title),
        artist: crate::helper::clip_field(artist),
        album: crate::helper::clip_field(album),
        state,
        position,
        length,
        shuffle,
        loop_mode,
        volume: None,
        can_go_next: caps.can_go_next,
        can_go_previous: caps.can_go_previous,
        art_url: None,
        kind,
        can_seek: caps.can_seek,
        track_id: None,
    }
}

/// Raw, best-effort reads from one SMTC session's playback controls.
/// `None` means the individual WinRT property read failed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ControlFlags {
    pub(crate) play: Option<bool>,
    pub(crate) pause: Option<bool>,
    pub(crate) next: Option<bool>,
    pub(crate) previous: Option<bool>,
    pub(crate) position: Option<bool>,
    pub(crate) shuffle: Option<bool>,
    pub(crate) repeat: Option<bool>,
}

/// A mutating SMTC operation whose support can be reported by the live
/// session. `PlayPause` selects the matching play/pause flag from status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionAction {
    PlayPause,
    Next,
    Previous,
    Seek,
    Shuffle,
    Repeat,
}

/// Whether a single captured session advertises an action. Unknown status and
/// unreadable/missing flags fail closed; SMTC status values are Playing=4,
/// Paused=5, Stopped=3.
pub(crate) fn action_available(
    flags: Option<ControlFlags>,
    status: Option<i32>,
    action: SessionAction,
) -> bool {
    let flags = flags.unwrap_or_default();
    match action {
        SessionAction::PlayPause => match status {
            Some(4) => flags.pause.unwrap_or(false),
            Some(3 | 5) => flags.play.unwrap_or(false),
            _ => false,
        },
        SessionAction::Next => flags.next.unwrap_or(false),
        SessionAction::Previous => flags.previous.unwrap_or(false),
        SessionAction::Seek => flags.position.unwrap_or(false),
        SessionAction::Shuffle => flags.shuffle.unwrap_or(false),
        SessionAction::Repeat => flags.repeat.unwrap_or(false),
    }
}

pub(crate) fn require_action(
    flags: Option<ControlFlags>,
    status: Option<i32>,
    action: SessionAction,
) -> Result<(), MediaError> {
    if action_available(flags, status, action) {
        Ok(())
    } else {
        Err(MediaError::Unsupported(format!(
            "SMTC session does not enable {action:?}"
        )))
    }
}

/// Action availability derived from a session's live playback controls.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SessionCaps {
    pub(crate) can_go_next: bool,
    pub(crate) can_go_previous: bool,
    pub(crate) can_seek: bool,
    pub(crate) shuffle: bool,
    pub(crate) loop_mode: bool,
}

/// Missing Controls or any unreadable individual flag is conservatively false.
pub(crate) fn session_caps(flags: Option<ControlFlags>) -> SessionCaps {
    let flags = flags.unwrap_or_default();
    SessionCaps {
        can_go_next: flags.next.unwrap_or(false),
        can_go_previous: flags.previous.unwrap_or(false),
        can_seek: flags.position.unwrap_or(false),
        shuffle: flags.shuffle.unwrap_or(false),
        loop_mode: flags.repeat.unwrap_or(false),
    }
}

/// Overlay capabilities that vary with the live SMTC session.
pub(crate) fn snapshot_caps(base: MediaCaps, session: SessionCaps) -> MediaCaps {
    MediaCaps {
        shuffle: session.shuffle,
        loop_mode: session.loop_mode,
        seek: session.can_seek,
        ..base
    }
}

/// Capabilities that are safe to report before observing a live SMTC session
/// and successfully establishing its event subscriptions. Session-specific
/// controls are added by `snapshot_caps`; signals remain disabled until the
/// backend can tie that claim to live subscriptions.
pub(crate) fn base_caps() -> MediaCaps {
    MediaCaps {
        shuffle: false,
        loop_mode: false,
        volume: false,
        playlists: false,
        signals: false,
        seek: false,
        art: false,
        queue: false,
        abs_volume: false,
        chapters: false,
        fullscreen: false,
    }
}

/// WinRT ticks between its epoch (1601-01-01) and the Unix epoch.
const UNIX_EPOCH_TICKS: i64 = 116_444_736_000_000_000;

/// A wall-clock time as WinRT `DateTime` ticks.
pub(crate) fn universal_ticks(now: std::time::SystemTime) -> Option<i64> {
    let since_unix = now.duration_since(std::time::UNIX_EPOCH).ok()?;
    ticks_from_duration(since_unix)?.checked_add(UNIX_EPOCH_TICKS)
}

/// Raw timeline reads of one session. `None` means the read failed.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct TimelineReads {
    pub(crate) position: Option<i64>,
    pub(crate) end: Option<i64>,
    /// When the app last reported `position` (`LastUpdatedTime`).
    pub(crate) last_updated: Option<i64>,
    pub(crate) playing: bool,
    /// Playback speed; apps that do not report one play at 1x.
    pub(crate) rate: Option<f64>,
}

/// The position now, in ticks. An app reports its position only now and then,
/// so while it plays the position has moved on since `last_updated`. The
/// reported value is returned unchanged when paused, when the timestamp is
/// unset or in the future, or without a valid end to stop at.
pub(crate) fn current_position(reads: TimelineReads, now: Option<i64>) -> Option<i64> {
    let position = reads.position?;
    let advanced = || {
        let end = reads.end.filter(|end| *end > 0 && position <= *end)?;
        let updated = reads.last_updated.filter(|ticks| *ticks > 0)?;
        let elapsed = now?.checked_sub(updated).filter(|ticks| *ticks > 0)?;
        let rate = reads.rate.filter(|rate| rate.is_finite()).unwrap_or(1.0);
        // A float-to-int cast saturates, so no rate can overflow.
        let moved = (elapsed as f64 * rate) as i64;
        Some(position.saturating_add(moved).clamp(0, end))
    };
    if reads.playing && position >= 0 {
        advanced().or(Some(position))
    } else {
        Some(position)
    }
}

/// The session a `players_priority` entry pins, if any. Entries are tried in
/// order; for each, an exact app id beats one that merely contains the entry.
/// App ids are matched without ASCII case (`Spotify.exe`, `spotify`).
pub(crate) fn priority_session(ids: &[String], priority: &[String]) -> Option<usize> {
    priority.iter().filter(|p| !p.is_empty()).find_map(|entry| {
        let entry = entry.to_ascii_lowercase();
        ids.iter()
            .position(|id| id.eq_ignore_ascii_case(&entry))
            .or_else(|| {
                ids.iter()
                    .position(|id| id.to_ascii_lowercase().contains(&entry))
            })
    })
}

/// Decode timeline ticks, preserving zero position and dropping a corrupt
/// position beyond a known end.
pub(crate) fn timeline(
    position_ticks: Option<i64>,
    end_ticks: Option<i64>,
) -> (Option<Duration>, Option<Duration>) {
    let length = end_ticks.and_then(duration_from_ticks);
    // Position zero is the valid start of a track, unlike a zero length.
    let position = position_ticks
        .filter(|ticks| *ticks >= 0)
        .map(|ticks| duration_from_valid_ticks(ticks as u64))
        .filter(|position| length.is_none_or(|length| *position <= length));
    (position, length)
}

/// Distinguish failure to open the SMTC manager from an empty player listing.
pub(crate) fn manager_unavailable(detail: &str) -> MediaError {
    MediaError::Unavailable(format!("SMTC session manager: {detail}"))
}

/// Convert an explicit SMTC refusal into a backend error rather than success.
pub(crate) fn accepted(operation: &str, accepted: bool) -> Result<(), MediaError> {
    if accepted {
        Ok(())
    } else {
        Err(MediaError::Backend(format!(
            "{operation} rejected by the player"
        )))
    }
}

/// Calculate a relative seek target in WinRT ticks. Negative current positions
/// are malformed; forward overflow is rejected, while backward seeks clamp at
/// the beginning of the track.
pub(crate) fn seek_target(current: i64, delta: i64, forward: bool) -> Option<i64> {
    if current < 0 || delta < 0 {
        return None;
    }
    if forward {
        current.checked_add(delta)
    } else {
        Some(current.saturating_sub(delta).max(0))
    }
}

/// Validate a timeline before calculating relative seek. Position zero is a
/// valid beginning-of-track position; an unreadable position is represented by
/// `None` and must never be replaced with zero. A present end must be valid and
/// at or after the position.
pub(crate) fn relative_seek_target(
    position: Option<i64>,
    end: Option<i64>,
    delta: i64,
    forward: bool,
) -> Option<i64> {
    let position = position?;
    if position < 0 || end.is_some_and(|end| end < position) {
        return None;
    }
    seek_target(position, delta, forward)
}

/// Convert a duration to the signed WinRT tick range without saturation.
pub(crate) fn ticks_from_duration(duration: Duration) -> Option<i64> {
    let ticks = duration.as_nanos() / 100;
    (ticks <= MAX_SMTC_TICKS).then_some(ticks as i64)
}

/// Map a `GlobalSystemMediaTransportControlsSessionPlaybackStatus` discriminant
/// onto the normalized axis. WinRT values: Closed=0, Opened=1, Changing=2,
/// Stopped=3, Playing=4, Paused=5.
pub(crate) fn playback_state_from_status(raw: i32) -> PlaybackState {
    match raw {
        4 => PlaybackState::Playing,
        5 => PlaybackState::Paused,
        _ => PlaybackState::Stopped,
    }
}

/// Map a `MediaPlaybackAutoRepeatMode` discriminant onto `LoopMode`.
/// WinRT values: None=0, Track=1, List=2.
pub(crate) fn loop_from_repeat(raw: i32) -> LoopMode {
    match raw {
        1 => LoopMode::Track,
        2 => LoopMode::Playlist,
        _ => LoopMode::None,
    }
}

/// The `MediaPlaybackAutoRepeatMode` discriminant for a `LoopMode`.
pub(crate) fn loop_to_repeat(mode: LoopMode) -> i32 {
    match mode {
        LoopMode::None => 0,
        LoopMode::Track => 1,
        LoopMode::Playlist => 2,
    }
}

/// Convert a positive WinRT `TimeSpan` length to a duration. A zero length is
/// treated as unknown; position decoding separately preserves a reported zero.
pub(crate) fn duration_from_ticks(ticks: i64) -> Option<Duration> {
    if ticks > 0 {
        Some(duration_from_valid_ticks(ticks as u64))
    } else {
        None
    }
}

/// Convert nonnegative 100-nanosecond ticks without overflowing nanoseconds.
fn duration_from_valid_ticks(ticks: u64) -> Duration {
    const TICKS_PER_SECOND: u64 = 10_000_000;
    Duration::new(
        ticks / TICKS_PER_SECOND,
        ((ticks % TICKS_PER_SECOND) * 100) as u32,
    )
}

/// Register the manager change handler before reading and binding its current
/// session, and remove the handler if initial binding fails.
pub(crate) fn register_before_initialize<T, E: std::fmt::Display>(
    register: impl FnOnce() -> Result<T, E>,
    initialize: impl FnOnce() -> Result<(), MediaError>,
    unregister: impl FnOnce(T) -> Result<(), E>,
    cleanup: impl FnOnce(),
) -> Result<T, MediaError> {
    let token = register().map_err(|error| {
        MediaError::Backend(format!("smtc manager handler registration failed: {error}"))
    })?;
    match initialize() {
        Ok(()) => Ok(token),
        Err(error) => {
            cleanup();
            match unregister(token) {
                Ok(()) => Err(error),
                Err(cleanup_error) => Err(MediaError::Backend(format!(
                    "{error}; smtc manager handler cleanup failed: {cleanup_error}"
                ))),
            }
        }
    }
}

/// Lock shared binding state even when a previous callback panicked while it
/// held the mutex. The state remains usable for teardown and reconnection.
pub(crate) fn lock_unpoisoned<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Advance the current-session generation and post one non-blocking wake.
/// Repeated callbacks may be coalesced because the generation retains the
/// latest state while the capacity-one channel retains a pending notification.
pub(crate) fn notify_session_change(
    generation: &std::sync::atomic::AtomicU64,
    wake: &tokio::sync::mpsc::Sender<()>,
) {
    generation.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    notify_wake(wake);
}

/// Post one coalesced wake; a full mailbox already represents pending work.
pub(crate) fn notify_wake(wake: &tokio::sync::mpsc::Sender<()>) {
    match wake.try_send(()) {
        Ok(()) | Err(tokio::sync::mpsc::error::TrySendError::Full(())) => {}
        Err(tokio::sync::mpsc::error::TrySendError::Closed(())) => {}
    }
}

/// A generation remains pending until the watcher acknowledges delivery.
pub(crate) fn pending_generation(latest: u64, acknowledged: u64) -> Option<u64> {
    (latest != acknowledged).then_some(latest)
}

/// Generation fence for external bindings. Callers take bindings out under
/// the lock, perform external work without it, then install only if still
/// current.
pub(crate) struct BindState<B> {
    generation: u64,
    bound: Option<B>,
    closed: bool,
}

impl<B> Default for BindState<B> {
    fn default() -> Self {
        Self {
            generation: 0,
            bound: None,
            closed: false,
        }
    }
}

impl<B> BindState<B> {
    pub(crate) fn begin(&mut self, generation: u64) -> Option<Option<B>> {
        if self.closed || generation < self.generation {
            return None;
        }
        self.generation = generation;
        Some(self.bound.take())
    }

    pub(crate) fn install(&mut self, generation: u64, bound: B) -> Result<(), B> {
        if !self.closed && generation == self.generation {
            self.bound = Some(bound);
            Ok(())
        } else {
            Err(bound)
        }
    }

    pub(crate) fn close(&mut self) -> Option<B> {
        self.closed = true;
        self.generation = self.generation.wrapping_add(1);
        self.bound.take()
    }
}

/// Register a pair atomically from the caller's perspective, rolling back the
/// first token if registration of the second handler fails.
pub(crate) fn register_pair<A, B, E: std::fmt::Display>(
    first: impl FnOnce() -> Result<A, E>,
    second: impl FnOnce() -> Result<B, E>,
    undo_first: impl FnOnce(A) -> Result<(), E>,
) -> Result<(A, B), MediaError> {
    let first = first().map_err(|error| {
        MediaError::Backend(format!("smtc handler registration failed: {error}"))
    })?;
    match second() {
        Ok(second) => Ok((first, second)),
        Err(error) => {
            let message = match undo_first(first) {
                Ok(()) => format!("smtc handler registration failed: {error}"),
                Err(rollback) => format!(
                    "smtc handler registration failed: {error}; rollback failed: {rollback}"
                ),
            };
            Err(MediaError::Backend(message))
        }
    }
}

/// Classify a failed current-session lookup. windows-rs represents a null
/// WinRT interface as `Error::empty()`, whose HRESULT is S_OK (0); that means
/// no app owns the session. Every nonzero HRESULT is a real backend failure.
pub(crate) fn session_lookup_error(code: i32, detail: &str) -> Option<MediaError> {
    if code == 0 {
        None
    } else {
        Some(MediaError::Backend(format!(
            "SMTC current session lookup failed (HRESULT {:#010x}): {detail}",
            code as u32
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_lookup_null_code_is_absent() {
        assert!(session_lookup_error(0, "x").is_none());
    }

    #[test]
    fn session_lookup_failure_is_a_typed_backend_error() {
        for (code, hex) in [
            (0x8007_0005_u32 as i32, "0x80070005"),
            (0x8001_0108_u32 as i32, "0x80010108"),
        ] {
            let result = session_lookup_error(code, "lookup detail");
            assert!(matches!(
                &result,
                Some(MediaError::Backend(message))
                    if message.contains("current session lookup failed")
                        && message.contains("lookup detail")
                        && message.contains(hex)
            ));
            assert!(!matches!(&result, Some(MediaError::NoPlayer)));
        }
    }

    #[test]
    fn session_lookup_failure_is_not_a_manager_failure() {
        assert!(!matches!(
            &session_lookup_error(0x8007_0005_u32 as i32, "x"),
            Some(MediaError::Unavailable(_))
        ));
    }

    #[test]
    fn lock_unpoisoned_recovers_after_a_panicking_holder() {
        let mutex = std::sync::Mutex::new(0_u32);
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _guard = mutex.lock().unwrap();
                panic!("poison");
            }))
            .is_err()
        );
        assert_eq!(*lock_unpoisoned(&mutex), 0);
        *lock_unpoisoned(&mutex) = 7;
        assert_eq!(*lock_unpoisoned(&mutex), 7);
    }

    #[tokio::test]
    async fn session_change_notifications_coalesce_while_preserving_latest_generation() {
        let generation = std::sync::atomic::AtomicU64::new(0);
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);

        notify_session_change(&generation, &tx);
        notify_session_change(&generation, &tx);
        notify_session_change(&generation, &tx);

        assert_eq!(generation.load(std::sync::atomic::Ordering::Acquire), 3);
        assert_eq!(rx.recv().await, Some(()));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn bind_state_begin_hands_back_the_old_binding_and_bumps_generation() {
        let mut state = BindState::default();
        let first_generation = 1;
        let old = state.begin(first_generation).unwrap();
        assert!(old.is_none());
        state.install(first_generation, "first").unwrap();
        let second_generation = 2;
        let old = state.begin(second_generation).unwrap();
        assert!(second_generation > first_generation);
        assert_eq!(old, Some("first"));
    }

    #[test]
    fn bind_state_install_refuses_a_stale_generation() {
        let mut state = BindState::default();
        let first = 1;
        let second = 2;
        state.begin(first).unwrap();
        state.begin(second).unwrap();
        assert_eq!(state.install(first, "stale"), Err("stale"));
        assert_eq!(state.install(second, "current"), Ok(()));
        assert_eq!(state.begin(second + 1), Some(Some("current")));
    }

    #[test]
    fn canceled_refresh_poll_leaves_generation_pending_until_delivery() {
        let latest = 7;
        let acknowledged = 6;
        assert_eq!(pending_generation(latest, acknowledged), Some(7));
        // Dropping a changed() future does not advance the acknowledged value.
        assert_eq!(pending_generation(latest, acknowledged), Some(7));
        assert_eq!(pending_generation(latest, latest), None);
    }

    #[test]
    fn bind_state_close_refuses_later_begin_and_install() {
        let mut state = BindState::default();
        let generation = 1;
        state.begin(generation).unwrap();
        state.install(generation, "bound").unwrap();
        assert_eq!(state.close(), Some("bound"));
        assert!(state.begin(generation + 1).is_none());
        assert_eq!(state.install(generation, "late"), Err("late"));
    }

    #[test]
    fn register_pair_returns_both_on_success() {
        assert_eq!(
            register_pair(|| Ok::<_, &str>(1), || Ok::<_, &str>(2), |_| Ok(())),
            Ok((1, 2))
        );
    }

    #[test]
    fn register_pair_rolls_back_the_first_when_the_second_fails() {
        let mut removed = None;
        let result = register_pair(
            || Ok::<_, &str>(11),
            || Err::<u8, _>("second"),
            |token| {
                removed = Some(token);
                Ok(())
            },
        );
        assert_eq!(removed, Some(11));
        assert!(
            matches!(result, Err(MediaError::Backend(message)) if message.contains("registration failed"))
        );
    }

    #[test]
    fn register_pair_reports_a_failed_rollback() {
        let result = register_pair(
            || Ok::<_, &str>(11),
            || Err::<u8, _>("second"),
            |_| Err("remove"),
        );
        assert!(
            matches!(result, Err(MediaError::Backend(message)) if message.contains("registration failed") && message.contains("rollback failed"))
        );
    }

    #[test]
    fn explicit_refusal_is_an_error() {
        assert_eq!(accepted("next", true), Ok(()));
        assert_eq!(
            accepted("next", false),
            Err(MediaError::Backend("next rejected by the player".into()))
        );
    }

    #[test]
    fn relative_seek_checks_overflow_and_clamps_underflow() {
        assert_eq!(seek_target(i64::MAX - 1, 10, true), None);
        assert_eq!(seek_target(5, 10, false), Some(0));
        assert_eq!(seek_target(5, 2, false), Some(3));
        assert_eq!(seek_target(5, 2, true), Some(7));
        assert_eq!(seek_target(-1, 1, true), None);
    }

    #[test]
    fn relative_seek_requires_a_valid_observed_timeline() {
        assert_eq!(relative_seek_target(None, None, 1, true), None);
        assert_eq!(relative_seek_target(Some(-1), None, 1, true), None);
        assert_eq!(relative_seek_target(Some(11), Some(10), 1, true), None);
        assert_eq!(relative_seek_target(Some(0), Some(-1), 1, true), None);
        assert_eq!(relative_seek_target(Some(5), Some(10), 10, false), Some(0));
        assert_eq!(relative_seek_target(Some(5), None, 2, true), Some(7));
        assert_eq!(relative_seek_target(Some(i64::MAX), None, 1, true), None);
    }

    #[test]
    fn duration_to_ticks_rejects_values_outside_winrt_timespan_range() {
        let max = Duration::new(922_337_203_685, 477_580_700);
        assert_eq!(ticks_from_duration(max), Some(i64::MAX));
        assert_eq!(ticks_from_duration(max + Duration::from_nanos(100)), None);
    }

    #[test]
    fn status_maps_active_states() {
        assert_eq!(playback_state_from_status(4), PlaybackState::Playing);
        assert_eq!(playback_state_from_status(5), PlaybackState::Paused);
        assert_eq!(playback_state_from_status(3), PlaybackState::Stopped);
        assert_eq!(playback_state_from_status(0), PlaybackState::Stopped);
        assert_eq!(playback_state_from_status(99), PlaybackState::Stopped);
    }

    #[test]
    fn repeat_roundtrips() {
        for mode in [LoopMode::None, LoopMode::Track, LoopMode::Playlist] {
            assert_eq!(loop_from_repeat(loop_to_repeat(mode)), mode);
        }
        assert_eq!(loop_from_repeat(0), LoopMode::None);
        assert_eq!(loop_from_repeat(1), LoopMode::Track);
        assert_eq!(loop_from_repeat(2), LoopMode::Playlist);
        assert_eq!(loop_from_repeat(7), LoopMode::None);
    }

    #[test]
    fn ticks_to_duration() {
        // 248 s = 248 * 10_000_000 ticks.
        assert_eq!(
            duration_from_ticks(2_480_000_000),
            Some(Duration::from_secs(248))
        );
        assert_eq!(duration_from_ticks(0), None);
        assert_eq!(duration_from_ticks(-5), None);
    }

    #[test]
    fn missing_controls_disable_every_session_action() {
        assert_eq!(session_caps(None), SessionCaps::default());
        assert_eq!(
            session_caps(Some(ControlFlags::default())),
            SessionCaps::default()
        );
    }

    #[test]
    fn session_caps_follow_each_flag() {
        let disabled = ControlFlags {
            play: Some(false),
            pause: Some(false),
            next: Some(false),
            previous: Some(false),
            position: Some(false),
            shuffle: Some(false),
            repeat: Some(false),
        };
        let cases = [
            (
                ControlFlags {
                    next: Some(true),
                    ..disabled
                },
                SessionCaps {
                    can_go_next: true,
                    ..SessionCaps::default()
                },
            ),
            (
                ControlFlags {
                    previous: Some(true),
                    ..disabled
                },
                SessionCaps {
                    can_go_previous: true,
                    ..SessionCaps::default()
                },
            ),
            (
                ControlFlags {
                    position: Some(true),
                    ..disabled
                },
                SessionCaps {
                    can_seek: true,
                    ..SessionCaps::default()
                },
            ),
            (
                ControlFlags {
                    shuffle: Some(true),
                    ..disabled
                },
                SessionCaps {
                    shuffle: true,
                    ..SessionCaps::default()
                },
            ),
            (
                ControlFlags {
                    repeat: Some(true),
                    ..disabled
                },
                SessionCaps {
                    loop_mode: true,
                    ..SessionCaps::default()
                },
            ),
        ];

        for (flags, expected) in cases {
            assert_eq!(session_caps(Some(flags)), expected);
        }
    }

    #[test]
    fn actions_require_the_matching_live_control_flag() {
        let flags = ControlFlags {
            play: Some(true),
            pause: Some(false),
            next: Some(true),
            previous: Some(false),
            position: Some(true),
            shuffle: Some(false),
            repeat: Some(true),
        };
        assert!(action_available(
            Some(flags),
            Some(5),
            SessionAction::PlayPause
        ));
        assert!(!action_available(
            Some(flags),
            Some(4),
            SessionAction::PlayPause
        ));
        assert!(action_available(
            Some(flags),
            Some(3),
            SessionAction::PlayPause
        ));
        assert!(action_available(Some(flags), None, SessionAction::Next));
        assert!(!action_available(
            Some(flags),
            None,
            SessionAction::Previous
        ));
        assert!(action_available(Some(flags), None, SessionAction::Seek));
        assert!(!action_available(Some(flags), None, SessionAction::Shuffle));
        assert!(action_available(Some(flags), None, SessionAction::Repeat));
    }

    #[test]
    fn unknown_status_and_missing_controls_reject_actions() {
        for status in [None, Some(0), Some(1), Some(2), Some(99)] {
            assert!(!action_available(
                Some(ControlFlags {
                    play: Some(true),
                    pause: Some(true),
                    ..ControlFlags::default()
                }),
                status,
                SessionAction::PlayPause,
            ));
        }
        assert!(matches!(
            require_action(None, None, SessionAction::Next),
            Err(MediaError::Unsupported(_))
        ));
    }

    #[test]
    fn snapshot_caps_override_only_session_axes() {
        let base = MediaCaps {
            shuffle: true,
            loop_mode: true,
            volume: true,
            playlists: true,
            signals: true,
            seek: true,
            art: true,
            queue: true,
            abs_volume: true,
            chapters: true,
            fullscreen: true,
        };

        assert_eq!(
            snapshot_caps(base, SessionCaps::default()),
            MediaCaps {
                shuffle: false,
                loop_mode: false,
                volume: true,
                playlists: true,
                signals: true,
                seek: false,
                art: true,
                queue: true,
                abs_volume: true,
                chapters: true,
                fullscreen: true,
            }
        );
    }

    #[test]
    fn base_caps_do_not_advertise_unobserved_session_controls_or_signals() {
        assert_eq!(base_caps(), MediaCaps::default());
    }

    #[test]
    fn timeline_drops_position_past_end() {
        assert_eq!(
            timeline(Some(20), Some(10)),
            (None, Some(Duration::from_nanos(1_000)))
        );
        assert_eq!(
            timeline(Some(5), Some(10)),
            (
                Some(Duration::from_nanos(500)),
                Some(Duration::from_nanos(1_000))
            )
        );
        assert_eq!(
            timeline(Some(5), None),
            (Some(Duration::from_nanos(500)), None)
        );
        assert_eq!(
            timeline(Some(-1), Some(10)),
            (None, Some(Duration::from_nanos(1_000)))
        );
        assert_eq!(timeline(None, None), (None, None));
    }

    /// 10 s in at 1 000 s on the clock, of a 60 s track.
    const READS: TimelineReads = TimelineReads {
        position: Some(100_000_000),
        end: Some(600_000_000),
        last_updated: Some(10_000_000_000),
        playing: true,
        rate: None,
    };

    #[test]
    fn stale_last_updated_time_advances_a_playing_position() {
        let after = |secs: i64| Some(10_000_000_000 + secs * 10_000_000);
        let now = current_position(READS, after(5));
        assert_eq!(
            timeline(now, READS.end),
            (Some(Duration::from_secs(15)), Some(Duration::from_secs(60)))
        );
        let at_rate = |rate| {
            let rate = Some(rate);
            current_position(TimelineReads { rate, ..READS }, after(5))
        };
        assert_eq!(at_rate(2.0), Some(200_000_000));
        assert_eq!(at_rate(0.0), READS.position);
        assert_eq!(at_rate(f64::NAN), Some(150_000_000));
        // Clamped to the track in both directions.
        assert_eq!(current_position(READS, after(3_600)), READS.end);
        assert_eq!(at_rate(f64::MAX), READS.end);
        assert_eq!(at_rate(-100.0), Some(0));
    }

    #[test]
    fn position_is_not_advanced_without_a_reason_to() {
        let now = Some(10_050_000_000);
        for reads in [
            TimelineReads {
                playing: false,
                ..READS
            },
            TimelineReads {
                last_updated: Some(0),
                ..READS
            },
            TimelineReads {
                last_updated: None,
                ..READS
            },
            // The clock was set back: "updated" in the future.
            TimelineReads {
                last_updated: Some(i64::MAX),
                ..READS
            },
            TimelineReads { end: None, ..READS },
            TimelineReads {
                end: Some(0),
                ..READS
            },
        ] {
            assert_eq!(current_position(reads, now), READS.position, "{reads:?}");
        }
        assert_eq!(current_position(READS, None), READS.position);
        // Malformed positions still reach `timeline`, which rejects them.
        for position in [None, Some(-1), Some(700_000_000)] {
            let reads = TimelineReads { position, ..READS };
            assert_eq!(current_position(reads, now), position);
        }
    }

    #[test]
    fn universal_ticks_use_the_winrt_epoch() {
        let at = |secs| std::time::UNIX_EPOCH + Duration::from_secs(secs);
        assert_eq!(universal_ticks(at(0)), Some(116_444_736_000_000_000));
        assert_eq!(universal_ticks(at(1)), Some(116_444_736_010_000_000));
        let before = std::time::UNIX_EPOCH - Duration::from_secs(1);
        assert_eq!(universal_ticks(before), None);
    }

    #[test]
    fn priority_session_follows_entry_order_and_prefers_exact_ids() {
        let strings = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let ids = strings(&["chrome.exe", "SpotifyAB.Music!Spotify", "Spotify"]);
        let pick = |priority: &[&str]| priority_session(&ids, &strings(priority));
        assert_eq!(pick(&["spotify"]), Some(2));
        assert_eq!(pick(&["spotifyab"]), Some(1));
        assert_eq!(pick(&["vlc", "chrome"]), Some(0));
        assert_eq!(pick(&["spotify", "chrome"]), Some(2));
        assert_eq!(pick(&[]), None);
        assert_eq!(pick(&["", "vlc"]), None);
        assert_eq!(priority_session(&[], &strings(&["spotify"])), None);
    }

    #[test]
    fn timeline_keeps_a_zero_position_at_track_start() {
        assert_eq!(
            timeline(Some(0), Some(10)),
            (Some(Duration::ZERO), Some(Duration::from_nanos(1_000)))
        );
        assert_eq!(timeline(Some(0), None), (Some(Duration::ZERO), None));
    }

    #[test]
    fn timeline_preserves_large_tick_spans_without_nanosecond_saturation() {
        let end_ticks = 184_467_440_737_095_517;
        assert_eq!(
            duration_from_ticks(end_ticks),
            Some(Duration::new(18_446_744_073, 709_551_700))
        );
        assert_eq!(
            timeline(Some(end_ticks + 1), Some(end_ticks)),
            (None, Some(Duration::new(18_446_744_073, 709_551_700)))
        );
    }

    #[test]
    fn playback_type_uses_winrt_media_playback_type_values() {
        let kind = |player, playback_type| {
            decode_metadata(
                player,
                "t",
                "a",
                "b",
                PlaybackState::Playing,
                None,
                None,
                None,
                None,
                SessionCaps::default(),
                playback_type,
            )
            .kind
        };
        assert_eq!(kind("player", Some(2)), MediaKind::Video);
        assert_eq!(kind("player", Some(1)), MediaKind::Audio);
        assert_eq!(kind("vlc.exe", Some(0)), MediaKind::Unknown); // Explicit Unknown.
        assert_eq!(kind("vlc.exe", Some(3)), MediaKind::Unknown); // Image overrides source hints.
        assert_eq!(kind("vlc.exe", None), MediaKind::Video); // Missing type keeps the heuristic.
        assert_eq!(kind("vlc.exe", Some(4)), MediaKind::Video); // Unrecognized type keeps it too.
    }

    #[test]
    fn manager_failure_is_unavailable_not_no_player() {
        assert!(matches!(
            manager_unavailable("x"),
            MediaError::Unavailable(message) if message.contains("x")
        ));
        assert!(!matches!(manager_unavailable("x"), MediaError::NoPlayer));
    }

    #[test]
    fn metadata_decode_clips_adversarial_fields_at_utf8_boundaries() {
        use crate::model::MAX_FIELD_BYTES;

        let hostile = format!(
            "\u{202e}\u{200b}start\rline\nnext\u{1b}{}",
            "artist".repeat(2_000)
        );
        let state = decode_metadata(
            "player",
            &hostile,
            &hostile,
            &hostile,
            PlaybackState::Playing,
            None,
            None,
            None,
            None,
            SessionCaps::default(),
            None,
        );

        for field in [&state.title, &state.artist, &state.album] {
            assert!(field.len() <= MAX_FIELD_BYTES);
            assert!(field.is_char_boundary(field.len()));
        }
        assert!(state.title.starts_with('\u{202e}'));
        assert!(state.title.contains('\r'));
        assert!(state.title.contains('\n'));
        assert!(state.title.contains('\u{1b}'));
    }

    #[test]
    fn watcher_startup_registers_before_binding_and_cleans_up_on_failure() {
        use std::cell::RefCell;

        let current_session = RefCell::new("A");
        let events = RefCell::new(Vec::new());
        let token = register_before_initialize(
            || {
                events.borrow_mut().push("registered");
                // Model a current-session handoff in the old bind-before-watch gap.
                *current_session.borrow_mut() = "B";
                Ok::<_, &'static str>(7_i64)
            },
            || {
                assert_eq!(*current_session.borrow(), "B");
                events.borrow_mut().push("bound B");
                Ok(())
            },
            |_| Ok::<_, &'static str>(()),
            || {},
        )
        .unwrap();
        assert_eq!(token, 7);
        assert_eq!(*events.borrow(), ["registered", "bound B"]);

        let events = RefCell::new(Vec::new());
        let mut binding = BindState::<i32>::default();
        let generation = 1;
        binding.begin(generation).unwrap();
        binding.install(generation, 1).unwrap();
        let result = register_before_initialize(
            || Ok::<_, &'static str>(9_i64),
            || Err(MediaError::Backend("initial bind failed".into())),
            |token| {
                assert_eq!(token, 9);
                events.borrow_mut().push("manager removed");
                Ok::<_, &'static str>(())
            },
            || {
                assert!(binding.close().is_some());
                events.borrow_mut().push("session closed");
            },
        );
        assert!(matches!(
            result,
            Err(MediaError::Backend(message)) if message == "initial bind failed"
        ));
        assert_eq!(*events.borrow(), ["session closed", "manager removed"]);
        assert!(binding.begin(generation + 1).is_none());
    }
}
