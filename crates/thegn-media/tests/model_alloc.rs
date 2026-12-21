//! Allocation regression for per-frame media model formatting.
//!
//! The status bar calls `MediaState::badge` on every frame, and every snapshot
//! classifies its URL and state through the pure model helpers. These paths
//! must not allocate extra temporary strings per frame or per snapshot.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::time::Duration;

use thegn_media::model::{display_text, LoopMode, MediaKind, MediaState, PlaybackState};

// Const-initialized, non-dropping TLS only records allocations on the thread
// running the measurement scope, not libtest or other harness threads.
thread_local! {
    static ACTIVE: Cell<Option<usize>> = const { Cell::new(None) };
}

struct Counting;

fn record_allocation() {
    let _active_thread = ACTIVE.try_with(|slot| {
        if let Some(count) = slot.get() {
            slot.set(Some(count.saturating_add(1)));
        }
    });
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_allocation();
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) };
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

struct Scope;

impl Drop for Scope {
    fn drop(&mut self) {
        ACTIVE.with(|slot| slot.set(None));
    }
}

fn count_allocations<T>(f: impl FnOnce() -> T) -> (T, usize) {
    ACTIVE.with(|slot| slot.set(Some(0)));
    let _scope = Scope;
    let value = f();
    let count = ACTIVE.with(|slot| slot.get()).unwrap_or(0);
    (value, count)
}

#[test]
fn per_frame_model_formatting_avoids_temporary_allocations() {
    let state = MediaState {
        player: "mpd".into(),
        artist: "Daft Punk".into(),
        title: "Get Lucky".into(),
        state: PlaybackState::Playing,
        position: Some(Duration::from_secs(75)),
        length: Some(Duration::from_secs(200)),
        ..Default::default()
    };

    let (badge, badge_allocs) = count_allocations(|| state.badge());
    assert_eq!(
        badge.as_deref(),
        Some("\u{25b6} Daft Punk \u{2014} Get Lucky")
    );
    assert_eq!(badge_allocs, 1, "badge must build its output in one buffer");

    let wide = MediaState {
        title: "音".repeat(300),
        state: PlaybackState::Playing,
        ..Default::default()
    };
    let (wide_badge, wide_allocs) = count_allocations(|| wide.badge());
    let wide_badge = wide_badge.expect("playing badge");
    assert!(wide_badge.ends_with("..."));
    assert_eq!(
        wide_allocs, 1,
        "multibyte badge must reserve for the full label"
    );

    let long_label = "音".repeat(300);
    let (displayed, display_allocs) = count_allocations(|| display_text(&long_label));
    assert_eq!(displayed, format!("{}...", "音".repeat(256)));
    assert_eq!(
        display_allocs, 1,
        "multibyte display text must reserve for the full label"
    );

    let (stamp, stamp_allocs) = count_allocations(|| state.position_stamp());
    assert_eq!(stamp.as_deref(), Some("1:15 / 3:20"));
    assert_eq!(
        stamp_allocs, 1,
        "position stamp must build its output in one buffer"
    );

    let (kind, url_allocs) =
        count_allocations(|| MediaKind::from_hints("mpd", None, Some("music/ezio.flac")));
    assert_eq!(kind, MediaKind::Audio);
    assert_eq!(url_allocs, 0, "bare filename classification allocated");

    let (kind, scheme_allocs) = count_allocations(|| {
        MediaKind::from_hints("mpd", None, Some("https://example-host/movie.mkv"))
    });
    assert_eq!(kind, MediaKind::Video);
    assert_eq!(scheme_allocs, 0, "URL scheme classification allocated");

    let (kind, mime_allocs) =
        count_allocations(|| MediaKind::from_hints("mpd", Some("Audio/FLAC"), None));
    assert_eq!(kind, MediaKind::Audio);
    assert_eq!(mime_allocs, 0, "mime classification allocated");

    let (kind, player_allocs) = count_allocations(|| MediaKind::from_hints("MpV", None, None));
    assert_eq!(kind, MediaKind::Video);
    assert_eq!(player_allocs, 0, "player-name classification allocated");

    let (playback, playback_allocs) = count_allocations(|| PlaybackState::from_mpris(" Playing "));
    assert_eq!(playback, PlaybackState::Playing);
    assert_eq!(playback_allocs, 0, "playback state parsing allocated");

    let (loop_mode, loop_allocs) = count_allocations(|| LoopMode::parse_mpris("Playlist"));
    assert_eq!(loop_mode, Some(LoopMode::Playlist));
    assert_eq!(loop_allocs, 0, "loop mode parsing allocated");
}
