//! Media-control glue (optional `[media]` feature): the transport-op enum, the
//! picker result, and the off-thread spawners the event loop calls. Split out of
//! the ratcheted `run.rs` god-file; the loop `use`s these by their bare names.

use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use termwiz::terminal::TerminalWaker;

use crate::panel::media::{MediaQueueDelivery, MediaRequest, MediaSourcesDelivery, QueueItemLease};

const MAX_PENDING_MEDIA_OPS: usize = 8;
pub(crate) const MEDIA_OP_BUDGET: Duration = thegn_media::MEDIA_OP_BUDGET;
const MEDIA_READ_BUDGET: Duration = thegn_media::MEDIA_READ_BUDGET;
const MEDIA_TRANSPORT_BUDGET: Duration = MEDIA_READ_BUDGET
    .saturating_add(MEDIA_OP_BUDGET)
    .saturating_add(MEDIA_READ_BUDGET);

pub(crate) static MEDIA_DELIVERY_EPOCH: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

#[derive(Default)]
struct MediaOpChain {
    handles: Vec<tokio::task::JoinHandle<()>>,
    tail: Option<tokio::sync::oneshot::Receiver<()>>,
    drain: Option<tokio::task::JoinHandle<()>>,
}

type MediaOpTail = Arc<Mutex<MediaOpChain>>;

/// What application shutdown could stop before its deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MediaShutdown {
    pub(crate) unsettled_watchers: usize,
    pub(crate) ops_settled: bool,
}

impl MediaShutdown {
    pub(crate) fn is_settled(&self) -> bool {
        self.unsettled_watchers == 0 && self.ops_settled
    }
}

static MEDIA_OP_TAIL: LazyLock<MediaOpTail> =
    LazyLock::new(|| Arc::new(Mutex::new(MediaOpChain::default())));
static MEDIA_OP_PENDING: LazyLock<Arc<AtomicUsize>> =
    LazyLock::new(|| Arc::new(AtomicUsize::new(0)));
static MEDIA_PICK_IN_FLIGHT: Mutex<Option<tokio::task::JoinHandle<()>>> = Mutex::new(None);
static MEDIA_QUEUE_IN_FLIGHT: Mutex<Option<tokio::task::JoinHandle<()>>> = Mutex::new(None);
static MEDIA_SOURCES_IN_FLIGHT: Mutex<Option<tokio::task::JoinHandle<()>>> = Mutex::new(None);
static MEDIA_OP_OUTCOME: Mutex<Option<MediaOpOutcome>> = Mutex::new(None);

pub(crate) struct Latest<T>(Arc<Mutex<Option<T>>>);

impl<T> Clone for Latest<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T> Latest<T> {
    pub(crate) fn new() -> Self {
        Self(Arc::new(Mutex::new(None)))
    }

    pub(crate) fn put(&self, value: T) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(value);
    }

    pub(crate) fn take(&self) -> Option<T> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MediaOpOutcome {
    Stale,
    Refused(&'static str),
    Unsupported,
    Cancelled,
    Failed,
    TimedOut,
    Busy,
}

impl MediaOpOutcome {
    pub(crate) fn status_text(self) -> &'static str {
        match self {
            Self::Stale => "Media operation skipped because the player changed",
            Self::Refused("shuffle") => "Media operation needs known shuffle state",
            Self::Refused("loop") => "Media operation needs known loop state",
            Self::Refused("queue") => "Media queue item needs the current player's state",
            Self::Refused("playlist") => "Media playlist needs the current player's state",
            Self::Refused("state") => "Media operation needs the player's current state",
            Self::Refused(_) => "Media operation was refused",
            Self::Unsupported => "This player does not support that control",
            Self::Cancelled => "Media operation was cancelled",
            Self::Failed => "Media operation failed",
            Self::TimedOut => "Media operation timed out",
            Self::Busy => "Media controls are busy",
        }
    }
}

fn record_outcome(slot: &Mutex<Option<MediaOpOutcome>>, outcome: MediaOpOutcome) {
    *slot.lock().unwrap_or_else(|error| error.into_inner()) = Some(outcome);
}

fn record_refusal(slot: &Mutex<Option<MediaOpOutcome>>, field: &'static str) {
    let outcome = MediaOpOutcome::Refused(field);
    record_outcome(slot, outcome);
}

fn take_outcome(slot: &Mutex<Option<MediaOpOutcome>>) -> Option<MediaOpOutcome> {
    slot.lock()
        .unwrap_or_else(|error| error.into_inner())
        .take()
}

fn publish_outcome(outcome: MediaOpOutcome, waker: &TerminalWaker) {
    record_outcome(&MEDIA_OP_OUTCOME, outcome);
    if let Err(error) = waker.wake() {
        tracing::debug!(target: "thegn::media", %error, "media operation outcome wake failed");
    }
}

fn pulse(waker: &TerminalWaker) {
    if let Err(error) = waker.wake() {
        tracing::debug!(target: "thegn::media", %error, "media operation outcome wake failed");
    }
}

fn generation_is_current(
    captured: u64,
    generation: &MediaGeneration,
    slot: &Mutex<Option<MediaOpOutcome>>,
) -> bool {
    if generation.current() == captured {
        true
    } else {
        record_outcome(slot, MediaOpOutcome::Stale);
        false
    }
}

pub(crate) fn take_op_outcome() -> Option<MediaOpOutcome> {
    take_outcome(&MEDIA_OP_OUTCOME)
}

fn replace_in_flight(
    slot: &Mutex<Option<tokio::task::JoinHandle<()>>>,
    handle: tokio::task::JoinHandle<()>,
) {
    let previous = slot
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .replace(handle);
    if let Some(previous) = previous {
        previous.abort();
    }
}

async fn within_media_budget<F, T>(future: F) -> Option<T>
where
    F: Future<Output = T>,
{
    match tokio::time::timeout(MEDIA_OP_BUDGET, future).await {
        Ok(value) => Some(value),
        Err(_) => {
            tracing::warn!(target: "thegn::media", budget_secs = MEDIA_OP_BUDGET.as_secs(), "media fetch exceeded its time budget");
            None
        }
    }
}

struct PendingOp(Arc<AtomicUsize>);

impl Drop for PendingOp {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Queue one operation behind the current tail. The reservation bounds both
/// running and queued work, and the tail lock defines the operation order.
#[cfg(test)]
fn chain_op<F>(tail: &MediaOpTail, pending: &Arc<AtomicUsize>, cap: usize, future: F) -> bool
where
    F: Future<Output = ()> + Send + 'static,
{
    chain_op_inner(tail, pending, cap, MEDIA_OP_BUDGET, None, None, future)
}

fn chain_op_with_waker<F>(
    tail: &MediaOpTail,
    pending: &Arc<AtomicUsize>,
    cap: usize,
    budget: Duration,
    waker: TerminalWaker,
    future: F,
) -> bool
where
    F: Future<Output = ()> + Send + 'static,
{
    chain_op_inner(
        tail,
        pending,
        cap,
        budget,
        Some(waker),
        Some(&MEDIA_OP_OUTCOME),
        future,
    )
}

#[cfg(test)]
fn chain_op_with_outcome<F>(
    tail: &MediaOpTail,
    pending: &Arc<AtomicUsize>,
    cap: usize,
    outcome: &Mutex<Option<MediaOpOutcome>>,
    future: F,
) -> bool
where
    F: Future<Output = ()> + Send + 'static,
{
    chain_op_inner(
        tail,
        pending,
        cap,
        MEDIA_OP_BUDGET,
        None,
        Some(outcome),
        future,
    )
}

fn chain_op_inner<F>(
    tail: &MediaOpTail,
    pending: &Arc<AtomicUsize>,
    cap: usize,
    budget: Duration,
    timeout_waker: Option<TerminalWaker>,
    busy_outcome: Option<&Mutex<Option<MediaOpOutcome>>>,
    future: F,
) -> bool
where
    F: Future<Output = ()> + Send + 'static,
{
    if pending
        .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
            (count < cap).then_some(count + 1)
        })
        .is_err()
    {
        if let Some(slot) = busy_outcome {
            record_outcome(slot, MediaOpOutcome::Busy);
        }
        return false;
    }

    let mut chain = tail.lock().unwrap_or_else(|error| error.into_inner());
    chain.handles.retain(|handle| !handle.is_finished());
    let previous = chain.tail.take();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let pending_guard = PendingOp(pending.clone());
    let handle = tokio::spawn(async move {
        let _pending = pending_guard;
        if let Some(previous) = previous {
            match previous.await {
                Ok(()) | Err(_) => {}
            }
        }
        let _done = done_tx;
        if tokio::time::timeout(budget, future).await.is_err() {
            tracing::warn!(target: "thegn::media", budget_secs = budget.as_secs(), "media operation exceeded its time budget");
            record_outcome(&MEDIA_OP_OUTCOME, MediaOpOutcome::TimedOut);
            if let Some(waker) = timeout_waker {
                pulse(&waker);
            }
        }
        drop(_pending);
        drop(_done);
    });
    chain.handles.push(handle);
    chain.tail = Some(done_rx);
    true
}

async fn snapshot_or_log(
    client: &thegn_media::MediaClient,
    operation: &'static str,
) -> Result<Option<thegn_core::media::MediaSnapshot>, ()> {
    match client.snapshot_with_caps().await {
        Ok(snapshot) => Ok(snapshot),
        Err(e) => {
            tracing::debug!(target: "thegn::media", error = %e, operation, "media snapshot failed after operation");
            Err(())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadFailure {
    Failed,
    TimedOut,
}

async fn bounded_read(
    client: &thegn_media::MediaClient,
    operation: &'static str,
) -> Result<Option<thegn_core::media::MediaSnapshot>, ReadFailure> {
    match tokio::time::timeout(MEDIA_READ_BUDGET, client.snapshot_with_caps()).await {
        Ok(Ok(snapshot)) => Ok(snapshot),
        Ok(Err(error)) => {
            tracing::debug!(target: "thegn::media", %error, operation, "media snapshot failed");
            Err(ReadFailure::Failed)
        }
        Err(_) => {
            tracing::warn!(target: "thegn::media", operation, budget_secs = MEDIA_READ_BUDGET.as_secs(), "media snapshot exceeded its read budget");
            Err(ReadFailure::TimedOut)
        }
    }
}

async fn run_transport_op(
    client: &thegn_media::MediaClient,
    cfg: &thegn_core::config::MediaConfig,
    op: &MediaOp,
    captured_generation: u64,
    still_current: &(dyn Fn() -> bool + Send + Sync),
    outcome: &Mutex<Option<MediaOpOutcome>>,
) -> Option<Result<Option<thegn_core::media::MediaSnapshot>, ReadFailure>> {
    let cur = match bounded_read(client, "preflight").await {
        Ok(cur) => cur,
        Err(ReadFailure::Failed) => {
            record_outcome(outcome, MediaOpOutcome::Refused("state"));
            return None;
        }
        Err(ReadFailure::TimedOut) => {
            record_outcome(outcome, MediaOpOutcome::TimedOut);
            return None;
        }
    };
    if !still_current() {
        record_outcome(outcome, MediaOpOutcome::Stale);
        return None;
    }
    let cur_state = cur.as_ref().map(|snapshot| &snapshot.state);
    let caps = cur
        .as_ref()
        .map(|snapshot| snapshot.caps)
        .unwrap_or_else(|| client.caps());
    if !op_supported(op, &caps, cur_state) {
        tracing::debug!(target: "thegn::media", op = ?op, "media operation is unsupported by the selected player");
        record_outcome(outcome, MediaOpOutcome::Unsupported);
        return None;
    }
    let effect = tokio::time::timeout(MEDIA_OP_BUDGET, async {
        match op {
            MediaOp::PlayPause => Some(client.play_pause().await),
            MediaOp::Next => Some(client.next().await),
            MediaOp::Previous => Some(client.previous().await),
            MediaOp::ShuffleToggle => match shuffle_target(cur.as_ref()) {
                Ok(on) => Some(client.set_shuffle(on).await),
                Err(error) => {
                    tracing::warn!(target: "thegn::media", outcome = ?error, "media shuffle toggle preflight failed");
                    record_refusal(outcome, "shuffle");
                    None
                }
            },
            MediaOp::LoopCycle => match loop_target(cur.as_ref()) {
                Ok(next) => Some(client.set_loop(next).await),
                Err(error) => {
                    tracing::warn!(target: "thegn::media", outcome = ?error, "media loop cycle preflight failed");
                    record_refusal(outcome, "loop");
                    None
                }
            },
            MediaOp::VolumeUp => Some(client.volume_step(cfg.volume_step).await),
            MediaOp::VolumeDown => Some(client.volume_step(-cfg.volume_step).await),
            MediaOp::SeekForward | MediaOp::SeekBack => {
                let kind = cur_state.map(|state| state.kind).unwrap_or_default();
                let step = cfg.seek_step(kind);
                Some(client.seek(step, matches!(op, MediaOp::SeekForward)).await)
            }
            MediaOp::PlayQueueItem(lease) => match queue_lease_check(
                lease,
                captured_generation,
                cur.as_ref(),
            ) {
                Ok(()) => Some(client.play_queue_item(&lease.id).await),
                Err(refusal) => {
                    tracing::debug!(target: "thegn::media", outcome = ?refusal, "media queue item lease refused");
                    record_outcome(outcome, refusal);
                    None
                }
            },
            MediaOp::ChapterNext => Some(client.chapter_next().await),
            MediaOp::ChapterPrev => Some(client.chapter_prev().await),
            MediaOp::FullscreenToggle => Some(client.toggle_fullscreen().await),
        }
    })
    .await;
    match effect {
        Err(_) => {
            tracing::warn!(target: "thegn::media", budget_secs = MEDIA_OP_BUDGET.as_secs(), "media operation exceeded its effect time budget");
            record_outcome(outcome, MediaOpOutcome::TimedOut);
        }
        Ok(Some(Err(thegn_media::MediaError::Stale(_)))) => {
            record_outcome(outcome, MediaOpOutcome::Stale);
        }
        Ok(Some(Err(thegn_media::MediaError::Unsupported(_)))) => {
            record_outcome(outcome, MediaOpOutcome::Unsupported);
        }
        Ok(Some(Err(error))) => {
            tracing::warn!(target: "thegn::media", error = %error, "media op {op:?} failed");
            record_outcome(outcome, media_error_outcome(&error));
        }
        Ok(Some(Ok(()))) | Ok(None) => {}
    }
    Some(bounded_read(client, "transport").await)
}

fn delivery_from_read(
    generation: u64,
    read: Result<Option<thegn_core::media::MediaSnapshot>, ()>,
) -> Option<crate::media_watch::MediaSnapshotDelivery> {
    read.ok()
        .map(|snapshot| crate::media_watch::MediaSnapshotDelivery {
            generation,
            snapshot,
            health: None,
        })
}

fn send_delivery(
    tx: &crate::media_watch::SnapshotSender,
    delivery: crate::media_watch::MediaSnapshotDelivery,
) -> bool {
    match crate::media_watch::offer(tx, delivery) {
        Ok(true) => {
            MEDIA_DELIVERY_EPOCH.fetch_add(1, Ordering::AcqRel);
            true
        }
        Ok(false) => false,
        Err(()) => {
            tracing::debug!(target: "thegn::media", "media snapshot receiver closed");
            false
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaPreflightError {
    StateUnknown(&'static str),
}

fn shuffle_target(
    snapshot: Option<&thegn_core::media::MediaSnapshot>,
) -> Result<bool, MediaPreflightError> {
    snapshot
        .and_then(|snapshot| snapshot.state.shuffle)
        .map(|on| !on)
        .ok_or(MediaPreflightError::StateUnknown("shuffle"))
}

fn loop_target(
    snapshot: Option<&thegn_core::media::MediaSnapshot>,
) -> Result<thegn_core::media::LoopMode, MediaPreflightError> {
    snapshot
        .and_then(|snapshot| snapshot.state.loop_mode)
        .map(thegn_core::media::LoopMode::cycle)
        .ok_or(MediaPreflightError::StateUnknown("loop"))
}

/// Identifies one live media watcher/config/player selection. Snapshot
/// producers capture the value before doing any async work so a result from an
/// operation that began before a restart can never replace the new selection.
#[derive(Clone, Debug)]
pub(crate) struct MediaGeneration(std::sync::Arc<std::sync::atomic::AtomicU64>);

impl MediaGeneration {
    pub(crate) fn new() -> Self {
        Self(std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)))
    }

    pub(crate) fn current(&self) -> u64 {
        self.0.load(std::sync::atomic::Ordering::Acquire)
    }

    fn advance(&self) -> u64 {
        thegn_media::mpv::synchronize_mutation_invalidation(|| {
            self.0.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1
        })
    }
}

/// A media transport op dispatched from a keybind / palette row / panel control.
#[derive(Debug, Clone)]
pub(crate) enum MediaOp {
    PlayPause,
    Next,
    Previous,
    ShuffleToggle,
    LoopCycle,
    VolumeUp,
    VolumeDown,
    /// Seek within the track; the step is derived from the loaded media kind
    /// (audio vs video) and `[media] seek_step*`.
    SeekForward,
    SeekBack,
    /// Jump to a queue entry tied to the player that listed it.
    PlayQueueItem(QueueItemLease),
    ChapterNext,
    ChapterPrev,
    FullscreenToggle,
}

fn op_supported(
    op: &MediaOp,
    caps: &thegn_core::media::MediaCaps,
    state: Option<&thegn_core::media::MediaState>,
) -> bool {
    match op {
        MediaOp::ShuffleToggle => caps.shuffle,
        MediaOp::LoopCycle => caps.loop_mode,
        MediaOp::VolumeUp | MediaOp::VolumeDown => caps.volume,
        MediaOp::SeekForward | MediaOp::SeekBack => {
            caps.seek && state.is_none_or(|state| state.can_seek)
        }
        MediaOp::PlayQueueItem(_) => caps.queue,
        MediaOp::ChapterNext | MediaOp::ChapterPrev => caps.chapters,
        MediaOp::FullscreenToggle => caps.fullscreen,
        MediaOp::PlayPause => state.is_some(),
        MediaOp::Next => state.is_some_and(|state| state.can_go_next),
        MediaOp::Previous => state.is_some_and(|state| state.can_go_previous),
    }
}

fn media_error_outcome(error: &thegn_media::MediaError) -> MediaOpOutcome {
    match error {
        thegn_media::MediaError::NoPlayer => MediaOpOutcome::Refused("state"),
        thegn_media::MediaError::Unsupported(_) => MediaOpOutcome::Unsupported,
        thegn_media::MediaError::Stale(_) => MediaOpOutcome::Stale,
        thegn_media::MediaError::Unavailable(_) | thegn_media::MediaError::Backend(_) => {
            MediaOpOutcome::Failed
        }
        thegn_media::MediaError::Busy(_) => MediaOpOutcome::Busy,
        thegn_media::MediaError::Timeout(_) => MediaOpOutcome::TimedOut,
        thegn_media::MediaError::Cancelled(_) => MediaOpOutcome::Cancelled,
        thegn_media::MediaError::Shutdown(_) => MediaOpOutcome::Failed,
    }
}

fn queue_lease_check(
    lease: &QueueItemLease,
    generation: u64,
    current: Option<&thegn_core::media::MediaSnapshot>,
) -> Result<(), MediaOpOutcome> {
    if lease.generation != generation {
        return Err(MediaOpOutcome::Stale);
    }
    let Some(snapshot) = current else {
        return Err(MediaOpOutcome::Refused("queue"));
    };
    if snapshot.state.player != lease.player {
        return Err(MediaOpOutcome::Stale);
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlaylistLease {
    pub(crate) id: String,
    pub(crate) player: String,
    pub(crate) generation: u64,
}

pub(crate) fn playlist_key(generation: u64, player: &str, id: &str) -> String {
    format!("media-playlist:{generation}:{}:{player}{id}", player.len())
}

pub(crate) fn parse_playlist_key(rest: &str) -> Option<PlaylistLease> {
    let (generation, rest) = rest.split_once(':')?;
    let generation = generation.parse::<u64>().ok()?;
    let (length, tail) = rest.split_once(':')?;
    let length = length.parse::<usize>().ok()?;
    let player = tail.get(..length)?;
    let id = tail.get(length..)?;
    if id.is_empty() {
        return None;
    }
    Some(PlaylistLease {
        id: id.to_string(),
        player: player.to_string(),
        generation,
    })
}

fn playlist_lease_check(
    lease: &PlaylistLease,
    generation: u64,
    current: Option<&thegn_core::media::MediaSnapshot>,
) -> Result<(), MediaOpOutcome> {
    if lease.generation != generation {
        return Err(MediaOpOutcome::Stale);
    }
    let Some(current) = current else {
        return Err(MediaOpOutcome::Stale);
    };
    if !lease.player.is_empty() && current.state.player == lease.player {
        Ok(())
    } else {
        Err(MediaOpOutcome::Stale)
    }
}

fn playlist_activation_check(
    lease: &PlaylistLease,
    generation: u64,
    current: Option<&thegn_core::media::MediaSnapshot>,
) -> Result<(), MediaOpOutcome> {
    playlist_lease_check(lease, generation, current)?;
    if current.is_some_and(|snapshot| snapshot.caps.playlists) {
        Ok(())
    } else {
        Err(MediaOpOutcome::Unsupported)
    }
}

/// An async result that opens a secondary media picker palette.
pub(crate) enum MediaPick {
    Playlists {
        listed_for: String,
        generation: u64,
        page: Result<thegn_core::media::PlaylistPage, String>,
    },
    Players {
        generation: u64,
        result: Result<Vec<String>, String>,
    },
}

pub(crate) fn media_pick_is_current(pick: &MediaPick, generation: u64) -> bool {
    match pick {
        MediaPick::Playlists {
            generation: captured,
            ..
        }
        | MediaPick::Players {
            generation: captured,
            ..
        } => *captured == generation,
    }
}

fn publish_pick_if_current(
    generation: &MediaGeneration,
    pick: MediaPick,
    slot: &Latest<MediaPick>,
) -> bool {
    if media_pick_is_current(&pick, generation.current()) {
        slot.put(pick);
        true
    } else {
        false
    }
}

pub(crate) fn pick_palette(pick: MediaPick) -> Result<Vec<crate::palette::PaletteItem>, String> {
    match pick {
        MediaPick::Playlists { page: Ok(page), .. } if page.items.is_empty() => {
            Err("Media: nothing to pick".into())
        }
        MediaPick::Players {
            result: Ok(players),
            ..
        } if players.is_empty() => Err("Media: nothing to pick".into()),
        MediaPick::Playlists {
            listed_for,
            generation,
            page: Ok(page),
        } => Ok(page
            .items
            .into_iter()
            .map(|playlist| {
                crate::palette::PaletteItem::new(
                    playlist_key(generation, &listed_for, &playlist.id),
                    format!("\u{1f3b5} {}", playlist.name),
                )
            })
            .collect()),
        MediaPick::Players {
            result: Ok(players),
            ..
        } => Ok(players
            .into_iter()
            .take(thegn_core::media::MAX_PLAYERS)
            .map(|player| {
                crate::palette::PaletteItem::new(
                    format!("media-player:{player}"),
                    format!("\u{25b6} {player}"),
                )
            })
            .collect()),
        MediaPick::Playlists {
            page: Err(error), ..
        } => Err(format!("Media: could not list playlists: {error}")),
        MediaPick::Players {
            result: Err(error), ..
        } => Err(format!("Media: could not list players: {error}")),
    }
}

pub(crate) fn pick_note(pick: &MediaPick) -> Option<String> {
    match pick {
        MediaPick::Playlists { page: Ok(page), .. }
            if page.hidden() > 0 && !page.items.is_empty() =>
        {
            let hidden = page.hidden();
            let noun = if hidden == 1 { "playlist" } else { "playlists" };
            Some(format!("Media: {hidden} more {noun} not shown"))
        }
        MediaPick::Players {
            result: Ok(players),
            ..
        } if players.len() > thegn_core::media::MAX_PLAYERS => Some(format!(
            "Media: more than {max} players; the first {max} are shown",
            max = thegn_core::media::MAX_PLAYERS
        )),
        _ => None,
    }
}

/// The effective media config: the configured `[media]` with the runtime player
/// override (the "Select player" pick) floated to the front of the priority list.
pub(crate) fn media_effective_cfg(
    base: &thegn_core::config::MediaConfig,
    player_override: Option<&String>,
) -> thegn_core::config::MediaConfig {
    let mut cfg = base.clone();
    if let Some(p) = player_override {
        cfg.players_priority.retain(|x| x != p);
        cfg.players_priority.insert(0, p.clone());
    }
    cfg
}

/// Spawn the now-playing watcher: a push-signal stream on the native MPRIS path,
/// else a slow poll for backends without signals (playerctl / AppleScript).
/// Returns the task handle so the caller can abort it on a config/player change; `None` when
/// media is disabled.
fn spawn_media_watch(
    cfg: thegn_core::config::MediaConfig,
    generation: u64,
    tx: crate::media_watch::SnapshotSender,
    waker: TerminalWaker,
    previous: Option<tokio::task::JoinHandle<()>>,
) -> Option<tokio::task::JoinHandle<()>> {
    // Body lives in `media_watch`; it resolves the backend, streams snapshots,
    // self-heals, and respawns on stream end.
    crate::media_watch::spawn(cfg, generation, tx, waker, previous)
}

/// Abort any running watcher and (re)spawn one for `cfg`. Called at startup, on
/// config reload (handles enable/disable live), and on a player-override change.
pub(crate) fn restart_media_watch(
    handle: &mut Option<tokio::task::JoinHandle<()>>,
    cfg: thegn_core::config::MediaConfig,
    generation: &MediaGeneration,
    tx: &crate::media_watch::SnapshotSender,
    waker: &TerminalWaker,
) {
    let generation_value = generation.advance();
    cancel_op_chain(&MEDIA_OP_TAIL);
    let previous = handle.take();
    if !cfg.enabled {
        *handle = previous.map(|previous| {
            tokio::spawn(async move {
                crate::media_watch::abort_and_join(Some(previous)).await;
            })
        });
        // No watcher will run, so nothing would ever push the clearing `None`:
        // push it here, or the last ▶ badge / Media section stick for the rest
        // of the session after `[media] enabled = false` (and activating the
        // badge opened a popup for a stale track).
        if send_delivery(
            tx,
            crate::media_watch::MediaSnapshotDelivery {
                generation: generation_value,
                snapshot: None,
                health: Some(crate::media_watch::MediaHealth::Fresh),
            },
        ) && let Err(error) = waker.wake()
        {
            tracing::debug!(target: "thegn::media", %error, "media clear wake failed");
        }
        return;
    }
    *handle = spawn_media_watch(cfg, generation_value, tx.clone(), waker.clone(), previous);
}

fn cancel_op_chain(tail: &MediaOpTail) {
    let mut chain = tail.lock().unwrap_or_else(|error| error.into_inner());
    if chain.handles.is_empty() {
        return;
    }
    let handles = std::mem::take(&mut chain.handles);
    for handle in &handles {
        handle.abort();
    }
    let previous_drain = chain.drain.take();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let joiner = tokio::spawn(async move {
        if let Some(previous_drain) = previous_drain {
            match previous_drain.await {
                Ok(()) | Err(_) => {}
            }
        }
        for handle in handles {
            match handle.await {
                Ok(()) => {}
                Err(error) if error.is_cancelled() => {}
                Err(error) => {
                    tracing::warn!(target: "thegn::media", %error, "media operation chain join failed");
                }
            }
        }
        let _done = done_tx;
    });
    chain.tail = Some(done_rx);
    chain.drain = Some(joiner);
}

async fn shutdown_media_parts(
    tail: &MediaOpTail,
    in_flight: &[&Mutex<Option<tokio::task::JoinHandle<()>>>],
    watchers: &crate::media_watch::WatcherRegistry,
    deadline: tokio::time::Instant,
) -> MediaShutdown {
    cancel_op_chain(tail);
    for slot in in_flight {
        let handle = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(handle) = handle {
            handle.abort();
        }
    }
    let unsettled_watchers = watchers.shutdown_until(deadline).await;
    let drain = tail
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .drain
        .take();
    let ops_settled = match drain {
        Some(drain) => tokio::time::timeout_at(deadline, drain).await.is_ok(),
        None => true,
    };
    MediaShutdown {
        unsettled_watchers,
        ops_settled,
    }
}

pub(crate) async fn shutdown_media_until(deadline: tokio::time::Instant) -> MediaShutdown {
    shutdown_media_parts(
        &MEDIA_OP_TAIL,
        &[
            &MEDIA_PICK_IN_FLIGHT,
            &MEDIA_QUEUE_IN_FLIGHT,
            &MEDIA_SOURCES_IN_FLIGHT,
        ],
        &crate::media_watch::WATCHERS,
        deadline,
    )
    .await
}

/// Fire a transport op off-thread, then push the resulting snapshot so the badge/
/// panel update immediately (the signal watcher would also catch it).
pub(crate) fn spawn_media_op(
    cfg: thegn_core::config::MediaConfig,
    op: MediaOp,
    generation: &MediaGeneration,
    tx: crate::media_watch::SnapshotSender,
    waker: TerminalWaker,
) {
    let captured_generation = generation.current();
    let generation_guard = generation.clone();
    let outcome_waker = waker.clone();
    let overload_waker = waker.clone();
    let accepted = chain_op_with_waker(
        &MEDIA_OP_TAIL,
        &MEDIA_OP_PENDING,
        MAX_PENDING_MEDIA_OPS,
        MEDIA_TRANSPORT_BUDGET,
        waker.clone(),
        async move {
            if !generation_is_current(captured_generation, &generation_guard, &MEDIA_OP_OUTCOME) {
                pulse(&outcome_waker);
                return;
            }
            let client = match crate::media_secret::client_for(&cfg).await {
                Ok(client) => client,
                Err(error) => {
                    tracing::debug!(target: "thegn::media", %error, "media client unavailable");
                    publish_outcome(MediaOpOutcome::Failed, &outcome_waker);
                    return;
                }
            };
            let fence_generation = generation_guard.clone();
            let read = thegn_media::mpv::with_mutation_fence(
                move || fence_generation.current() == captured_generation,
                run_transport_op(
                    &client,
                    &cfg,
                    &op,
                    captured_generation,
                    &|| generation_guard.current() == captured_generation,
                    &MEDIA_OP_OUTCOME,
                ),
            )
            .await;
            pulse(&outcome_waker);
            if let Some(read) = read
                && let Some(delivery) =
                    delivery_from_read(captured_generation, read.map_err(|_| ()))
                && send_delivery(&tx, delivery)
                && let Err(error) = waker.wake()
            {
                tracing::debug!(target: "thegn::media", %error, "media transport wake failed");
            }
        },
    );
    if !accepted {
        tracing::debug!(target: "thegn::media", "media operation dropped because the pending limit was reached");
        pulse(&overload_waker);
    }
}

/// Map a panel hit to the same off-loop operation used by keyboard actions.
/// Keeping this conversion here means the panel never learns provider details.
pub(crate) fn spawn_media_action(
    cfg: thegn_core::config::MediaConfig,
    action: crate::panel::MediaAction,
    generation: &MediaGeneration,
    tx: crate::media_watch::SnapshotSender,
    waker: TerminalWaker,
) {
    let op = match action {
        crate::panel::MediaAction::PlayPause => MediaOp::PlayPause,
        crate::panel::MediaAction::Next => MediaOp::Next,
        crate::panel::MediaAction::Previous => MediaOp::Previous,
        crate::panel::MediaAction::Shuffle => MediaOp::ShuffleToggle,
        crate::panel::MediaAction::Loop => MediaOp::LoopCycle,
        crate::panel::MediaAction::VolumeUp => MediaOp::VolumeUp,
        crate::panel::MediaAction::VolumeDown => MediaOp::VolumeDown,
        crate::panel::MediaAction::SeekForward => MediaOp::SeekForward,
        crate::panel::MediaAction::SeekBack => MediaOp::SeekBack,
        crate::panel::MediaAction::ChapterNext => MediaOp::ChapterNext,
        crate::panel::MediaAction::ChapterPrev => MediaOp::ChapterPrev,
        crate::panel::MediaAction::Fullscreen => MediaOp::FullscreenToggle,
    };
    spawn_media_op(cfg, op, generation, tx, waker);
}

/// Activate a playlist off-loop and publish its result under the generation
/// that was current when the request was made.
pub(crate) fn spawn_media_playlist(
    cfg: thegn_core::config::MediaConfig,
    lease: PlaylistLease,
    generation: &MediaGeneration,
    tx: crate::media_watch::SnapshotSender,
    waker: TerminalWaker,
) {
    let captured_generation = generation.current();
    let generation_guard = generation.clone();
    let outcome_waker = waker.clone();
    let overload_waker = waker.clone();
    let accepted = chain_op_with_waker(
        &MEDIA_OP_TAIL,
        &MEDIA_OP_PENDING,
        MAX_PENDING_MEDIA_OPS,
        MEDIA_OP_BUDGET,
        waker.clone(),
        async move {
            if !generation_is_current(captured_generation, &generation_guard, &MEDIA_OP_OUTCOME) {
                pulse(&outcome_waker);
                return;
            }
            match crate::media_secret::client_for(&cfg).await {
                Ok(client) => {
                    if !generation_is_current(
                        captured_generation,
                        &generation_guard,
                        &MEDIA_OP_OUTCOME,
                    ) {
                        pulse(&outcome_waker);
                        return;
                    }
                    match bounded_read(&client, "playlist preflight").await {
                        Ok(current) => {
                            if let Err(outcome) = playlist_activation_check(
                                &lease,
                                captured_generation,
                                current.as_ref(),
                            ) {
                                if outcome == MediaOpOutcome::Unsupported {
                                    tracing::debug!(target: "thegn::media", playlist = %lease.id, "playlist activation is unsupported by the selected player");
                                }
                                publish_outcome(outcome, &outcome_waker);
                                return;
                            }
                        }
                        Err(ReadFailure::Failed) => {
                            publish_outcome(MediaOpOutcome::Refused("playlist"), &outcome_waker);
                            return;
                        }
                        Err(ReadFailure::TimedOut) => {
                            publish_outcome(MediaOpOutcome::TimedOut, &outcome_waker);
                            return;
                        }
                    }
                    if !generation_is_current(
                        captured_generation,
                        &generation_guard,
                        &MEDIA_OP_OUTCOME,
                    ) {
                        pulse(&outcome_waker);
                        return;
                    }
                    let mutation_generation = generation_guard.clone();
                    if let Err(error) = thegn_media::mpv::with_mutation_fence(
                        move || mutation_generation.current() == captured_generation,
                        client.activate_playlist(&lease.id),
                    )
                    .await
                    {
                        let outcome = media_error_outcome(&error);
                        if matches!(outcome, MediaOpOutcome::Stale | MediaOpOutcome::Unsupported) {
                            publish_outcome(outcome, &outcome_waker);
                            return;
                        }
                        tracing::warn!(target: "thegn::media", error = %error, "playlist {} activation failed", lease.id);
                        publish_outcome(outcome, &outcome_waker);
                    }
                    if let Some(delivery) = delivery_from_read(
                        captured_generation,
                        snapshot_or_log(&client, "playlist").await,
                    ) && send_delivery(&tx, delivery)
                        && let Err(error) = waker.wake()
                    {
                        tracing::debug!(target: "thegn::media", %error, "media playlist wake failed");
                    }
                }
                Err(error) => {
                    tracing::debug!(target: "thegn::media", %error, "media client unavailable");
                    publish_outcome(MediaOpOutcome::Failed, &outcome_waker);
                }
            }
        },
    );
    if !accepted {
        tracing::debug!(target: "thegn::media", "playlist activation dropped because the pending limit was reached");
        pulse(&overload_waker);
    }
}

/// Fetch the playlist / player list off-thread for the secondary picker.
pub(crate) fn spawn_media_pick(
    cfg: thegn_core::config::MediaConfig,
    players: bool,
    generation: &MediaGeneration,
    slot: Latest<MediaPick>,
    waker: TerminalWaker,
) {
    let captured_generation = generation.current();
    let generation_guard = generation.clone();
    let handle = tokio::spawn(async move {
        let result = within_media_budget(async {
            match crate::media_secret::client_for(&cfg).await {
                Ok(client) if players => MediaPick::Players {
                    generation: captured_generation,
                    result: client.players().await.map_err(|error| error.to_string()),
                },
                Ok(client) => match bounded_read(&client, "playlist list").await {
                    Ok(snapshot) => {
                        let listed_for = match snapshot {
                            Some(snapshot) => snapshot.state.player,
                            None => String::new(),
                        };
                        match client.playlist_page().await {
                            Ok(page) => MediaPick::Playlists {
                                listed_for,
                                generation: captured_generation,
                                page: Ok(page),
                            },
                            Err(error) => {
                                tracing::debug!(target: "thegn::media", error = %error, "media playlist fetch failed");
                                MediaPick::Playlists {
                                    listed_for,
                                    generation: captured_generation,
                                    page: Err(error.to_string()),
                                }
                            }
                        }
                    }
                    Err(_) => MediaPick::Playlists {
                        listed_for: String::new(),
                        generation: captured_generation,
                        page: Err("could not read the current player".into()),
                    },
                },
                Err(error) if players => MediaPick::Players {
                    generation: captured_generation,
                    result: Err(error.to_string()),
                },
                Err(error) => MediaPick::Playlists {
                    listed_for: String::new(),
                    generation: captured_generation,
                    page: Err(error.to_string()),
                },
            }
        })
        .await;
        let pick = match result {
            Some(pick) => pick,
            None if players => MediaPick::Players {
                generation: captured_generation,
                result: Err("timed out".into()),
            },
            None => MediaPick::Playlists {
                listed_for: String::new(),
                generation: captured_generation,
                page: Err("timed out".into()),
            },
        };
        publish_pick_if_current(&generation_guard, pick, &slot);
        let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
    });
    replace_in_flight(&MEDIA_PICK_IN_FLIGHT, handle);
}

/// Fetch the play queue / up-next list off-thread for the docked Media panel.
pub(crate) fn spawn_media_queue(
    cfg: thegn_core::config::MediaConfig,
    request: MediaRequest,
    slot: Latest<MediaQueueDelivery>,
    waker: TerminalWaker,
) {
    let handle = tokio::spawn(async move {
        let queue = within_media_budget(async {
            match crate::media_secret::client_for(&cfg).await {
                Ok(client) => match client.queue_page().await {
                    Ok(queue) => Ok(queue),
                    Err(e) => {
                        tracing::debug!(target: "thegn::media", error = %e, "media queue fetch failed");
                        Err(e.to_string())
                    }
                },
                Err(error) => Err(error.to_string()),
            }
        })
        .await
        .unwrap_or_else(|| Err("media queue fetch timed out".to_string()));
        slot.put(MediaQueueDelivery { request, queue });
        let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
    });
    replace_in_flight(&MEDIA_QUEUE_IN_FLIGHT, handle);
}

/// Fetch the provider's source/player list off-loop for the docked panel.
/// Request tagging lets the panel reject a response from an obsolete source
/// selection or snapshot generation.
pub(crate) fn spawn_media_sources(
    cfg: thegn_core::config::MediaConfig,
    request: MediaRequest,
    slot: Latest<MediaSourcesDelivery>,
    waker: TerminalWaker,
) {
    let handle = tokio::spawn(async move {
        let sources = list_sources(crate::media_secret::client_for(&cfg)).await;
        slot.put(MediaSourcesDelivery { request, sources });
        let _ = waker.wake();
    });
    replace_in_flight(&MEDIA_SOURCES_IN_FLIGHT, handle);
}

/// Connect and list sources under one media budget, so a connect that never
/// answers (credential lookup, session bus) still delivers a timeout.
async fn list_sources<C>(connect: C) -> Result<Vec<String>, String>
where
    C: Future<Output = Result<thegn_media::MediaClient, crate::media_secret::MediaClientError>>,
{
    within_media_budget(async {
        let client = match connect.await {
            Ok(client) => client,
            Err(error) => {
                tracing::debug!(target: "thegn::media", %error, "media sources unavailable");
                return Err(error.to_string());
            }
        };
        client.players().await.map_err(|error| {
            tracing::debug!(target: "thegn::media", %error, "media source listing failed");
            error.to_string()
        })
    })
    .await
    .unwrap_or_else(|| Err("media source listing timed out".to_string()))
}

#[cfg(test)]
mod tests {
    use super::{
        Latest, MEDIA_OP_BUDGET, MEDIA_READ_BUDGET, MEDIA_TRANSPORT_BUDGET, MediaGeneration,
        MediaOp, MediaOpChain, MediaOpOutcome, MediaOpTail, MediaPick, MediaPreflightError,
        MediaShutdown, PlaylistLease, ReadFailure, cancel_op_chain, chain_op, chain_op_inner,
        chain_op_with_outcome, delivery_from_read, generation_is_current, list_sources,
        loop_target, media_pick_is_current, op_supported, parse_playlist_key, pick_note,
        pick_palette, playlist_activation_check, playlist_key, playlist_lease_check,
        queue_lease_check, record_refusal, replace_in_flight, run_transport_op, shuffle_target,
        shutdown_media_parts, take_outcome, within_media_budget,
    };
    use crate::panel::media::QueueItemLease;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::{Arc, Mutex};
    use thegn_core::media::{LoopMode, MediaCaps, MediaSnapshot, MediaState};

    #[derive(Clone)]
    enum Script {
        Answer(Option<MediaState>),
        Fail,
        Hang,
        Slow(std::time::Duration, Option<MediaState>),
    }

    struct ScriptedMedia {
        preflight: Script,
        after: Script,
        reads: Arc<AtomicUsize>,
        effects: Arc<AtomicUsize>,
        effect_delay: std::time::Duration,
    }

    impl thegn_media::MediaBackend for ScriptedMedia {
        fn snapshot(
            &self,
        ) -> futures::future::BoxFuture<'_, Result<Option<MediaState>, thegn_media::MediaError>>
        {
            let script = if self.reads.fetch_add(1, std::sync::atomic::Ordering::AcqRel) == 0 {
                self.preflight.clone()
            } else {
                self.after.clone()
            };
            Box::pin(async move {
                match script {
                    Script::Answer(state) => Ok(state),
                    Script::Fail => Err(thegn_media::MediaError::Backend(
                        "scripted snapshot failure".into(),
                    )),
                    Script::Hang => std::future::pending().await,
                    Script::Slow(delay, state) => {
                        tokio::time::sleep(delay).await;
                        Ok(state)
                    }
                }
            })
        }

        fn play_pause(
            &self,
        ) -> futures::future::BoxFuture<'_, Result<(), thegn_media::MediaError>> {
            let effects = self.effects.clone();
            let delay = self.effect_delay;
            Box::pin(async move {
                tokio::time::sleep(delay).await;
                effects.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                Ok(())
            })
        }

        fn next(&self) -> futures::future::BoxFuture<'_, Result<(), thegn_media::MediaError>> {
            Box::pin(async { Ok(()) })
        }

        fn previous(&self) -> futures::future::BoxFuture<'_, Result<(), thegn_media::MediaError>> {
            Box::pin(async { Ok(()) })
        }

        fn set_shuffle(
            &self,
            _on: bool,
        ) -> futures::future::BoxFuture<'_, Result<(), thegn_media::MediaError>> {
            Box::pin(async { Ok(()) })
        }

        fn set_loop(
            &self,
            _mode: LoopMode,
        ) -> futures::future::BoxFuture<'_, Result<(), thegn_media::MediaError>> {
            Box::pin(async { Ok(()) })
        }

        fn volume_step(
            &self,
            _delta: f64,
        ) -> futures::future::BoxFuture<'_, Result<(), thegn_media::MediaError>> {
            Box::pin(async { Ok(()) })
        }

        fn playlists(
            &self,
        ) -> futures::future::BoxFuture<
            '_,
            Result<Vec<thegn_core::media::Playlist>, thegn_media::MediaError>,
        > {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn activate_playlist<'a>(
            &'a self,
            _id: &'a str,
        ) -> futures::future::BoxFuture<'a, Result<(), thegn_media::MediaError>> {
            Box::pin(async { Ok(()) })
        }

        fn caps(&self) -> MediaCaps {
            MediaCaps {
                volume: true,
                seek: true,
                ..MediaCaps::default()
            }
        }

        fn players(
            &self,
        ) -> futures::future::BoxFuture<'_, Result<Vec<String>, thegn_media::MediaError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    fn scripted_client(
        preflight: Script,
        after: Script,
        effect_delay: std::time::Duration,
    ) -> (thegn_media::MediaClient, Arc<AtomicUsize>) {
        let effects = Arc::new(AtomicUsize::new(0));
        (
            Box::new(ScriptedMedia {
                preflight,
                after,
                reads: Arc::new(AtomicUsize::new(0)),
                effects: effects.clone(),
                effect_delay,
            }),
            effects,
        )
    }

    fn playing_state() -> MediaState {
        MediaState {
            player: "scripted".into(),
            state: thegn_core::media::PlaybackState::Playing,
            ..MediaState::default()
        }
    }

    async fn finish_op_chain(tail: &MediaOpTail) {
        let (handles, drain) = {
            let mut chain = tail.lock().unwrap_or_else(|error| error.into_inner());
            (std::mem::take(&mut chain.handles), chain.drain.take())
        };
        for handle in handles {
            match handle.await {
                Ok(()) | Err(_) => {}
            }
        }
        if let Some(drain) = drain {
            match drain.await {
                Ok(()) | Err(_) => {}
            }
        }
    }

    /// Regression: the sources listing awaited the client connect outside
    /// the media budget, so a connect that never answered left the panel's
    /// sources request undelivered forever.
    #[tokio::test(start_paused = true)]
    async fn sources_listing_bounds_a_hanging_connect() {
        let result = tokio::time::timeout(
            MEDIA_OP_BUDGET * 2,
            list_sources(std::future::pending::<
                Result<thegn_media::MediaClient, crate::media_secret::MediaClientError>,
            >()),
        )
        .await
        .expect("a hanging connect must still deliver within the media budget");
        assert_eq!(result, Err("media source listing timed out".to_string()));

        let (client, _) = scripted_client(
            Script::Answer(None),
            Script::Answer(None),
            std::time::Duration::ZERO,
        );
        assert_eq!(list_sources(async { Ok(client) }).await, Ok(Vec::new()));
    }

    #[tokio::test]
    async fn shutdown_media_parts_cancels_ops_slots_and_watchers() {
        struct DropFlag(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::Release);
            }
        }

        let tail = Arc::new(Mutex::new(MediaOpChain::default()));
        let pending = Arc::new(AtomicUsize::new(0));
        let op_dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let task_op_dropped = op_dropped.clone();
        let (op_started_tx, op_started_rx) = tokio::sync::oneshot::channel();
        assert!(chain_op(&tail, &pending, 8, async move {
            let _guard = DropFlag(task_op_dropped);
            op_started_tx.send(()).unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        }));
        op_started_rx.await.unwrap();

        let slot_dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let task_slot_dropped = slot_dropped.clone();
        let (slot_started_tx, slot_started_rx) = tokio::sync::oneshot::channel();
        let slot = Mutex::new(None);
        replace_in_flight(
            &slot,
            tokio::spawn(async move {
                let _guard = DropFlag(task_slot_dropped);
                slot_started_tx.send(()).unwrap();
                std::future::pending::<()>().await;
            }),
        );
        slot_started_rx.await.unwrap();

        let watchers = crate::media_watch::WatcherRegistry::new();
        let watcher_dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let task_watcher_dropped = watcher_dropped.clone();
        let (watcher_started_tx, watcher_started_rx) = tokio::sync::oneshot::channel();
        drop(watchers.spawn_tracked(async move {
            let _guard = DropFlag(task_watcher_dropped);
            watcher_started_tx.send(()).unwrap();
            std::future::pending::<()>().await;
        }));
        watcher_started_rx.await.unwrap();

        let report = shutdown_media_parts(
            &tail,
            &[&slot],
            &watchers,
            tokio::time::Instant::now() + std::time::Duration::from_secs(5),
        )
        .await;
        assert_eq!(
            report,
            MediaShutdown {
                unsettled_watchers: 0,
                ops_settled: true,
            }
        );
        assert!(report.is_settled());
        assert!(op_dropped.load(std::sync::atomic::Ordering::Acquire));
        assert!(watcher_dropped.load(std::sync::atomic::Ordering::Acquire));
        for _ in 0..8 {
            if slot_dropped.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(slot_dropped.load(std::sync::atomic::Ordering::Acquire));
    }
    type GatedOperation = (MediaOp, fn(&mut MediaCaps));

    #[test]
    fn pick_palette_distinguishes_error_from_empty() {
        assert!(matches!(
            pick_palette(MediaPick::Playlists { listed_for: "spotify".into(), generation: 0, page: Err("boom".into()) }),
            Err(text) if text.contains("could not list playlists") && text.contains("boom")
        ));
        assert!(matches!(
            pick_palette(MediaPick::Playlists { listed_for: "spotify".into(), generation: 0, page: Ok(thegn_core::media::PlaylistPage::default()) }),
            Err(text) if text == "Media: nothing to pick"
        ));
        assert!(matches!(
            pick_palette(MediaPick::Players { generation: 0, result: Err("boom".into()) }),
            Err(text) if text.contains("could not list players") && text.contains("boom")
        ));
        assert!(matches!(
            pick_palette(MediaPick::Players { generation: 0, result: Ok(Vec::new()) }),
            Err(text) if text == "Media: nothing to pick"
        ));

        let playlists = pick_palette(MediaPick::Playlists {
            listed_for: "spotify".into(),
            generation: 7,
            page: Ok(thegn_core::media::PlaylistPage::from_rows(vec![
                thegn_core::media::Playlist {
                    id: "playlist-id".into(),
                    name: "Favorites".into(),
                },
            ])),
        })
        .unwrap();
        assert_eq!(playlists.len(), 1);
        assert_eq!(playlists[0].key, playlist_key(7, "spotify", "playlist-id"));

        let items = pick_palette(MediaPick::Players {
            generation: 0,
            result: Ok(vec!["mpv".into()]),
        })
        .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].key, "media-player:mpv");
    }

    #[test]
    fn playlist_key_round_trips_players_with_colons() {
        for player in ["spotify", "org.mpris.MediaPlayer2.vlc", "a:b", ""] {
            for id in ["p1", "x:y"] {
                let key = playlist_key(42, player, id);
                let rest = key.strip_prefix("media-playlist:").unwrap();
                assert_eq!(
                    parse_playlist_key(rest),
                    Some(PlaylistLease {
                        id: id.to_string(),
                        player: player.to_string(),
                        generation: 42,
                    })
                );
            }
        }
    }

    #[test]
    fn parse_playlist_key_refuses_malformed_keys() {
        for rest in [
            "",
            "x",
            "3:ab",
            "x:3:spotifyp1",
            "99:spotifyp1",
            "1:\u{e9}x",
            "7:spotify",
        ] {
            assert_eq!(
                parse_playlist_key(rest),
                None,
                "accepted malformed key {rest:?}"
            );
        }
    }

    #[test]
    fn pick_note_reports_hidden_playlists() {
        let page = thegn_core::media::PlaylistPage {
            items: (0..thegn_core::media::MAX_PLAYLISTS)
                .map(|index| thegn_core::media::Playlist {
                    id: format!("playlist-{index}"),
                    name: format!("Playlist {index}"),
                })
                .collect(),
            total: thegn_core::media::MAX_PLAYLISTS + 5,
        };
        assert!(matches!(
            pick_note(&MediaPick::Playlists { listed_for: "spotify".into(), generation: 0, page: Ok(page) }),
            Some(text) if text.contains("5 more playlists not shown")
        ));

        let page = thegn_core::media::PlaylistPage {
            items: vec![thegn_core::media::Playlist {
                id: "playlist-id".into(),
                name: "Favorites".into(),
            }],
            total: 1,
        };
        assert_eq!(
            pick_note(&MediaPick::Playlists {
                listed_for: "spotify".into(),
                generation: 0,
                page: Ok(page)
            }),
            None
        );
        assert_eq!(
            pick_note(&MediaPick::Players {
                generation: 0,
                result: Ok(Vec::new())
            }),
            None
        );
        assert_eq!(
            pick_note(&MediaPick::Playlists {
                listed_for: "spotify".into(),
                generation: 0,
                page: Err("failed".into())
            }),
            None
        );

        let page = thegn_core::media::PlaylistPage {
            items: vec![thegn_core::media::Playlist {
                id: "playlist-id".into(),
                name: "Favorites".into(),
            }],
            total: 2,
        };
        assert_eq!(
            pick_note(&MediaPick::Playlists {
                listed_for: "spotify".into(),
                generation: 0,
                page: Ok(page)
            })
            .as_deref(),
            Some("Media: 1 more playlist not shown")
        );
    }

    #[test]
    fn player_picker_shows_the_cap_and_notes_overflow() {
        let names = (0..thegn_core::media::PLAYER_LIST_LIMIT)
            .map(|index| format!("player-{index}"))
            .collect::<Vec<_>>();
        assert!(matches!(
            pick_note(&MediaPick::Players { generation: 0, result: Ok(names.clone()) }),
            Some(text) if text.contains("more than 64 players")
        ));

        let items = pick_palette(MediaPick::Players {
            generation: 0,
            result: Ok(names),
        })
        .unwrap();
        assert_eq!(items.len(), thegn_core::media::MAX_PLAYERS);
        let expected_last_key =
            format!("media-player:player-{}", thegn_core::media::MAX_PLAYERS - 1);
        assert_eq!(
            items.last().map(|item| item.key.as_str()),
            Some(expected_last_key.as_str())
        );

        let exactly_max = (0..thegn_core::media::MAX_PLAYERS)
            .map(|index| format!("player-{index}"))
            .collect();
        assert_eq!(
            pick_note(&MediaPick::Players {
                generation: 0,
                result: Ok(exactly_max)
            }),
            None
        );
    }

    #[test]
    fn latest_mailbox_keeps_only_the_newest_value() {
        let mailbox = Latest::new();
        let clone = mailbox.clone();
        mailbox.put(1);
        clone.put(2);

        assert_eq!(mailbox.take(), Some(2));
        assert_eq!(clone.take(), None);
    }

    #[test]
    fn capability_gated_operations_follow_player_caps() {
        let gated: [GatedOperation; 10] = [
            (MediaOp::ShuffleToggle, |caps| caps.shuffle = true),
            (MediaOp::LoopCycle, |caps| caps.loop_mode = true),
            (MediaOp::VolumeUp, |caps| caps.volume = true),
            (MediaOp::VolumeDown, |caps| caps.volume = true),
            (MediaOp::SeekForward, |caps| caps.seek = true),
            (MediaOp::SeekBack, |caps| caps.seek = true),
            (
                MediaOp::PlayQueueItem(QueueItemLease {
                    id: "queue-id".into(),
                    player: "player".into(),
                    generation: 0,
                }),
                |caps| caps.queue = true,
            ),
            (MediaOp::ChapterNext, |caps| caps.chapters = true),
            (MediaOp::ChapterPrev, |caps| caps.chapters = true),
            (MediaOp::FullscreenToggle, |caps| caps.fullscreen = true),
        ];
        let seekable = MediaState {
            can_seek: true,
            ..MediaState::default()
        };
        for (op, enable) in gated {
            assert!(
                !op_supported(&op, &MediaCaps::default(), Some(&seekable)),
                "{op:?}"
            );
            let mut caps = MediaCaps::default();
            enable(&mut caps);
            assert!(op_supported(&op, &caps, Some(&seekable)), "{op:?}");
        }
        let seek_caps = MediaCaps {
            seek: true,
            ..MediaCaps::default()
        };
        assert!(!op_supported(
            &MediaOp::SeekForward,
            &seek_caps,
            Some(&MediaState::default())
        ));
        assert!(op_supported(
            &MediaOp::PlayPause,
            &MediaCaps::default(),
            Some(&MediaState::default())
        ));
        assert!(!op_supported(
            &MediaOp::PlayPause,
            &MediaCaps::default(),
            None
        ));
        assert!(!op_supported(
            &MediaOp::Next,
            &MediaCaps::default(),
            Some(&MediaState::default())
        ));
        assert!(!op_supported(
            &MediaOp::Previous,
            &MediaCaps::default(),
            Some(&MediaState::default())
        ));
        assert!(op_supported(
            &MediaOp::Next,
            &MediaCaps::default(),
            Some(&MediaState {
                can_go_next: true,
                ..MediaState::default()
            })
        ));
    }

    #[test]
    fn stale_picker_results_are_not_current_after_generation_change() {
        let pick = MediaPick::Players {
            generation: 3,
            result: Ok(vec!["old-player".into()]),
        };
        assert!(media_pick_is_current(&pick, 3));
        assert!(!media_pick_is_current(&pick, 4));
    }

    #[test]
    fn unsupported_outcome_has_distinct_user_text() {
        assert!(!MediaOpOutcome::Unsupported.status_text().is_empty());
        assert_ne!(
            MediaOpOutcome::Unsupported.status_text(),
            MediaOpOutcome::Refused("shuffle").status_text()
        );
    }

    #[test]
    fn failed_post_operation_read_produces_no_delivery() {
        assert!(delivery_from_read(3, Err(())).is_none());
        assert_eq!(
            delivery_from_read(3, Ok(None)).unwrap().snapshot,
            None,
            "a successful empty read remains an authoritative clear"
        );
    }

    #[test]
    fn shuffle_toggle_fails_closed_when_state_is_unknown() {
        assert_eq!(
            shuffle_target(None),
            Err(MediaPreflightError::StateUnknown("shuffle"))
        );
        assert_eq!(
            shuffle_target(Some(&MediaSnapshot {
                state: MediaState::default(),
                caps: Default::default(),
            })),
            Err(MediaPreflightError::StateUnknown("shuffle"))
        );
    }

    #[test]
    fn loop_cycle_fails_closed_when_state_is_unknown() {
        assert_eq!(
            loop_target(None),
            Err(MediaPreflightError::StateUnknown("loop"))
        );
        assert_eq!(
            loop_target(Some(&MediaSnapshot {
                state: MediaState::default(),
                caps: Default::default(),
            })),
            Err(MediaPreflightError::StateUnknown("loop"))
        );
    }

    #[test]
    fn known_toggle_states_produce_their_next_values() {
        let mut state = MediaState {
            shuffle: Some(true),
            loop_mode: Some(LoopMode::Playlist),
            ..MediaState::default()
        };
        let snapshot = MediaSnapshot {
            state: state.clone(),
            caps: Default::default(),
        };
        assert_eq!(shuffle_target(Some(&snapshot)), Ok(false));
        assert_eq!(loop_target(Some(&snapshot)), Ok(LoopMode::Track));

        state.shuffle = Some(false);
        state.loop_mode = Some(LoopMode::None);
        let snapshot = MediaSnapshot {
            state,
            caps: Default::default(),
        };
        assert_eq!(shuffle_target(Some(&snapshot)), Ok(true));
        assert_eq!(loop_target(Some(&snapshot)), Ok(LoopMode::Playlist));
    }

    #[tokio::test]
    async fn transport_operations_run_in_enqueue_order() {
        let tail = Arc::new(Mutex::new(MediaOpChain::default()));
        let pending = Arc::new(AtomicUsize::new(0));
        let records = Arc::new(Mutex::new(Vec::new()));
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();

        let first_records = records.clone();
        assert!(chain_op(&tail, &pending, 8, async move {
            release_rx.await.unwrap();
            first_records.lock().unwrap().push(1);
        }));
        let second_records = records.clone();
        assert!(chain_op(&tail, &pending, 8, async move {
            second_records.lock().unwrap().push(2);
        }));

        release_tx.send(()).unwrap();
        finish_op_chain(&tail).await;
        assert_eq!(*records.lock().unwrap(), vec![1, 2]);
    }

    #[tokio::test]
    async fn transport_operation_queue_rejects_work_over_its_cap() {
        let tail = Arc::new(Mutex::new(MediaOpChain::default()));
        let pending = Arc::new(AtomicUsize::new(0));
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();

        assert!(chain_op(&tail, &pending, 1, async move {
            release_rx.await.unwrap();
        }));
        assert!(!chain_op(&tail, &pending, 1, async {}));
        assert_eq!(pending.load(std::sync::atomic::Ordering::Acquire), 1);

        release_tx.send(()).unwrap();
        finish_op_chain(&tail).await;
        assert_eq!(pending.load(std::sync::atomic::Ordering::Acquire), 0);
    }

    #[test]
    fn stale_generation_is_reported_before_the_effect_can_run() {
        let generation = MediaGeneration::new();
        let captured = generation.current();
        generation.advance();
        let outcome = Mutex::new(None);
        let mut effect_ran = false;
        if generation_is_current(captured, &generation, &outcome) {
            effect_ran = true;
        }
        assert!(!effect_ran);
        assert_eq!(take_outcome(&outcome), Some(MediaOpOutcome::Stale));
    }

    #[test]
    fn refused_preflight_is_available_as_a_user_outcome() {
        let outcome = Mutex::new(None);
        record_refusal(&outcome, "shuffle");
        assert_eq!(
            take_outcome(&outcome),
            Some(MediaOpOutcome::Refused("shuffle"))
        );
    }

    #[test]
    fn queue_lease_check_refuses_a_switched_player_as_stale() {
        let lease = QueueItemLease {
            id: "q1".into(),
            player: "spotify".into(),
            generation: 0,
        };
        let snapshot = MediaSnapshot {
            state: MediaState {
                player: "mpd".into(),
                ..MediaState::default()
            },
            caps: MediaCaps::default(),
        };

        assert_eq!(
            queue_lease_check(&lease, 0, Some(&snapshot)),
            Err(MediaOpOutcome::Stale)
        );
    }

    #[test]
    fn queue_lease_check_refuses_without_a_readable_snapshot() {
        let lease = QueueItemLease {
            id: "q1".into(),
            player: "spotify".into(),
            generation: 0,
        };

        assert_eq!(
            queue_lease_check(&lease, 0, None),
            Err(MediaOpOutcome::Refused("queue"))
        );
        assert!(
            MediaOpOutcome::Refused("queue")
                .status_text()
                .contains("queue")
        );
    }

    #[test]
    fn queue_lease_check_accepts_the_listing_player() {
        let lease = QueueItemLease {
            id: "q1".into(),
            player: "spotify".into(),
            generation: 0,
        };
        let snapshot = MediaSnapshot {
            state: MediaState {
                player: "spotify".into(),
                ..MediaState::default()
            },
            caps: MediaCaps::default(),
        };

        assert_eq!(queue_lease_check(&lease, 0, Some(&snapshot)), Ok(()));
    }

    #[test]
    fn queue_lease_check_refuses_the_same_player_from_an_old_generation() {
        let lease = QueueItemLease {
            id: "q1".into(),
            player: "spotify".into(),
            generation: 4,
        };
        let snapshot = MediaSnapshot {
            state: MediaState {
                player: "spotify".into(),
                ..MediaState::default()
            },
            caps: MediaCaps::default(),
        };

        assert_eq!(
            queue_lease_check(&lease, 5, Some(&snapshot)),
            Err(MediaOpOutcome::Stale)
        );
    }

    #[test]
    fn playlist_lease_check_refuses_a_switched_player_as_stale() {
        let lease = PlaylistLease {
            id: "p1".into(),
            player: "spotify".into(),
            generation: 0,
        };
        let snapshot = MediaSnapshot {
            state: MediaState {
                player: "mpd".into(),
                ..MediaState::default()
            },
            caps: MediaCaps::default(),
        };

        assert_eq!(
            playlist_lease_check(&lease, 0, Some(&snapshot)),
            Err(MediaOpOutcome::Stale)
        );
        assert_eq!(
            MediaOpOutcome::Stale.status_text(),
            "Media operation skipped because the player changed"
        );
    }

    #[test]
    fn playlist_lease_check_refuses_an_unreadable_state() {
        let lease = PlaylistLease {
            id: "p1".into(),
            player: "spotify".into(),
            generation: 0,
        };
        assert_eq!(
            playlist_lease_check(&lease, 0, None),
            Err(MediaOpOutcome::Stale)
        );
    }

    #[test]
    fn playlist_lease_check_accepts_the_listing_player() {
        let lease = PlaylistLease {
            id: "p1".into(),
            player: "spotify".into(),
            generation: 0,
        };
        let snapshot = MediaSnapshot {
            state: MediaState {
                player: "spotify".into(),
                ..MediaState::default()
            },
            caps: MediaCaps::default(),
        };

        assert_eq!(playlist_lease_check(&lease, 0, Some(&snapshot)), Ok(()));
        let no_player_lease = PlaylistLease {
            id: "p1".into(),
            player: String::new(),
            generation: 0,
        };
        assert_eq!(
            playlist_lease_check(&no_player_lease, 0, None),
            Err(MediaOpOutcome::Stale)
        );
    }

    #[test]
    fn playlist_activation_requires_live_snapshot_capability() {
        let lease = PlaylistLease {
            id: "p1".into(),
            player: "spotify".into(),
            generation: 7,
        };
        let snapshot = |playlists| MediaSnapshot {
            state: MediaState {
                player: "spotify".into(),
                ..MediaState::default()
            },
            caps: MediaCaps {
                playlists,
                ..MediaCaps::default()
            },
        };
        assert_eq!(
            playlist_activation_check(&lease, 7, Some(&snapshot(true))),
            Ok(())
        );
        assert_eq!(
            playlist_activation_check(&lease, 7, Some(&snapshot(false))),
            Err(MediaOpOutcome::Unsupported),
        );
    }

    #[test]
    fn playlist_lease_check_refuses_the_same_player_from_an_old_generation() {
        let lease = PlaylistLease {
            id: "p1".into(),
            player: "spotify".into(),
            generation: 4,
        };
        let snapshot = MediaSnapshot {
            state: MediaState {
                player: "spotify".into(),
                ..MediaState::default()
            },
            caps: MediaCaps::default(),
        };

        assert_eq!(
            playlist_lease_check(&lease, 5, Some(&snapshot)),
            Err(MediaOpOutcome::Stale)
        );
    }

    #[tokio::test]
    async fn full_queue_records_busy_outcome() {
        let tail = Arc::new(Mutex::new(MediaOpChain::default()));
        let pending = Arc::new(AtomicUsize::new(0));
        let outcome = Mutex::new(None);
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        assert!(chain_op_with_outcome(
            &tail,
            &pending,
            1,
            &outcome,
            async move {
                release_rx.await.unwrap();
            }
        ));
        assert!(!chain_op_with_outcome(
            &tail,
            &pending,
            1,
            &outcome,
            async {}
        ));
        assert_eq!(take_outcome(&outcome), Some(MediaOpOutcome::Busy));
        release_tx.send(()).unwrap();
        finish_op_chain(&tail).await;
    }

    #[tokio::test(start_paused = true)]
    async fn timed_out_transport_operation_does_not_block_the_queue() {
        let tail = Arc::new(Mutex::new(MediaOpChain::default()));
        let pending = Arc::new(AtomicUsize::new(0));
        let (second_tx, second_rx) = tokio::sync::oneshot::channel();

        assert!(chain_op(&tail, &pending, 8, async {
            std::future::pending::<()>().await;
        }));
        assert!(chain_op(&tail, &pending, 8, async move {
            assert!(second_tx.send(()).is_ok());
        }));

        finish_op_chain(&tail).await;
        second_rx.await.unwrap();
        assert_eq!(pending.load(std::sync::atomic::Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn replacing_a_fetch_slot_aborts_the_previous_task() {
        struct DropFlag(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::Release);
            }
        }

        let slot = Mutex::new(None);
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let task_dropped = dropped.clone();
        let old = tokio::spawn(async move {
            let _guard = DropFlag(task_dropped);
            std::future::pending::<()>().await;
        });
        replace_in_flight(&slot, old);
        tokio::task::yield_now().await;
        replace_in_flight(&slot, tokio::spawn(async {}));
        let current = slot.lock().unwrap().take().unwrap();
        current.await.unwrap();
        assert!(dropped.load(std::sync::atomic::Ordering::Acquire));
    }

    #[tokio::test(start_paused = true)]
    async fn media_fetch_budget_resolves_pending_work_as_timeout() {
        let outcome = within_media_budget(std::future::pending::<()>()).await;
        assert!(outcome.is_none(), "pending provider work must time out");
    }

    #[tokio::test(start_paused = true)]
    async fn op_chain_cancel_stops_a_running_op_before_its_effect() {
        let tail = Arc::new(Mutex::new(MediaOpChain::default()));
        let pending = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let effect_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let task_effect_ran = effect_ran.clone();

        assert!(chain_op(&tail, &pending, 8, async move {
            started_tx.send(()).unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            task_effect_ran.store(true, std::sync::atomic::Ordering::Release);
        }));
        started_rx.await.unwrap();
        cancel_op_chain(&tail);
        tokio::time::advance(std::time::Duration::from_secs(120)).await;
        finish_op_chain(&tail).await;

        assert!(!effect_ran.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(pending.load(std::sync::atomic::Ordering::Acquire), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn op_chain_cancel_cancels_queued_ops_behind_the_running_one() {
        struct DropFlag(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::Release);
            }
        }

        let tail = Arc::new(Mutex::new(MediaOpChain::default()));
        let pending = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let task_dropped = dropped.clone();
        let second_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let task_second_ran = second_ran.clone();

        assert!(chain_op(&tail, &pending, 8, async move {
            let _drop_flag = DropFlag(task_dropped);
            started_tx.send(()).unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        }));
        assert!(chain_op(&tail, &pending, 8, async move {
            task_second_ran.store(true, std::sync::atomic::Ordering::Release);
        }));
        started_rx.await.unwrap();
        cancel_op_chain(&tail);
        {
            let chain = tail.lock().unwrap();
            assert!(
                chain.tail.is_some(),
                "cancellation must replace the chain tail"
            );
            assert!(chain.drain.is_some(), "cancellation must install a joiner");
        }
        let saw_drop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let task_saw_drop = saw_drop.clone();
        let task_dropped = dropped.clone();
        assert!(chain_op(&tail, &pending, 8, async move {
            task_saw_drop.store(
                task_dropped.load(std::sync::atomic::Ordering::Acquire),
                std::sync::atomic::Ordering::Release,
            );
        }));
        tokio::time::advance(std::time::Duration::from_secs(120)).await;
        finish_op_chain(&tail).await;

        assert!(!second_ran.load(std::sync::atomic::Ordering::Acquire));
        assert!(saw_drop.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(pending.load(std::sync::atomic::Ordering::Acquire), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn op_chain_cancel_next_op_waits_for_the_joined_chain() {
        struct DropFlag {
            started: Option<tokio::sync::oneshot::Sender<()>>,
            release: std::sync::mpsc::Receiver<()>,
            dropped: Arc<std::sync::atomic::AtomicBool>,
        }

        impl Drop for DropFlag {
            fn drop(&mut self) {
                if let Some(started) = self.started.take() {
                    started.send(()).unwrap();
                }
                self.release.recv().unwrap();
                self.dropped
                    .store(true, std::sync::atomic::Ordering::Release);
            }
        }

        let tail = Arc::new(Mutex::new(MediaOpChain::default()));
        let pending = Arc::new(AtomicUsize::new(0));
        let (drop_started_tx, drop_started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let task_dropped = dropped.clone();
        assert!(chain_op(&tail, &pending, 8, async move {
            let _drop_flag = DropFlag {
                started: Some(drop_started_tx),
                release: release_rx,
                dropped: task_dropped,
            };
            started_tx.send(()).unwrap();
            std::future::pending::<()>().await;
        }));
        started_rx.await.unwrap();
        assert!(chain_op(&tail, &pending, 8, async {}));

        cancel_op_chain(&tail);
        {
            let chain = tail.lock().unwrap();
            assert!(
                chain.tail.is_some(),
                "cancellation must replace the chain tail"
            );
            assert!(chain.drain.is_some(), "cancellation must install a joiner");
        }
        drop_started_rx.await.unwrap();

        let saw_drop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let task_saw_drop = saw_drop.clone();
        let task_dropped = dropped.clone();
        let (next_started_tx, mut next_started_rx) = tokio::sync::oneshot::channel();
        assert!(chain_op(&tail, &pending, 8, async move {
            task_saw_drop.store(
                task_dropped.load(std::sync::atomic::Ordering::Acquire),
                std::sync::atomic::Ordering::Release,
            );
            next_started_tx.send(()).unwrap();
        }));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(500), &mut next_started_rx,)
                .await
                .is_err(),
            "the next generation must wait while the old operation is still dropping"
        );
        release_tx.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), &mut next_started_rx)
            .await
            .unwrap()
            .unwrap();
        finish_op_chain(&tail).await;

        assert!(saw_drop.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(pending.load(std::sync::atomic::Ordering::Acquire), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn op_chain_cancel_on_an_empty_chain_is_a_no_op() {
        let tail = Arc::new(Mutex::new(MediaOpChain::default()));
        let pending = Arc::new(AtomicUsize::new(0));
        cancel_op_chain(&tail);
        {
            let chain = tail.lock().unwrap();
            assert!(chain.handles.is_empty());
            assert!(chain.tail.is_none());
            assert!(chain.drain.is_none());
        }

        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let task_ran = ran.clone();
        assert!(chain_op(&tail, &pending, 8, async move {
            task_ran.store(true, std::sync::atomic::Ordering::Release);
        }));
        finish_op_chain(&tail).await;

        assert!(ran.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(pending.load(std::sync::atomic::Ordering::Acquire), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn transport_preflight_read_failure_refuses_without_an_effect() {
        let (client, effects) = scripted_client(
            Script::Fail,
            Script::Answer(Some(playing_state())),
            std::time::Duration::ZERO,
        );
        let outcome = Mutex::new(None);
        let read = run_transport_op(
            &client,
            &thegn_core::config::MediaConfig::default(),
            &MediaOp::PlayPause,
            0,
            &|| true,
            &outcome,
        )
        .await;

        assert!(
            read.is_none(),
            "failed preflight must stop before a post-read"
        );
        assert_eq!(effects.load(std::sync::atomic::Ordering::Acquire), 0);
        assert_eq!(
            take_outcome(&outcome),
            Some(MediaOpOutcome::Refused("state"))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn transport_preflight_read_that_never_answers_times_out_within_the_read_budget() {
        let (client, effects) = scripted_client(
            Script::Hang,
            Script::Answer(Some(playing_state())),
            std::time::Duration::ZERO,
        );
        let outcome = Mutex::new(None);
        let started = tokio::time::Instant::now();
        let read = run_transport_op(
            &client,
            &thegn_core::config::MediaConfig::default(),
            &MediaOp::PlayPause,
            0,
            &|| true,
            &outcome,
        )
        .await;
        let elapsed = started.elapsed();

        assert!(
            read.is_none(),
            "timed-out preflight must stop before the effect"
        );
        assert_eq!(effects.load(std::sync::atomic::Ordering::Acquire), 0);
        assert_eq!(take_outcome(&outcome), Some(MediaOpOutcome::TimedOut));
        assert!(
            elapsed >= MEDIA_READ_BUDGET && elapsed < MEDIA_OP_BUDGET,
            "preflight timeout elapsed {elapsed:?}, expected within the read budget and below the operation budget"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn transport_post_read_that_never_answers_keeps_the_effect_outcome() {
        let (client, effects) = scripted_client(
            Script::Answer(Some(playing_state())),
            Script::Hang,
            std::time::Duration::ZERO,
        );
        let outcome = Mutex::new(None);
        let read = run_transport_op(
            &client,
            &thegn_core::config::MediaConfig::default(),
            &MediaOp::PlayPause,
            0,
            &|| true,
            &outcome,
        )
        .await;

        assert_eq!(effects.load(std::sync::atomic::Ordering::Acquire), 1);
        assert_eq!(take_outcome(&outcome), None);
        assert!(matches!(read, Some(Err(ReadFailure::TimedOut))));
    }

    #[tokio::test(start_paused = true)]
    async fn transport_chain_budget_covers_both_reads_and_the_effect() {
        let just_under_budget = MEDIA_READ_BUDGET - std::time::Duration::from_millis(10);
        let effect_delay = MEDIA_OP_BUDGET - std::time::Duration::from_millis(10);
        let state = Some(playing_state());
        let (client, effects) = scripted_client(
            Script::Slow(just_under_budget, state.clone()),
            Script::Slow(just_under_budget, state),
            effect_delay,
        );
        let cfg = thegn_core::config::MediaConfig::default();
        let tail = Arc::new(Mutex::new(MediaOpChain::default()));
        let pending = Arc::new(AtomicUsize::new(0));
        let outcome = Arc::new(Mutex::new(None));
        let task_outcome = outcome.clone();
        let post_read_completed = Arc::new(AtomicBool::new(false));
        let task_post_read_completed = post_read_completed.clone();
        assert!(chain_op_inner(
            &tail,
            &pending,
            8,
            MEDIA_TRANSPORT_BUDGET,
            None,
            Some(&outcome),
            async move {
                let read = run_transport_op(
                    &client,
                    &cfg,
                    &MediaOp::PlayPause,
                    0,
                    &|| true,
                    &task_outcome,
                )
                .await;
                if matches!(read, Some(Ok(Some(_)))) {
                    task_post_read_completed.store(true, std::sync::atomic::Ordering::Release);
                }
            }
        ));
        finish_op_chain(&tail).await;

        assert_eq!(effects.load(std::sync::atomic::Ordering::Acquire), 1);
        assert!(
            post_read_completed.load(std::sync::atomic::Ordering::Acquire),
            "the chained transport operation must complete its successful post-read"
        );
        assert_eq!(take_outcome(&outcome), None);
    }

    #[tokio::test(start_paused = true)]
    async fn transport_success_delivers_the_post_operation_read() {
        let (client, effects) = scripted_client(
            Script::Answer(Some(playing_state())),
            Script::Answer(Some(playing_state())),
            std::time::Duration::ZERO,
        );
        let outcome = Mutex::new(None);
        let read = run_transport_op(
            &client,
            &thegn_core::config::MediaConfig::default(),
            &MediaOp::PlayPause,
            0,
            &|| true,
            &outcome,
        )
        .await;

        assert_eq!(effects.load(std::sync::atomic::Ordering::Acquire), 1);
        assert_eq!(take_outcome(&outcome), None);
        assert!(matches!(read, Some(Ok(Some(_)))));
    }

    #[test]
    fn refused_state_outcome_has_distinct_user_text() {
        let state = MediaOpOutcome::Refused("state").status_text();
        assert_ne!(state, MediaOpOutcome::Refused("other").status_text());
        assert_ne!(state, MediaOpOutcome::TimedOut.status_text());
        assert_eq!(state, "Media operation needs the player's current state");
    }

    #[test]
    fn media_op_budget_is_the_backend_budget() {
        assert_eq!(super::MEDIA_OP_BUDGET, thegn_media::MEDIA_OP_BUDGET);
    }
}
