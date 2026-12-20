//! Allocation regression for aggregate player-list deduplication.
//!
//! A child that repeats one player name many times must not allocate a cloned
//! key for every duplicate before checking the seen set.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures::future::BoxFuture;
use thegn_media::aggregate::Aggregate;
use thegn_media::model::{LoopMode, MediaState, Playlist};
use thegn_media::{MediaBackend, MediaCaps, MediaClient, MediaError};

struct Counting;

static TOTAL: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            TOTAL.fetch_add(layout.size(), Ordering::SeqCst);
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) };
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

struct PlayersOnce {
    players: Mutex<Option<Vec<String>>>,
}

impl MediaBackend for PlayersOnce {
    fn snapshot(&self) -> BoxFuture<'_, Result<Option<MediaState>, MediaError>> {
        Box::pin(async { Ok(None) })
    }

    fn play_pause(&self) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async { Ok(()) })
    }

    fn next(&self) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async { Ok(()) })
    }

    fn previous(&self) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async { Ok(()) })
    }

    fn set_shuffle(&self, _on: bool) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async { Ok(()) })
    }

    fn set_loop(&self, _mode: LoopMode) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async { Ok(()) })
    }

    fn volume_step(&self, _delta: f64) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async { Ok(()) })
    }

    fn playlists(&self) -> BoxFuture<'_, Result<Vec<Playlist>, MediaError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn activate_playlist<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, Result<(), MediaError>> {
        Box::pin(async { Ok(()) })
    }

    fn caps(&self) -> MediaCaps {
        MediaCaps::default()
    }

    fn players(&self) -> BoxFuture<'_, Result<Vec<String>, MediaError>> {
        Box::pin(async move {
            self.players
                .lock()
                .unwrap()
                .take()
                .ok_or_else(|| MediaError::Backend("players called twice".into()))
        })
    }
}

#[test]
fn duplicate_player_flood_does_not_clone_every_entry() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    // Warm the timer driver so its first-use allocation is outside the count.
    runtime.block_on(async {
        assert!(
            tokio::time::timeout(std::time::Duration::from_nanos(1), async {})
                .await
                .is_ok()
        );
    });

    let duplicate_flood = vec!["same".to_owned(); 100_000];
    let child: MediaClient = Box::new(PlayersOnce {
        players: Mutex::new(Some(duplicate_flood)),
    });
    let aggregate = Aggregate::new(vec![child], Vec::new());

    TOTAL.store(0, Ordering::SeqCst);
    let players = runtime.block_on(aggregate.players()).unwrap();
    let allocated = TOTAL.load(Ordering::SeqCst);

    assert_eq!(players, vec!["same".to_owned()]);
    assert!(
        allocated < 64 * 1024,
        "deduplicating 100k duplicate player names allocated {allocated} bytes"
    );
}
