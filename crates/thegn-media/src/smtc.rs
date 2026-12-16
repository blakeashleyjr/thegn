//! Windows backend over the System Media Transport Controls (SMTC) session
//! manager (`windows::Media::Control`). Implements [`MediaBackend`] against
//! whatever app currently owns the system media session (Spotify, browsers,
//! Groove, …).
//! A null current session is a healthy empty result; any other lookup failure
//! is a typed backend error.
//!
//! Push mode: a [`SmtcWatch`] subscribes to the session
//! manager's `CurrentSessionChanged` and the current session's
//! `PlaybackInfoChanged`/`MediaPropertiesChanged`, and rebinds to the new session
//! whenever the active app changes — so the badge updates event-driven (the
//! ~0%-idle contract) instead of polling.
//! Rebinds are generation-fenced outside the bind lock and run on the owned
//! worker after a callback posts a coalesced wakeup.
//!
//! WinRT calls run on the single `thegn-smtc` worker with a bounded queue and a
//! per-op deadline (`MEDIA_OP_BUDGET`), and return plain owned data
//! (`String`/`bool`/`MediaState`), so no COM object crosses an `.await`. A timed
//! out call keeps the worker busy until the OS returns, so later calls are
//! refused rather than stacking threads. The pure enum/tick decoding lives in
//! `crate::smtc_decode` (Linux-testable).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use windows::Foundation::TypedEventHandler;
use windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager as Manager;
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session,
    GlobalSystemMediaTransportControlsSessionManager,
};
use windows::Media::MediaPlaybackAutoRepeatMode;

use crate::MediaWatch;

use crate::model::{LoopMode, MediaState};
use crate::smtc_decode::{
    BindState, ControlFlags, SessionAction, accepted, base_caps, decode_metadata, lock_unpoisoned,
    loop_from_repeat, loop_to_repeat, manager_unavailable, notify_session_change, notify_wake,
    pending_generation, playback_state_from_status, register_pair, relative_seek_target,
    require_action, session_caps, session_lookup_error, snapshot_caps, ticks_from_duration,
    timeline,
};
use crate::{MediaBackend, MediaCaps, MediaError, MediaSnapshot};

/// Mirrors the host's MAX_PENDING_MEDIA_OPS (crates/thegn-host/src/media_ctl.rs); the primary may retune.
const SMTC_QUEUE_CAPACITY: usize = 8;
const SMTC_OP_DEADLINE: std::time::Duration = crate::MEDIA_OP_BUDGET;
// Failed thread creation is transient, so only a successfully-created worker
// is cached. Serialize initialization to ensure concurrent first operations
// never create more than one worker thread.
static WORKER: std::sync::OnceLock<crate::smtc_worker::OpWorker> = std::sync::OnceLock::new();
static WORKER_INIT: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn worker() -> Result<&'static crate::smtc_worker::OpWorker, MediaError> {
    if let Some(worker) = WORKER.get() {
        return Ok(worker);
    }

    let _initializing = WORKER_INIT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(worker) = WORKER.get() {
        return Ok(worker);
    }

    let worker = crate::smtc_worker::spawn("thegn-smtc", SMTC_QUEUE_CAPACITY)?;
    match WORKER.set(worker) {
        Ok(()) => WORKER
            .get()
            .ok_or_else(|| MediaError::Backend("thegn-smtc worker initialization failed".into())),
        Err(worker) => {
            drop(worker);
            WORKER.get().ok_or_else(|| {
                MediaError::Backend("thegn-smtc worker initialization failed".into())
            })
        }
    }
}

/// Stateless SMTC controller — the session manager is opened fresh per call
/// (cheap, and avoids holding a COM object across `.await`).
pub struct Smtc;

impl Smtc {
    /// Create the backend without probing the manager. Manager failures must be
    /// returned by snapshot/control operations instead of being collapsed into
    /// an absent backend during resolution.
    pub async fn connect() -> Option<Self> {
        Some(Smtc)
    }

    /// Subscribe to SMTC session/playback events for push updates. Rebinds to the
    /// new current session on `CurrentSessionChanged`, so it never freezes when
    /// the active app changes.
    pub async fn watch(&self) -> Result<SmtcWatch, MediaError> {
        let (tx, rx) = tokio::sync::mpsc::channel::<()>(1);
        let sub = run_blocking(move || subscribe(tx)).await?;
        let failed = sub.failed.clone();
        Ok(SmtcWatch {
            _sub: sub,
            rx,
            failed,
            seen_session_generation: 0,
        })
    }

    /// The current session's source app id (SMTC's notion of "player").
    pub async fn list_players(&self) -> Result<Vec<String>, MediaError> {
        run_blocking(|| {
            let mgr = manager().map_err(|error| manager_unavailable(&error.to_string()))?;
            let Some(session) = current_session_opt(&mgr)? else {
                return Ok(Vec::new());
            };
            let id = session.SourceAppUserModelId().map_err(win_err)?.to_string();
            Ok(if id.is_empty() { Vec::new() } else { vec![id] })
        })
        .await
    }
}

impl MediaBackend for Smtc {
    fn snapshot(&self) -> BoxFuture<'_, Result<Option<MediaState>, MediaError>> {
        Box::pin(async move {
            self.snapshot_with_caps()
                .await
                .map(|snapshot| snapshot.map(|snapshot| snapshot.state))
        })
    }

    fn snapshot_with_caps(&self) -> BoxFuture<'_, Result<Option<MediaSnapshot>, MediaError>> {
        Box::pin(async move { run_blocking(snapshot_with_caps_blocking).await })
    }

    fn play_pause(&self) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            run_blocking(|| {
                let session = current_session()?;
                require_session_action(&session, SessionAction::PlayPause)?;
                let was_accepted = session
                    .TryTogglePlayPauseAsync()
                    .and_then(|op| op.join())
                    .map_err(win_err)?;
                accepted("play/pause", was_accepted)?;
                Ok(())
            })
            .await
        })
    }
    fn next(&self) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            run_blocking(|| {
                let session = current_session()?;
                require_session_action(&session, SessionAction::Next)?;
                let was_accepted = session
                    .TrySkipNextAsync()
                    .and_then(|op| op.join())
                    .map_err(win_err)?;
                accepted("next", was_accepted)?;
                Ok(())
            })
            .await
        })
    }
    fn previous(&self) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            run_blocking(|| {
                let session = current_session()?;
                require_session_action(&session, SessionAction::Previous)?;
                let was_accepted = session
                    .TrySkipPreviousAsync()
                    .and_then(|op| op.join())
                    .map_err(win_err)?;
                accepted("previous", was_accepted)?;
                Ok(())
            })
            .await
        })
    }
    fn set_shuffle(&self, on: bool) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            run_blocking(move || {
                let session = current_session()?;
                require_session_action(&session, SessionAction::Shuffle)?;
                let was_accepted = session
                    .TryChangeShuffleActiveAsync(on)
                    .and_then(|op| op.join())
                    .map_err(win_err)?;
                accepted("shuffle", was_accepted)?;
                Ok(())
            })
            .await
        })
    }
    fn set_loop(&self, mode: LoopMode) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            run_blocking(move || {
                let session = current_session()?;
                require_session_action(&session, SessionAction::Repeat)?;
                let was_accepted = session
                    .TryChangeAutoRepeatModeAsync(MediaPlaybackAutoRepeatMode(loop_to_repeat(mode)))
                    .and_then(|op| op.join())
                    .map_err(win_err)?;
                accepted("repeat", was_accepted)?;
                Ok(())
            })
            .await
        })
    }
    fn volume_step(&self, _delta: f64) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            Err(MediaError::Unsupported(
                "SMTC does not expose volume control".into(),
            ))
        })
    }

    fn playlists(&self) -> BoxFuture<'_, Result<Vec<crate::model::Playlist>, MediaError>> {
        Box::pin(async move {
            Err(MediaError::Unsupported(
                "SMTC does not expose playlists".into(),
            ))
        })
    }
    fn activate_playlist<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, Result<(), MediaError>> {
        Box::pin(async move {
            Err(MediaError::Unsupported(
                "SMTC does not expose playlist activation".into(),
            ))
        })
    }

    fn seek(
        &self,
        offset: std::time::Duration,
        forward: bool,
    ) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            run_blocking(move || {
                let session = current_session()?;
                require_session_action(&session, SessionAction::Seek)?;
                let timeline = session.GetTimelineProperties().map_err(win_err)?;
                let cur = timeline.Position().map_err(win_err)?.Duration;
                let end = timeline.EndTime().ok().map(|ts| ts.Duration);
                let delta = ticks_from_duration(offset).ok_or_else(|| {
                    MediaError::Backend("relative seek delta exceeds the WinRT tick range".into())
                })?;
                let target =
                    relative_seek_target(Some(cur), end, delta, forward).ok_or_else(|| {
                        MediaError::Backend("relative seek timeline is invalid or overflows".into())
                    })?;
                let was_accepted = session
                    .TryChangePlaybackPositionAsync(target)
                    .and_then(|op| op.join())
                    .map_err(win_err)?;
                accepted("seek", was_accepted)?;
                Ok(())
            })
            .await
        })
    }
    fn set_position<'a>(
        &'a self,
        pos: std::time::Duration,
        _track_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), MediaError>> {
        Box::pin(async move {
            run_blocking(move || {
                let pos = ticks_from_duration(pos).ok_or_else(|| {
                    MediaError::Backend("seek position exceeds the WinRT tick range".into())
                })?;
                let session = current_session()?;
                require_session_action(&session, SessionAction::Seek)?;
                let was_accepted = session
                    .TryChangePlaybackPositionAsync(pos)
                    .and_then(|op| op.join())
                    .map_err(win_err)?;
                accepted("set position", was_accepted)?;
                Ok(())
            })
            .await
        })
    }

    fn players(&self) -> BoxFuture<'_, Result<Vec<String>, MediaError>> {
        Box::pin(async move { self.list_players().await })
    }

    /// The SMTC session-event push watcher.
    fn watch(&self) -> BoxFuture<'_, Result<Option<Box<dyn MediaWatch + Send>>, MediaError>> {
        Box::pin(async move {
            Smtc::watch(self)
                .await
                .map(|w| Some(Box::new(w) as Box<dyn MediaWatch + Send>))
        })
    }

    /// Static pre-snapshot capabilities are conservative. The snapshot adds
    /// controls read from its exact current session; signals are not advertised
    /// here because this synchronous method cannot prove subscriptions are live.
    fn caps(&self) -> MediaCaps {
        base_caps()
    }
}

// === push watcher ==========================================================

/// The per-session event bindings, swapped out whenever the current session
/// changes. Tokens are removed on drop / rebind.
struct SessionBind {
    session: Session,
    info_token: i64,
    props_token: i64,
}

/// Remove both event handlers. Attempt both removals even if the first fails.
fn detach(binding: SessionBind) -> Result<(), String> {
    let mut failures = Vec::new();
    if let Err(error) = binding
        .session
        .RemovePlaybackInfoChanged(binding.info_token)
    {
        failures.push(format!("playback-info handler: {error}"));
    }
    if let Err(error) = binding
        .session
        .RemoveMediaPropertiesChanged(binding.props_token)
    {
        failures.push(format!("media-properties handler: {error}"));
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}

/// Live SMTC subscription — kept alive by [`SmtcWatch`]; drop detaches handlers.
struct Subscription {
    manager: Arc<Manager>,
    session_changed_token: Option<i64>,
    bind: Arc<Mutex<BindState<SessionBind>>>,
    failed: Arc<AtomicBool>,
    tx: tokio::sync::mpsc::Sender<()>,
    session_generation: Arc<AtomicU64>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if let Some(t) = self.session_changed_token.take() {
            if let Err(error) = self.manager.RemoveCurrentSessionChanged(t) {
                tracing::warn!(target: "thegn::media", %error, "smtc manager handler removal failed");
            }
        }
        let old = lock_unpoisoned(&self.bind).close();
        if let Some(old) = old
            && let Err(error) = detach(old)
        {
            tracing::warn!(target: "thegn::media", error = %error, "smtc handler removal failed");
        }
    }
}

/// (Re)bind `PlaybackInfoChanged` + `MediaPropertiesChanged` on the manager's
/// current session, replacing any prior bindings. Each fires `tx`.
fn rebind(
    manager: &Manager,
    bind: &Arc<Mutex<BindState<SessionBind>>>,
    tx: &tokio::sync::mpsc::Sender<()>,
    notified_generation: u64,
) -> Result<(), MediaError> {
    let Some(old) = lock_unpoisoned(bind).begin(notified_generation) else {
        return Ok(());
    };
    if let Some(old) = old
        && let Err(error) = detach(old)
    {
        tracing::warn!(target: "thegn::media", error = %error, "smtc handler removal failed");
    }
    let Some(session) = current_session_opt(manager)? else {
        return Ok(());
    };
    let tx_info = tx.clone();
    let tx_props = tx.clone();
    let (info_token, props_token) = register_pair(
        || {
            session
                .PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| {
                    notify_wake(&tx_info);
                    Ok(())
                }))
                .map_err(|error| error.to_string())
        },
        || {
            session
                .MediaPropertiesChanged(&TypedEventHandler::new(move |_, _| {
                    notify_wake(&tx_props);
                    Ok(())
                }))
                .map_err(|error| error.to_string())
        },
        |token| {
            session
                .RemovePlaybackInfoChanged(token)
                .map_err(|error| error.to_string())
        },
    )?;
    let new = SessionBind {
        session,
        info_token,
        props_token,
    };
    let installed = lock_unpoisoned(bind).install(notified_generation, new);
    if let Err(stale) = installed
        && let Err(error) = detach(stale)
    {
        tracing::warn!(target: "thegn::media", error = %error, "stale smtc handler removal failed");
    }
    Ok(())
}

/// Register the manager callback before reading the current session, closing
/// the lookup/subscription race. `changed()` reconciles the generation after
/// setup, including notifications delivered while this function was running.
fn subscribe(tx: tokio::sync::mpsc::Sender<()>) -> Result<Subscription, MediaError> {
    let manager = manager().map_err(|error| manager_unavailable(&error.to_string()))?;
    let bind = Arc::new(Mutex::new(BindState::<SessionBind>::default()));
    let failed = Arc::new(AtomicBool::new(false));
    let session_generation = Arc::new(AtomicU64::new(0));

    let generation_for_handler = Arc::clone(&session_generation);
    let tx_for_handler = tx.clone();
    let handler = TypedEventHandler::new(move |_, _| {
        notify_session_change(&generation_for_handler, &tx_for_handler);
        Ok(())
    });
    let session_changed_token = crate::smtc_decode::register_before_initialize(
        || manager.CurrentSessionChanged(&handler),
        || {
            rebind(
                &manager,
                &bind,
                &tx,
                session_generation.load(Ordering::Acquire),
            )
        },
        |token| manager.RemoveCurrentSessionChanged(token),
        || {
            let old = lock_unpoisoned(&bind).close();
            if let Some(old) = old
                && let Err(removal_error) = detach(old)
            {
                tracing::warn!(
                    target: "thegn::media",
                    error = %removal_error,
                    "smtc handler removal failed"
                );
            }
        },
    )?;

    let generation = session_generation.load(Ordering::Acquire);
    if let Err(error) = rebind(&manager, &bind, &tx, generation) {
        if let Err(removal_error) = manager.RemoveCurrentSessionChanged(session_changed_token) {
            tracing::warn!(target: "thegn::media", error = %removal_error, "smtc manager handler rollback failed");
        }
        return Err(error);
    }
    // Ensure the first poll reconciles any change racing the initial bind.
    if session_generation.load(Ordering::Acquire) != generation {
        notify_wake(&tx);
    }

    Ok(Subscription {
        manager: Arc::new(manager),
        session_changed_token: Some(session_changed_token),
        bind,
        failed,
        tx,
        session_generation,
    })
}

/// A push watcher over SMTC session events. Each `changed()` resolves when the
/// playback info, media properties, or current session change.
pub struct SmtcWatch {
    _sub: Subscription,
    rx: tokio::sync::mpsc::Receiver<()>,
    failed: Arc<AtomicBool>,
    seen_session_generation: u64,
}

impl MediaWatch for SmtcWatch {
    fn changed(
        &mut self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        Box::pin(async move {
            loop {
                if self.failed.load(Ordering::Acquire) {
                    return false;
                }
                let latest_generation = self._sub.session_generation.load(Ordering::Acquire);
                if let Some(generation) =
                    pending_generation(latest_generation, self.seen_session_generation)
                {
                    let manager = Arc::clone(&self._sub.manager);
                    let bind = Arc::clone(&self._sub.bind);
                    let tx = self._sub.tx.clone();
                    if let Err(error) =
                        run_blocking(move || rebind(&manager, &bind, &tx, generation)).await
                    {
                        tracing::warn!(target: "thegn::media", %error, "smtc session rebind failed; ending watcher");
                        self.failed.store(true, Ordering::Release);
                        return false;
                    }
                    // A newer callback may have arrived during registration. Do
                    // not acknowledge it; loop immediately while the wake remains
                    // level-triggered in the generation counter.
                    if self._sub.session_generation.load(Ordering::Acquire) == generation {
                        self.seen_session_generation = generation;
                        return !self.failed.load(Ordering::Acquire);
                    }
                    continue;
                }
                if self.rx.recv().await.is_none() {
                    return false;
                }
            }
        })
    }
}

// === blocking COM helpers ==================================================

fn manager() -> windows::core::Result<GlobalSystemMediaTransportControlsSessionManager> {
    Manager::RequestAsync()?.join()
}

fn current_session() -> Result<Session, MediaError> {
    let mgr = manager().map_err(|error| manager_unavailable(&error.to_string()))?;
    current_session_opt(&mgr)?.ok_or(MediaError::NoPlayer)
}

fn current_session_opt(mgr: &Manager) -> Result<Option<Session>, MediaError> {
    match mgr.GetCurrentSession() {
        Ok(session) => Ok(Some(session)),
        Err(error) => match session_lookup_error(error.code().0, &error.to_string()) {
            None => Ok(None),
            Some(error) => Err(error),
        },
    }
}

fn win_err(e: windows::core::Error) -> MediaError {
    MediaError::Backend(e.to_string())
}

/// Fold the current SMTC session and its live capabilities into a snapshot.
/// `Ok(None)` when no app owns the media session.
fn snapshot_with_caps_blocking() -> Result<Option<MediaSnapshot>, MediaError> {
    let mgr = manager().map_err(|error| manager_unavailable(&error.to_string()))?;
    let Some(session) = current_session_opt(&mgr)? else {
        return Ok(None);
    };

    let info = session.GetPlaybackInfo().map_err(win_err)?;
    let state = playback_state_from_status(info.PlaybackStatus().map_err(win_err)?.0);
    let shuffle = info.IsShuffleActive().ok().and_then(|r| r.Value().ok());
    let loop_mode = info
        .AutoRepeatMode()
        .ok()
        .and_then(|r| r.Value().ok())
        .map(|m| loop_from_repeat(m.0));
    let flags = info.Controls().ok().map(|c| ControlFlags {
        play: c.IsPlayEnabled().ok(),
        pause: c.IsPauseEnabled().ok(),
        next: c.IsNextEnabled().ok(), // best-effort: optional read; absence is a normal condition
        previous: c.IsPreviousEnabled().ok(), // best-effort: optional read; absence is a normal condition
        position: c.IsPlaybackPositionEnabled().ok(), // best-effort: optional read; absence is a normal condition
        shuffle: c.IsShuffleEnabled().ok(), // best-effort: optional read; absence is a normal condition
        repeat: c.IsRepeatEnabled().ok(), // best-effort: optional read; absence is a normal condition
    });
    let caps = session_caps(flags);

    let props = session
        .TryGetMediaPropertiesAsync()
        .and_then(|op| op.join())
        .map_err(win_err)?;
    let title = props.Title().map(|h| h.to_string()).unwrap_or_default();
    let artist = props.Artist().map(|h| h.to_string()).unwrap_or_default();
    let album = props
        .AlbumTitle()
        .map(|h| h.to_string())
        .unwrap_or_default();

    let (position, length) = session
        .GetTimelineProperties()
        .ok() // best-effort: optional read; absence is a normal condition
        .map(|t| {
            timeline(
                t.Position().ok().map(|ts| ts.Duration),
                t.EndTime().ok().map(|ts| ts.Duration),
            )
        })
        .unwrap_or((None, None));

    let player = session
        .SourceAppUserModelId()
        .map(|h| h.to_string())
        .unwrap_or_default();

    // SMTC's PlaybackType is kept as a raw discriminant until the pure decoder
    // has clipped the provider-supplied player name.
    let playback_type = props
        .PlaybackType()
        .ok()
        .and_then(|r| r.Value().ok())
        .map(|t| t.0);

    let state = decode_metadata(
        &player,
        &title,
        &artist,
        &album,
        state,
        position,
        length,
        shuffle,
        loop_mode,
        caps,
        playback_type,
    );

    Ok(Some(MediaSnapshot {
        state,
        caps: snapshot_caps(MediaBackend::caps(&Smtc), caps),
    }))
}

/// Check an operation against controls read from the same session object that
/// will receive the mutation. A fresh session lookup per operation prevents a
/// stale snapshot from authorizing a command after an owner switch.
fn require_session_action(session: &Session, action: SessionAction) -> Result<(), MediaError> {
    let info = session.GetPlaybackInfo().map_err(win_err)?;
    let status = if action == SessionAction::PlayPause {
        Some(info.PlaybackStatus().map_err(win_err)?.0)
    } else {
        None
    };
    let controls = info.Controls().map_err(win_err)?;
    let mut flags = ControlFlags::default();
    match action {
        SessionAction::PlayPause => {
            if status == Some(4) {
                flags.pause = Some(controls.IsPauseEnabled().map_err(win_err)?);
            } else if matches!(status, Some(3 | 5)) {
                flags.play = Some(controls.IsPlayEnabled().map_err(win_err)?);
            }
        }
        SessionAction::Next => flags.next = Some(controls.IsNextEnabled().map_err(win_err)?),
        SessionAction::Previous => {
            flags.previous = Some(controls.IsPreviousEnabled().map_err(win_err)?)
        }
        SessionAction::Seek => {
            flags.position = Some(controls.IsPlaybackPositionEnabled().map_err(win_err)?)
        }
        SessionAction::Shuffle => {
            flags.shuffle = Some(controls.IsShuffleEnabled().map_err(win_err)?)
        }
        SessionAction::Repeat => flags.repeat = Some(controls.IsRepeatEnabled().map_err(win_err)?),
    }
    require_action(Some(flags), status, action)
}

/// Run COM work on the single owned SMTC worker.
async fn run_blocking<T, F>(f: F) -> Result<T, MediaError>
where
    F: FnOnce() -> Result<T, MediaError> + Send + 'static,
    T: Send + 'static,
{
    worker()?.run(SMTC_OP_DEADLINE, f).await
}
