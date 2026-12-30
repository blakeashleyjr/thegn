//! The winit shell, shared by the desktop and the browser.
//!
//! Loop discipline (see `gui/README.md`): `ControlFlow::Wait`; the wake
//! sources are window events and one coalesced `EventLoopProxy` user event
//! (the `thegn_ui_core::Waker` the network driver pulses). Every event goes
//! through `App::update`; the damage it records moves into the `LoopCore`,
//! which asks the pacer whether to redraw now, at a deadline (coalescing
//! output) or not at all. Idle presents nothing and schedules nothing.
//!
//! Platform differences are confined to GPU setup (blocking on the desktop,
//! a spawned future in the browser) and to how the network driver runs (a
//! thread with a tokio runtime, or the browser's event loop).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use thegn_gfx::pacing::Instant;
use thegn_gfx::{
    AcquireFailure, CosmicText, FramePacer, FrameRecorder, FrameWork, GlyphAtlas, Gpu, GpuOptions,
    LatencyMode, RenderTarget, Renderer, Scene, SoftwarePolicy, SurfaceTarget, Visibility, wgpu,
};
use thegn_ui_core::{PaneId, Waker};
use winit::application::ApplicationHandler;
use winit::event::{MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
#[cfg(target_arch = "wasm32")]
use winit::platform::web::WindowExtWebSys;
use winit::window::{Window, WindowId};

use crate::app::input::ImeTarget;
use crate::app::{App, Effect, UiEvent};
use crate::keys;
use crate::loop_core::{FrameClock, LoopCore, Painter, PresentFailure, PresentOutcome};
use crate::net::{NetDriver, NetEvent, NetSink, RecordingDriver};
use crate::theme::Theme;
use crate::view::{StatusFacts, View};

mod clipboard;
mod config;
#[cfg(not(target_arch = "wasm32"))]
mod files;
mod outbound;
mod power;
// Streams the desktop asciicast to disk: file I/O belongs to the shell.
#[cfg(not(target_arch = "wasm32"))]
mod recorder;
mod window;

use clipboard::{Begin, ClipboardGate};
pub use config::{ClientConfig, ConfigSetting};
#[cfg(not(target_arch = "wasm32"))]
pub use window::WindowGeometryStore;
pub use window::{APP_ID, WindowGeometry};

/// A daemon reached over the network (`--connect`).
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Default)]
pub struct RemoteTarget {
    /// Its origin (`http://host:port`).
    pub origin: String,
    /// The bearer token (never printed).
    pub token: String,
    /// The user opted into plaintext to a non-loopback address.
    pub allow_plaintext_remote: bool,
}

#[cfg(not(target_arch = "wasm32"))]
impl std::fmt::Debug for RemoteTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteTarget")
            .field("origin", &self.origin)
            .field("token", &"[REDACTED]")
            .field("allow_plaintext_remote", &self.allow_plaintext_remote)
            .finish()
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl RemoteTarget {
    /// The `--connect` target of `args`, if any, with the plaintext policy and
    /// the token settled. `allow_plaintext_env` and `token_env` are what the
    /// environment says about each.
    pub fn from_args(
        args: &crate::cli::Args,
        allow_plaintext_env: bool,
        token_env: Option<&str>,
    ) -> Result<Option<Self>, String> {
        let Some(origin) = args.connect.as_deref().filter(|_| !args.demo) else {
            return Ok(None);
        };
        let allow_plaintext_remote = args.allow_plaintext_remote || allow_plaintext_env;
        crate::cli::check_remote(origin, allow_plaintext_remote)?;
        Ok(Some(Self {
            origin: origin.to_string(),
            token: crate::cli::read_token(args.token_file.as_deref(), token_env)?,
            allow_plaintext_remote,
        }))
    }
}

/// How the shell starts.
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Built-in demo data instead of a daemon.
    pub demo: bool,
    /// The daemon's control socket (desktop live mode).
    #[cfg(not(target_arch = "wasm32"))]
    pub socket: Option<std::path::PathBuf>,
    /// `socket` is forwarded from another machine (`--forwarded-socket`).
    #[cfg(not(target_arch = "wasm32"))]
    pub socket_forwarded: bool,
    /// Desktop: a `thegn serve` daemon over the network (`--connect`).
    #[cfg(not(target_arch = "wasm32"))]
    pub remote: Option<RemoteTarget>,
    /// Browser: the daemon to pair with / connect to (`None`: demo).
    #[cfg(target_arch = "wasm32")]
    pub web: Option<crate::web::WebLive>,
    /// A banner shown in the masthead (e.g. "demo mode").
    pub banner: Option<String>,
    /// Browser: force `webgpu` or `webgl` (`#backend=`); `None` detects.
    #[cfg(target_arch = "wasm32")]
    pub web_backend: Option<String>,
    /// Attach this session on start.
    pub session: Option<String>,
    /// …interactively.
    pub interactive: bool,
    /// Start in TUI mode (`--tui`, `#tui`): thegn's own TUI, full-window.
    pub tui: bool,
    /// Theme preset.
    pub theme: Option<String>,
    /// Log a frame-stats summary every 240 frames.
    pub log_stats: bool,
    /// Latency mode.
    pub latency: LatencyMode,
    /// Prefer the integrated GPU.
    pub low_power: bool,
    /// Accept a software rasteriser (logged loudly).
    pub allow_software: bool,
    /// This seat's settings (keyboard policy, keymap overrides, OSC 52).
    pub config: ClientConfig,
    /// Settings supplied only for this launch. Unchanged values stay
    /// transient when another preference is saved.
    pub launch_overrides: ClientConfig,
    /// Native profile picker model assembled before the app starts.
    #[cfg(not(target_arch = "wasm32"))]
    pub profile_picker: (String, Vec<crate::actions::UiAction>),
    /// Environment captured before profile rerooting, used to launch another
    /// profile from the same clean baseline regardless of the active profile.
    #[cfg(not(target_arch = "wasm32"))]
    pub profile_environment: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    /// The window geometry to restore (from wherever the client keeps its
    /// preferences); `None` opens at the default size.
    pub window: Option<WindowGeometry>,
    /// Desktop: remembered geometry by monitor identity.
    #[cfg(not(target_arch = "wasm32"))]
    pub window_store: WindowGeometryStore,
    /// Desktop: where the window geometry is saved on exit (the caller loads
    /// the same file into [`Self::window`]).
    #[cfg(not(target_arch = "wasm32"))]
    pub window_file: Option<std::path::PathBuf>,
    /// Desktop: the session saved by the last run (tabs, panes, where the
    /// client was), to resume. Ignored in demo mode.
    #[cfg(not(target_arch = "wasm32"))]
    pub session_doc: Option<String>,
    /// Desktop: where the session is saved as it changes.
    #[cfg(not(target_arch = "wasm32"))]
    pub session_file: Option<std::path::PathBuf>,
    /// Desktop: the `gui.toml` the settings surface writes back to (edited in
    /// place; created if missing). `None`: settings are not saved.
    #[cfg(not(target_arch = "wasm32"))]
    pub config_file: Option<std::path::PathBuf>,
    /// Native first-run profile detected by the launcher.
    #[cfg(not(target_arch = "wasm32"))]
    pub setup_first_run: bool,
}

#[cfg(not(target_arch = "wasm32"))]
impl Options {
    /// Options naming only the daemon to reach: `remote` and `socket` as
    /// resolved from `args`.
    pub fn connecting(
        args: &crate::cli::Args,
        remote: Option<RemoteTarget>,
        socket: Option<std::path::PathBuf>,
    ) -> Self {
        Self {
            demo: args.demo,
            socket,
            // An inherited pane socket belongs to a daemon on this machine.
            socket_forwarded: args.forwarded_socket.is_some(),
            remote,
            ..Self::default()
        }
    }

    /// The network driver these options select.
    pub(crate) fn net_kind(&self) -> crate::net_native::NetKind {
        use crate::net_native::NetKind;
        match (&self.remote, &self.socket, self.demo) {
            (Some(r), _, false) => NetKind::Remote {
                origin: r.origin.clone(),
                token: r.token.clone(),
                allow_plaintext_remote: r.allow_plaintext_remote,
            },
            (None, Some(s), false) => NetKind::Live {
                socket: s.clone(),
                forwarded: self.socket_forwarded,
            },
            _ => NetKind::Demo,
        }
    }
}

/// Export a cast captured at action invocation, written beside the recordings.
/// The message the user reads.
#[cfg(not(target_arch = "wasm32"))]
fn export_message(cast: std::sync::Arc<crate::surfaces::replay::Cast>) -> Result<String, String> {
    export_message_with(cast, recorder::write_export)
}

#[cfg(not(target_arch = "wasm32"))]
fn export_message_with(
    cast: std::sync::Arc<crate::surfaces::replay::Cast>,
    write: impl FnOnce(&str) -> Result<std::path::PathBuf, String>,
) -> Result<String, String> {
    use crate::surfaces::replay::stamp;
    if cast.events.is_empty() {
        return Err(crate::surfaces::replay::NOTHING_RECORDED.to_string());
    }
    let path = write(&cast.to_cast_text())?;
    Ok(format!(
        "Exported {} of recording \u{2192} {}",
        stamp(cast.duration_ms()),
        path.display()
    ))
}

/// The loop's user events.
#[derive(Debug)]
pub enum UserEvent {
    /// The network driver has something (coalesced: at most one pending).
    Wake,
    /// Browser: asynchronous GPU setup finished.
    GfxReady,
    /// The machine went onto or off battery power (Linux: UPower or sysfs).
    OnBattery(bool),
    /// Browser DOM composition events from the hidden mobile/IME input.
    #[cfg(target_arch = "wasm32")]
    ImePreedit { session: u64, text: String },
    #[cfg(target_arch = "wasm32")]
    ImeCommit { session: u64, text: String },
    #[cfg(target_arch = "wasm32")]
    ImeCancel { session: u64 },
    /// A clipboard read finished (browser, or the `thegn-gui-clip` worker);
    /// `id` names the request, so a late answer to an abandoned one is dropped.
    Paste {
        /// The request this answers.
        id: u64,
        /// The text, or why it could not be read.
        result: Result<String, String>,
    },
    /// A one-line message from a worker (a failed copy).
    Notice(String),
    /// Desktop: the installed-font scan finished (`None` when the worker
    /// failed), answering [`Effect::LoadSystemFonts`].
    #[cfg(not(target_arch = "wasm32"))]
    SystemFonts(Option<Box<thegn_gfx::SystemFonts>>),
    /// Desktop: the captured pane cast was opened (or why not), answering
    /// [`Effect::LoadReplay`].
    #[cfg(not(target_arch = "wasm32"))]
    ReplayLoaded {
        token: u64,
        result: Result<Box<crate::surfaces::replay::Cast>, String>,
    },
    /// Desktop: an exported cast was written (its path) or refused,
    /// answering [`Effect::ExportCast`].
    #[cfg(not(target_arch = "wasm32"))]
    CastExported(Result<String, String>),
    /// A profile child exited during early startup, reported to its launcher.
    #[cfg(not(target_arch = "wasm32"))]
    ProfileStartupFailed(String),
    /// Desktop: current seat-local player snapshot, or its availability error.
    MediaSnapshot(Result<Option<crate::surfaces::media::MediaSnapshot>, String>),
    /// The help pages the browser fetched, or why it could not.
    HelpPages(Result<Vec<String>, String>),
    /// Browser accessibility activation for a stable model node.
    #[cfg(target_arch = "wasm32")]
    A11yActivate(crate::a11y::NodeId),
    #[cfg(target_arch = "wasm32")]
    A11ySidebarMove(crate::actions::SidebarKey),
    #[cfg(target_arch = "wasm32")]
    A11yFocusSidebar,
    #[cfg(target_arch = "wasm32")]
    A11yFocusCenter,
    /// Desktop: the platform accessibility adapter wants something (a
    /// screen reader connected, asked for an action, or left).
    #[cfg(all(
        feature = "a11y",
        not(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))
    ))]
    A11y(accesskit_winit::Event),
}

#[cfg(all(
    feature = "a11y",
    not(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))
))]
impl From<accesskit_winit::Event> for UserEvent {
    fn from(event: accesskit_winit::Event) -> Self {
        Self::A11y(event)
    }
}

struct ProxyWaker {
    proxy: EventLoopProxy<UserEvent>,
    pending: AtomicBool,
}

impl Waker for ProxyWaker {
    fn wake(&self) {
        if !self.pending.swap(true, Ordering::AcqRel) {
            // best-effort: the loop is gone only while exiting.
            let _ = self.proxy.send_event(UserEvent::Wake);
        }
    }
}

/// Everything that needs a window and a device.
struct Gfx {
    window: Arc<Window>,
    gpu: Gpu,
    surface: SurfaceTarget<'static>,
    renderer: Renderer,
    text: CosmicText,
    atlas: GlyphAtlas,
    scene: Scene,
    view: View,
    recorder: FrameRecorder,
    #[cfg(not(target_arch = "wasm32"))]
    cast_recorder: Option<recorder::Recorder>,
    #[cfg(not(target_arch = "wasm32"))]
    recording_notice: Option<String>,
    frame_start: Option<Instant>,
    /// The adapter's backend, for the status bar.
    backend: String,
    /// Frames that rasterised glyphs (atlas warm-up), kept out of p50/p99.
    cold_frames: u64,
    cold_max: std::time::Duration,
    /// The last presented frame's work.
    last: FrameWork,
}

fn finish_gfx(
    window: Arc<Window>,
    gpu: Gpu,
    surface: wgpu::Surface<'static>,
    mode: LatencyMode,
    theme: &Theme,
) -> Result<Gfx, thegn_gfx::GfxError> {
    gpu.log_adapter();
    let backend = format!("{:?}", gpu.adapter.get_info().backend);
    let mut g = finish_gfx_inner(window, gpu, surface, mode, theme)?;
    g.backend = backend;
    Ok(g)
}

fn finish_gfx_inner(
    window: Arc<Window>,
    gpu: Gpu,
    surface: wgpu::Surface<'static>,
    mode: LatencyMode,
    theme: &Theme,
) -> Result<Gfx, thegn_gfx::GfxError> {
    let size = window.inner_size();
    let surface = SurfaceTarget::new(&gpu, surface, size.width, size.height, mode)?;
    let atlas = GlyphAtlas::default();
    let renderer = Renderer::new(&gpu, surface.format(), atlas.size());
    let scale = window.scale_factor() as f32;
    // IME is enabled only while a text target has focus (`Shell::sync_ime`).
    window.set_ime_allowed(false);
    Ok(Gfx {
        window,
        gpu,
        surface,
        renderer,
        // The bundled fonts only: scanning the installed ones reads every font
        // directory and face header, which must not sit before the first
        // frame. They arrive later (`Effect::LoadSystemFonts`).
        text: CosmicText::new(),
        atlas,
        scene: Scene::new(),
        view: View::new(scale, theme),
        recorder: FrameRecorder::new(true),
        #[cfg(not(target_arch = "wasm32"))]
        cast_recorder: None,
        #[cfg(not(target_arch = "wasm32"))]
        recording_notice: None,
        frame_start: None,
        backend: String::new(),
        cold_frames: 0,
        cold_max: std::time::Duration::ZERO,
        last: FrameWork::default(),
    })
}

struct FramePainter<'a> {
    gfx: &'a mut Gfx,
    app: &'a App,
    facts: &'a StatusFacts,
    refresh_status: bool,
    log_stats: bool,
    mode: LatencyMode,
}

impl Painter for FramePainter<'_> {
    fn rebuild_full(&mut self) {
        let g = &mut *self.gfx;
        g.frame_start.get_or_insert_with(Instant::now);
        g.view.full(
            self.app,
            self.facts,
            &mut g.text,
            &mut g.atlas,
            &mut g.scene,
        );
    }

    fn rebuild_incremental(
        &mut self,
        panes: &[PaneId],
        bars: bool,
        statusbar: bool,
        sidebar: bool,
    ) {
        let g = &mut *self.gfx;
        g.frame_start.get_or_insert_with(Instant::now);
        let status = statusbar || self.refresh_status;
        g.view.incremental(
            self.app,
            self.facts,
            panes,
            bars,
            status,
            sidebar,
            &mut g.text,
            &mut g.atlas,
            &mut g.scene,
        );
    }

    fn present(&mut self) -> bool {
        matches!(
            self.present_outcome(),
            PresentOutcome::Presented | PresentOutcome::Suboptimal
        )
    }

    fn reconfigure(&mut self) {
        // `SurfaceTarget::resize` is a no-op at an unchanged size; switching
        // to the current latency mode reconfigures unconditionally.
        let g = &mut *self.gfx;
        g.surface.set_latency_mode(&g.gpu, self.mode);
    }

    fn present_outcome(&mut self) -> PresentOutcome {
        let g = &mut *self.gfx;
        if g.gpu.health.is_lost() {
            return PresentOutcome::Failed(PresentFailure::DeviceLost);
        }
        if g.gpu.health.take_oom() {
            return PresentOutcome::Failed(PresentFailure::OutOfMemory);
        }
        let start = g.frame_start.take().unwrap_or_else(Instant::now);
        let size = g.surface.size();
        let prep = g.renderer.prepare(&g.gpu, &mut g.scene, &mut g.atlas, size);
        let frame = match g.surface.acquire(&g.gpu) {
            Ok(f) => f,
            Err(why) => {
                g.recorder.record(FrameWork {
                    upload_bytes: prep.total_bytes(),
                    ..Default::default()
                });
                // The real reason, so `loop_core::failure_action` can pick the
                // policy: retry (timeout), reconfigure (outdated, lost), wait
                // for visibility (occluded).
                return PresentOutcome::Failed(match why {
                    AcquireFailure::Timeout | AcquireFailure::Validation => PresentFailure::Timeout,
                    AcquireFailure::Occluded => PresentFailure::Occluded,
                    AcquireFailure::Outdated => PresentFailure::Outdated,
                    AcquireFailure::Lost => PresentFailure::Lost,
                });
            }
        };
        // The texture, not the config, decides the viewport: they differ while
        // the surface is catching up with a scale or output change.
        g.renderer.set_viewport(&g.gpu, frame.size());
        let suboptimal = frame.suboptimal();
        let mut enc = g
            .gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("frame"),
            });
        let r = g
            .renderer
            .render_target(&mut enc, &frame, &g.scene, self.app.theme.bg0);
        g.gpu.queue.submit([enc.finish()]);
        g.window.pre_present_notify();
        g.gpu.queue.present(frame.texture);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let cast_error = g
                .cast_recorder
                .as_mut()
                .and_then(|cast| cast.write_frame(self.app, &g.view, &g.scene).err());
            if let Some(error) = cast_error {
                let failed = g.cast_recorder.take().expect("recording was active");
                g.view.set_recording_capture(false);
                let path = failed.path().display().to_string();
                let cleanup = failed
                    .abort()
                    .err()
                    .map(|(_, e)| format!("; partial cast remains at {path}: {e}"))
                    .unwrap_or_else(|| "; partial cast removed".to_string());
                g.recording_notice = Some(format!("GUI recording failed: {error}{cleanup}"));
            }
        }
        let work = FrameWork {
            cpu: start.elapsed(),
            upload_bytes: prep.total_bytes(),
            draw_calls: r.draw_calls,
            instances: r.instances,
            presented: true,
        };
        g.last = work;
        // A frame that rasterised glyphs is atlas warm-up (the first frames,
        // a new pane, a font change): counted apart so p50/p99 describe the
        // steady state.
        if prep.atlas_writes > 0 {
            g.cold_frames += 1;
            g.cold_max = g.cold_max.max(work.cpu);
        } else {
            g.recorder.record(work);
        }
        if self.log_stats && g.recorder.len() == thegn_gfx::stats::WINDOW {
            log::info!(target: "thegn::gui::frame", "{:?}", g.recorder.summary());
            g.recorder = FrameRecorder::new(true);
        }
        if suboptimal {
            PresentOutcome::Suboptimal
        } else {
            PresentOutcome::Presented
        }
    }
}

/// The application handler.
pub struct Shell {
    opts: Options,
    /// Browser GPU setup posts `GfxReady` through it.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    proxy: EventLoopProxy<UserEvent>,
    waker: Arc<ProxyWaker>,
    app: App,
    core: LoopCore,
    gfx: Option<Gfx>,
    net: Box<dyn NetDriver>,
    inbox: Option<std::sync::mpsc::Receiver<NetEvent>>,
    #[cfg(not(target_arch = "wasm32"))]
    net_thread: Option<crate::net_native::NetThread>,
    /// Persist the automatic first-run marker after its walkthrough frame is shown.
    #[cfg(not(target_arch = "wasm32"))]
    setup_marker_pending: bool,
    /// Seat-local media controls are serialized through one bounded worker.
    #[cfg(not(target_arch = "wasm32"))]
    media_tx: std::sync::mpsc::SyncSender<(crate::app::MediaCommand, std::time::Instant)>,
    /// The installed-font scan has been started (it runs at most once).
    #[cfg(not(target_arch = "wasm32"))]
    font_scan_started: bool,
    #[cfg(target_arch = "wasm32")]
    pending_gfx: std::rc::Rc<std::cell::RefCell<Option<Result<Gfx, String>>>>,
    /// Browser: where the pairing confirmation's answer goes (`web_live`
    /// holds the other end and sends nothing until it arrives).
    #[cfg(target_arch = "wasm32")]
    pair_reply: Option<futures::channel::oneshot::Sender<bool>>,
    /// Browser: the saved layout, held until the daemon has greeted AND sent
    /// its first live sessions roster (`restore_gate`). Nothing is written to
    /// storage while it is held, so a page closed before then cannot replace
    /// the layout with an empty one.
    #[cfg(target_arch = "wasm32")]
    restore_doc: Option<String>,
    #[cfg(target_arch = "wasm32")]
    restore_gate: crate::app::layout_restore::RestoreGate,
    /// Browser: a storage failure is reported once, not on every debounced save.
    #[cfg(target_arch = "wasm32")]
    layout_report: crate::app::layout_restore::ReportOnce,
    /// Browser: the layout was forgotten (token revoked, detach); the app that
    /// is still running must not write it back.
    #[cfg(target_arch = "wasm32")]
    layout_frozen: bool,
    window_requested: bool,
    /// Optional native fixture receipt (`THEGN_GUI_RENDER_RECEIPT`), off unless
    /// that variable names a file. **It is the accessibility dump of the
    /// window: every visible pane's terminal text, the sidebar's paths and
    /// worktree names.** It exists for `test/gui/remote-view-fixture.sh`, which
    /// needs the daemon-supplied rows and panel to have arrived, so it is
    /// rewritten after a presented frame, but only when the dump changed: a
    /// settled window writes nothing. Do not enable it casually. The file is
    /// created 0600 and swapped in by rename (`files::write_private_atomic`).
    #[cfg(not(target_arch = "wasm32"))]
    render_receipt: Option<std::path::PathBuf>,
    /// What the receipt last held; a presented frame whose dump is the same
    /// writes nothing.
    #[cfg(not(target_arch = "wasm32"))]
    render_receipt_last: String,
    facts: StatusFacts,
    facts_at: Option<Instant>,
    keys: keys::ChordGate,
    /// The one clipboard read that may be in flight, with its deadline.
    clip: ClipboardGate,
    #[cfg(not(any(target_arch = "wasm32", target_os = "ios")))]
    clip_thread: Option<clipboard::ClipThread>,
    ime: ImeState,
    /// The title last sent to the window; `set_title` runs only when it changes.
    window_title: TitleCache,
    #[cfg(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))]
    touch: crate::platform_touch::TouchRecognizer,
    #[cfg(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))]
    touch_epoch: Instant,
    /// Native mobile lifecycle callbacks may recreate the graphics surface
    /// without recreating the network client.
    net_started: bool,
    was_suspended: bool,
    /// Browser input for DOM IME events and mobile soft keyboards.
    #[cfg(target_arch = "wasm32")]
    web_ime: Option<crate::web_ime::HiddenInput>,
    #[cfg(target_arch = "wasm32")]
    a11y: Option<crate::a11y::web::WebA11y>,
    #[cfg(target_arch = "wasm32")]
    a11y_tree: crate::a11y::Tree,
    /// Desktop: the accessibility adapter, created with the window.
    #[cfg(all(
        feature = "a11y",
        not(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))
    ))]
    a11y_native: Option<crate::a11y::native::NativeA11y>,
    /// When the accessibility tree must be rebuilt; pane output is throttled.
    #[cfg(any(
        target_arch = "wasm32",
        all(
            feature = "a11y",
            not(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))
        )
    ))]
    a11y_sync: A11ySync,
}

/// What the shell last told the window about text input.
#[derive(Debug, Default)]
struct ImeState {
    allowed: bool,
    area: Option<(f32, f32, f32, f32)>,
}

/// The window title last sent to the platform. Setting a title costs a
/// platform call (`xdg_toplevel.set_title`, an X11 property write,
/// `document.title`), and `apply` runs on every event, so only a changed title
/// is sent.
#[derive(Debug, Default)]
struct TitleCache {
    last: Option<String>,
}

impl TitleCache {
    /// Remember `title` and return it when it differs from the last one sent;
    /// `None` when the window already shows it.
    fn take_if_changed(&mut self, title: String) -> Option<&str> {
        if self.last.as_deref() == Some(title.as_str()) {
            return None;
        }
        self.last = Some(title);
        self.last.as_deref()
    }
}

/// Facts refresh at most this often, and only on frames that happen anyway.
const FACTS_EVERY: std::time::Duration = std::time::Duration::from_millis(250);

/// Pane-output accessibility rebuilds happen at most this often.
#[cfg(any(
    test,
    target_arch = "wasm32",
    all(
        feature = "a11y",
        not(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))
    )
))]
const A11Y_PANES_EVERY: std::time::Duration = std::time::Duration::from_millis(250);

/// When the accessibility tree must be rebuilt. Chrome, focus, layout,
/// bar and sidebar changes rebuild on the next sync; pane output alone
/// rebuilds at most every A11Y_PANES_EVERY, with a trailing rebuild at
/// deadline so the last output is never left stale.
#[cfg(any(
    test,
    target_arch = "wasm32",
    all(
        feature = "a11y",
        not(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))
    )
))]
#[derive(Debug, Default)]
struct A11ySync {
    urgent: bool,
    panes: bool,
    built_at: Option<Instant>,
}

#[cfg(any(
    test,
    target_arch = "wasm32",
    all(
        feature = "a11y",
        not(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))
    )
))]
impl A11ySync {
    fn dirty() -> Self {
        Self {
            urgent: true,
            ..Self::default()
        }
    }

    fn force(&mut self) {
        self.urgent = true;
    }

    /// Fold one damage record in.
    fn mark(&mut self, damage: &thegn_ui_core::render_plan::Damage) {
        self.urgent |= damage.full
            || damage.chrome
            || damage.switch
            || damage.bars
            || damage.statusbar
            || damage.sidebar;
        self.panes |= !damage.panes.is_empty();
    }

    /// When a throttled pane rebuild becomes due; `None` when nothing waits
    /// or the next sync rebuilds anyway.
    fn deadline(&self) -> Option<Instant> {
        if self.urgent || !self.panes {
            return None;
        }
        self.built_at.map(|built_at| built_at + A11Y_PANES_EVERY)
    }

    /// Whether to rebuild now; a `true` answer records the build.
    fn take_due(&mut self, now: Instant) -> bool {
        let due = self.urgent
            || (self.panes
                && self
                    .built_at
                    .is_none_or(|built_at| now.duration_since(built_at) >= A11Y_PANES_EVERY));
        if due {
            self.urgent = false;
            self.panes = false;
            self.built_at = Some(now);
        }
        due
    }
}

/// First-run eligibility is consumed only by a successfully presented frame.
#[cfg(not(target_arch = "wasm32"))]
fn take_setup_marker_after_present(pending: &mut bool, before: u64, after: u64) -> bool {
    if *pending && after > before {
        *pending = false;
        true
    } else {
        false
    }
}

impl Shell {
    #[cfg(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))]
    fn touch_event(&mut self, event: &winit::event::Touch, event_loop: &ActiveEventLoop) {
        use crate::platform_touch::TouchEvent;
        let at_ms = Instant::now()
            .duration_since(self.touch_epoch)
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        if let Some(gesture) = self.touch.tick(at_ms) {
            self.handle_touch_gesture(gesture, event_loop);
        }
        let x = event.location.x as f32;
        let y = event.location.y as f32;
        let input = match event.phase {
            winit::event::TouchPhase::Started => TouchEvent::Start {
                id: event.id,
                x,
                y,
                at_ms,
            },
            winit::event::TouchPhase::Moved => TouchEvent::Move {
                id: event.id,
                x,
                y,
                at_ms,
            },
            winit::event::TouchPhase::Ended => TouchEvent::End {
                id: event.id,
                x,
                y,
                at_ms,
            },
            winit::event::TouchPhase::Cancelled => TouchEvent::Cancel { id: event.id },
        };
        let Some(gesture) = self.touch.feed(input) else {
            return;
        };
        self.handle_touch_gesture(gesture, event_loop);
    }

    #[cfg(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))]
    fn handle_touch_gesture(
        &mut self,
        gesture: crate::platform_touch::Gesture,
        event_loop: &ActiveEventLoop,
    ) {
        let (events, activate_ime) = crate::platform_touch::gesture_events(gesture);
        for event in events {
            self.update(event, event_loop);
        }
        #[cfg(target_arch = "wasm32")]
        if activate_ime && let Some(input) = &self.web_ime {
            input.activate_after_touch_tap();
        }
    }

    fn new(opts: Options, proxy: EventLoopProxy<UserEvent>) -> Self {
        let theme = opts
            .theme
            .as_deref()
            .and_then(|name| Theme::resolve(name, &opts.config.themes))
            .unwrap_or_default();
        let mut app = App::new(theme, opts.demo);
        #[cfg(not(target_arch = "wasm32"))]
        app.set_profile_actions(opts.profile_picker.0.clone(), opts.profile_picker.1.clone());
        #[cfg(target_arch = "wasm32")]
        let restore_doc = if opts.demo {
            None
        } else {
            match opts
                .web
                .as_ref()
                .map(|w| crate::web::load_session(&w.origin))
            {
                Some(Ok(doc)) => doc,
                Some(Err(why)) => {
                    // Reported once, here: the page starts with an empty layout.
                    log::warn!("{why}");
                    app.notice = Some(why);
                    None
                }
                None => None,
            }
        };
        #[cfg(target_arch = "wasm32")]
        if let Some(window) = web_sys::window()
            && let Ok(Some(query)) = window.match_media("(pointer: coarse)")
        {
            app.touch_device = query.matches();
        }
        #[cfg(any(target_os = "ios", target_os = "android"))]
        {
            // The native mobile shells use the same accessory row and gesture
            // recognizer as the browser shell.
            app.touch_device = true;
        }
        app.banner = opts.banner.clone();
        app.perf_hud = opts.log_stats;
        let mut keys = keys::ChordGate::default();
        let problems = opts.config.apply(&mut app, &mut keys);
        let first_run = {
            #[cfg(not(target_arch = "wasm32"))]
            {
                opts.setup_first_run
            }
            #[cfg(target_arch = "wasm32")]
            {
                false
            }
        };
        // Both clients restore the durable checkpoint before the first App
        // event. Only the native launcher has automatic first-run opening.
        app.start_setup(first_run);
        // The command line and the environment outrank the settings file.
        if let Some(t) = opts
            .theme
            .as_deref()
            .and_then(|name| Theme::resolve(name, &opts.config.themes))
        {
            app.theme = if opts.config.high_contrast {
                t.high_contrast()
            } else {
                t
            };
        }
        app.note_latency(opts.latency);
        for p in &problems {
            log::warn!("client config: {p}");
        }
        if !problems.is_empty() {
            app.notice = Some(problems.join("; "));
        }
        // Always shown in the masthead: where the user's keystrokes go.
        #[cfg(target_arch = "wasm32")]
        {
            app.origin = opts.web.as_ref().map(|w| w.origin.clone());
        }
        if let Some(s) = &opts.session {
            app.queue_attach(s.clone(), opts.interactive);
        }
        if opts.tui {
            app.request_tui_on_start();
        }
        #[cfg(not(target_arch = "wasm32"))]
        let persist_first_setup = opts.setup_first_run && app.prefs().setup_started;
        let waker = Arc::new(ProxyWaker {
            proxy: proxy.clone(),
            pending: AtomicBool::new(false),
        });
        #[cfg(target_arch = "wasm32")]
        let web_ime = crate::web_ime::HiddenInput::new(proxy.clone()).ok();
        #[cfg(not(any(target_arch = "wasm32", target_os = "ios")))]
        let clip_thread = match clipboard::ClipThread::spawn(proxy.clone()) {
            Ok(t) => Some(t),
            Err(e) => {
                log::error!("could not start the clipboard worker: {e}");
                None
            }
        };
        #[cfg(not(target_arch = "wasm32"))]
        let media_tx = spawn_media_worker(proxy.clone());
        #[cfg(target_os = "linux")]
        power::spawn_battery_probe(proxy.clone());
        Self {
            core: LoopCore::new(FramePacer::new(opts.latency)),
            opts,
            proxy,
            waker,
            app,
            gfx: None,
            net: Box::new(RecordingDriver::default()),
            inbox: None,
            #[cfg(not(target_arch = "wasm32"))]
            net_thread: None,
            #[cfg(not(target_arch = "wasm32"))]
            setup_marker_pending: persist_first_setup,
            #[cfg(not(target_arch = "wasm32"))]
            media_tx,
            #[cfg(not(target_arch = "wasm32"))]
            font_scan_started: false,
            #[cfg(target_arch = "wasm32")]
            pending_gfx: Default::default(),
            #[cfg(target_arch = "wasm32")]
            pair_reply: None,
            #[cfg(target_arch = "wasm32")]
            restore_doc,
            #[cfg(target_arch = "wasm32")]
            restore_gate: Default::default(),
            #[cfg(target_arch = "wasm32")]
            layout_report: Default::default(),
            #[cfg(target_arch = "wasm32")]
            layout_frozen: false,
            window_requested: false,
            #[cfg(not(target_arch = "wasm32"))]
            render_receipt: std::env::var_os("THEGN_GUI_RENDER_RECEIPT")
                .filter(|path| !path.is_empty())
                .map(std::path::PathBuf::from),
            #[cfg(not(target_arch = "wasm32"))]
            render_receipt_last: String::new(),
            facts: StatusFacts::default(),
            facts_at: None,
            keys,
            clip: ClipboardGate::default(),
            #[cfg(not(any(target_arch = "wasm32", target_os = "ios")))]
            clip_thread,
            ime: ImeState::default(),
            window_title: TitleCache::default(),
            #[cfg(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))]
            touch: crate::platform_touch::TouchRecognizer::default(),
            #[cfg(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))]
            touch_epoch: Instant::now(),
            net_started: false,
            was_suspended: false,
            #[cfg(target_arch = "wasm32")]
            web_ime,
            #[cfg(target_arch = "wasm32")]
            a11y: web_sys::window()
                .and_then(|window| window.document())
                .and_then(|document| match crate::a11y::web::WebA11y::new(document) {
                    Ok(adapter) => Some(adapter),
                    Err(error) => {
                        log::warn!("could not create browser accessibility tree: {error:?}");
                        None
                    }
                }),
            #[cfg(target_arch = "wasm32")]
            a11y_tree: crate::a11y::Tree::default(),
            #[cfg(all(
                feature = "a11y",
                not(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))
            ))]
            a11y_native: None,
            #[cfg(any(
                target_arch = "wasm32",
                all(
                    feature = "a11y",
                    not(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))
                )
            ))]
            a11y_sync: A11ySync::dirty(),
        }
    }

    fn window_attributes(&self, _event_loop: &ActiveEventLoop) -> winit::window::WindowAttributes {
        let title = if self.opts.demo {
            "thegn — demo"
        } else {
            "thegn"
        };
        #[cfg(not(target_arch = "wasm32"))]
        let restore = {
            let monitor = _event_loop
                .available_monitors()
                .find(|monitor| {
                    self.opts
                        .window_store
                        .displays
                        .contains_key(&window::display_key(monitor))
                })
                .or_else(|| _event_loop.primary_monitor());
            monitor
                .and_then(|monitor| {
                    let key = window::display_key(&monitor);
                    let geometry = self
                        .opts
                        .window_store
                        .displays
                        .get(&key)
                        .copied()
                        .or_else(|| self.opts.window_store.displays.get("default").copied())
                        .or(self.opts.window)?;
                    let position = monitor.position();
                    let size = monitor.size();
                    geometry.clamped_to_monitor(
                        (position.x, position.y, size.width, size.height),
                        monitor.scale_factor(),
                    )
                })
                .or(self.opts.window)
        };
        #[cfg(target_arch = "wasm32")]
        let restore = self.opts.window;
        window::attributes(title, restore)
    }

    fn gpu_options(&self) -> GpuOptions {
        GpuOptions {
            power: if self.opts.low_power {
                wgpu::PowerPreference::LowPower
            } else {
                wgpu::PowerPreference::HighPerformance
            },
            software: if self.opts.allow_software || cfg!(target_arch = "wasm32") {
                SoftwarePolicy::WarnAndUse
            } else {
                SoftwarePolicy::Refuse
            },
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn init_gfx(&mut self, event_loop: &ActiveEventLoop) -> Result<(), Box<dyn std::error::Error>> {
        self.core.clock = frame_clock(event_loop);
        let window = Arc::new(event_loop.create_window(self.window_attributes(event_loop))?);
        // The accessibility adapter must exist before the window is first
        // shown (`window::attributes` created it hidden).
        #[cfg(all(
            feature = "a11y",
            not(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))
        ))]
        {
            let adapter = accesskit_winit::Adapter::with_event_loop_proxy(
                event_loop,
                &window,
                self.proxy.clone(),
            );
            self.a11y_native = Some(crate::a11y::native::NativeA11y::new(adapter));
            window.set_visible(true);
        }
        let gfx = self.build_gfx(window, event_loop)?;
        self.install_gpu_waker(&gfx);
        self.gfx_ready(gfx);
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn build_gfx(
        &self,
        window: Arc<Window>,
        event_loop: &ActiveEventLoop,
    ) -> Result<Gfx, Box<dyn std::error::Error>> {
        let instance = Gpu::instance_for_display(event_loop.owned_display_handle());
        let surface = thegn_gfx::create_surface(&instance, window.clone())?;
        let gpu = pollster::block_on(Gpu::new(instance, Some(&surface), self.gpu_options()))?;
        log::info!("adapter: {}", gpu.describe());
        Ok(finish_gfx(
            window,
            gpu,
            surface,
            self.core.pacer.mode(),
            &self.app.theme,
        )?)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn install_gpu_waker(&self, gfx: &Gfx) {
        let waker = self.waker.clone();
        gfx.gpu.health.set_waker(Box::new(move || waker.wake()));
    }

    fn recover_gpu(&mut self, event_loop: &ActiveEventLoop) {
        let lost = self.gfx.as_ref().is_some_and(|g| g.gpu.health.is_lost());
        if !(self.core.take_rebuild() || lost) {
            return;
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.gfx = None;
            crate::web::fatal("the GPU device was lost; reload the page");
            event_loop.exit();
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let Some(old) = self.gfx.take() else {
                return;
            };
            let reason = old
                .gpu
                .health
                .lost_reason()
                .unwrap_or_else(|| "device loss requested".into());
            log::warn!("GPU device lost ({reason}); recreating the renderer");
            let Gfx {
                window,
                gpu,
                surface,
                renderer,
                text,
                atlas: _atlas,
                scene: _scene,
                view: _view,
                recorder: _recorder,
                cast_recorder,
                recording_notice,
                frame_start: _frame_start,
                backend: _backend,
                cold_frames: _cold_frames,
                cold_max: _cold_max,
                last: _last,
            } = old;
            drop(surface);
            drop(renderer);
            drop(_atlas);
            drop(gpu);
            match self.build_gfx(window, event_loop) {
                Ok(mut new) => {
                    new.text = text;
                    new.cast_recorder = cast_recorder;
                    if new.cast_recorder.is_some() {
                        new.view.set_recording_capture(true);
                    }
                    new.recording_notice = recording_notice;
                    self.install_gpu_waker(&new);
                    self.gfx_ready(new);
                    self.core.resume();
                    self.core.geometry();
                    self.update(
                        UiEvent::Notice("the GPU was reset; the renderer was recreated".into()),
                        event_loop,
                    );
                }
                Err(error) => {
                    log::error!("GPU recovery failed: {error}");
                    event_loop.exit();
                }
            }
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn init_gfx(&mut self, event_loop: &ActiveEventLoop) -> Result<(), Box<dyn std::error::Error>> {
        self.core.clock = frame_clock(event_loop);
        let window = Arc::new(event_loop.create_window(self.window_attributes(event_loop))?);
        let slot = self.pending_gfx.clone();
        let proxy = self.proxy.clone();
        let opts = self.gpu_options();
        let mode = self.core.pacer.mode();
        let theme = self.app.theme.clone();
        let backend_pref = self.opts.web_backend.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let result = async {
                let instance = web_instance(backend_pref).await;
                let surface = thegn_gfx::create_surface(&instance, window.clone())
                    .map_err(|e| e.to_string())?;
                let gpu = Gpu::new(instance, Some(&surface), opts)
                    .await
                    .map_err(|e| e.to_string())?;
                // The backend (BrowserWebGpu vs Gl = WebGL2) is in here.
                log::info!("wgpu adapter: {}", gpu.describe());
                finish_gfx(window, gpu, surface, mode, &theme).map_err(|e| e.to_string())
            }
            .await;
            *slot.borrow_mut() = Some(result);
            // best-effort: the loop is gone only while the page unloads.
            let _ = proxy.send_event(UserEvent::GfxReady);
        });
        Ok(())
    }

    /// The device is up: size the app, start the network, draw.
    fn gfx_ready(&mut self, mut gfx: Gfx) {
        let size = gfx.window.inner_size();
        let scale = gfx.window.scale_factor() as f32;
        // Use the OS-created window dimensions. Platform-specific usable
        // content insets still need to be applied consistently to drawing
        // and input; winit 0.30 does not forward Android content-rect changes.
        #[cfg(not(target_arch = "wasm32"))]
        self.core.pacer.set_visibility(Visibility::Focused);
        // A saved family the bundled fonts do not have can only be an
        // installed one: start discovery after the window exists, while the
        // initial picker list still exposes the bundled fallback.
        if let Some(family) = self.opts.config.font_family.as_deref()
            && !gfx.text.set_monospace_family(family)
        {
            #[cfg(not(target_arch = "wasm32"))]
            {
                self.update_no_loop(UiEvent::SystemFontsLoading);
                self.start_font_scan();
            }
            #[cfg(target_arch = "wasm32")]
            {
                log::warn!("configured monospace font is unavailable: {family}");
            }
        }
        // Publish the bundled families immediately. The installed-font scan
        // may take time, but the fallback remains usable while it runs.
        let font_families = gfx.text.monospace_families();
        let selected_font = gfx.text.monospace_family().to_string();
        self.update_no_loop(UiEvent::FontFamilies {
            families: font_families,
            selected: selected_font,
        });
        // A saved font size takes effect before the first cell is measured.
        gfx.view.set_font_px(&mut gfx.text, self.app.mono_px);
        let cell = gfx.view.cell_size(&mut gfx.text);
        let mhz = gfx
            .window
            .current_monitor()
            .and_then(|m| m.refresh_rate_millihertz());
        self.core.pacer.set_refresh_millihertz(mhz);
        gfx.view.set_reduced_motion(self.opts.config.reduced_motion);
        #[cfg(not(target_arch = "wasm32"))]
        if self.render_receipt.is_some() {
            // The fixture receipt uses the same names captured beside painted text.
            gfx.view.set_a11y_names(true);
        }
        // The browser mirrors the tree into the DOM from the first frame.
        #[cfg(target_arch = "wasm32")]
        gfx.view.set_a11y_names(true);
        // IME permission belongs to a specific native window. A resumed
        // mobile window starts with IME disabled even when the app focus did
        // not change while its old surface was suspended.
        self.ime = ImeState::default();
        // A new window does not carry the old window's title either.
        self.window_title = TitleCache::default();
        self.gfx = Some(gfx);
        for ev in [
            UiEvent::ScaleFactor(scale),
            UiEvent::CellSize {
                w: cell.0,
                h: cell.1,
            },
            UiEvent::Resized {
                width: size.width.max(1),
                height: size.height.max(1),
            },
        ] {
            self.update_no_loop(ev);
        }
        self.start_net();
        self.restore_session();
        self.core.geometry();
        self.refresh_facts(1);
    }

    /// Resume the session the last run saved (desktop, live mode).
    #[cfg(not(target_arch = "wasm32"))]
    fn restore_session(&mut self) {
        if self.opts.demo {
            return;
        }
        if let Some(doc) = self.opts.session_doc.take() {
            let fx = self.app.restore_session(&doc);
            self.apply(fx, None);
        }
    }

    /// The browser keeps no session between visits.
    #[cfg(target_arch = "wasm32")]
    fn restore_session(&mut self) {}

    /// Write the session where the next run finds it. The write is small and
    /// debounced by the app, but a failure must never take the window down.
    #[cfg(not(target_arch = "wasm32"))]
    fn save_session(&self, doc: &str) {
        let Some(path) = &self.opts.session_file else {
            return;
        };
        if let Err(e) = files::write_atomic(path, doc) {
            log::warn!("could not save the session to {}: {e}", path.display());
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn save_session(&mut self, doc: &str) {
        // Demo mode stores nothing; neither does a page still waiting to
        // restore (it would overwrite the layout it has not applied), nor one
        // whose layout was just forgotten.
        if self.opts.demo || self.restore_doc.is_some() || self.layout_frozen {
            return;
        }
        let Some(w) = &self.opts.web else { return };
        if let Err(why) = crate::web::save_session(&w.origin, doc) {
            log::warn!("{why}");
            if self.layout_report.first() {
                self.app.notify(crate::surfaces::toast::Level::Warn, &why);
            }
        }
    }

    /// Use `mode` for the pacer and the surface's present mode.
    fn set_latency(&mut self, mode: LatencyMode) {
        self.core.pacer.set_mode(mode);
        if let Some(g) = &mut self.gfx {
            g.surface.set_latency_mode(&g.gpu, mode);
            log::info!(
                "latency mode {mode:?}, present mode {:?}",
                g.surface.present_mode()
            );
        }
        self.refresh_facts(0);
    }

    /// Write the settings where the next run reads them: `gui.toml`, edited in
    /// place so its comments and `[keybinds]` survive. A failure is logged and
    /// shown, never fatal (the setting is in force for this run).
    #[cfg(not(target_arch = "wasm32"))]
    fn save_config(&mut self, cfg: &ClientConfig, edited: Option<ConfigSetting>) {
        let Some(path) = self.opts.config_file.clone() else {
            return;
        };
        let src = match files::read_or_empty_if_missing(&path) {
            Ok(src) => src,
            Err(e) => {
                log::warn!(
                    "could not read settings at {} before saving: {e}",
                    path.display()
                );
                self.app.notify(
                    crate::surfaces::toast::Level::Warn,
                    &format!("settings not saved: could not read {}: {e}", path.display()),
                );
                return;
            }
        };
        let mut preserve = Vec::new();
        if self.opts.launch_overrides.option_as_meta && edited != Some(ConfigSetting::OptionAsMeta)
        {
            preserve.push("option_as_meta");
        }
        if self.opts.launch_overrides.app_first && edited != Some(ConfigSetting::AppFirst) {
            preserve.push("app_first");
        }
        if self.opts.launch_overrides.osc52_write && edited != Some(ConfigSetting::Osc52Write) {
            preserve.push("osc52_write");
        }
        if self.opts.launch_overrides.reduced_motion && edited != Some(ConfigSetting::ReducedMotion)
        {
            preserve.push("reduced_motion");
        }
        let out = cfg.patch_toml_preserving(&src, &preserve);
        if let Err(e) = files::write_atomic(&path, &out) {
            log::warn!("could not save the settings to {}: {e}", path.display());
            self.app.notify(
                crate::surfaces::toast::Level::Warn,
                &format!("settings not saved: {e}"),
            );
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn save_setup_progress(&mut self, cfg: &ClientConfig) {
        let Some(path) = self.opts.config_file.clone() else {
            return;
        };
        let src = match files::read_or_empty_if_missing(&path) {
            Ok(src) => src,
            Err(e) => {
                log::warn!(
                    "could not read settings at {} before saving setup progress: {e}",
                    path.display()
                );
                self.app.notify(
                    crate::surfaces::toast::Level::Warn,
                    &format!(
                        "setup progress not saved: could not read {}: {e}",
                        path.display()
                    ),
                );
                return;
            }
        };
        let out = cfg.patch_setup_progress_toml(&src);
        if let Err(e) = files::write_atomic(&path, &out) {
            log::warn!("could not save setup progress to {}: {e}", path.display());
            self.app.notify(
                crate::surfaces::toast::Level::Warn,
                &format!("setup progress not saved: {e}"),
            );
        }
    }

    /// The browser keeps its settings in `localStorage`.
    #[cfg(target_arch = "wasm32")]
    fn save_config(&mut self, cfg: &ClientConfig, _edited: Option<ConfigSetting>) {
        if let Err(e) = crate::web::save_config(&cfg.to_json()) {
            log::warn!("could not save the settings: {e}");
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn save_setup_progress(&mut self, cfg: &ClientConfig) {
        if let Err(e) = crate::web::save_setup_progress(cfg) {
            log::warn!("could not save setup progress: {e}");
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn start_net(&mut self) {
        if self.net_started {
            return;
        }
        let (sink, rx) = NetSink::new(self.waker.clone());
        match crate::net_native::NetThread::spawn(self.opts.net_kind(), sink) {
            Ok(t) => {
                self.net = Box::new(t.driver());
                self.net_thread = Some(t);
                self.inbox = Some(rx);
                self.net_started = true;
            }
            Err(e) => log::error!("could not start the network thread: {e}"),
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn start_net(&mut self) {
        if self.net_started {
            return;
        }
        let (sink, rx) = NetSink::new(self.waker.clone());
        let (tx, cmds) = futures::channel::mpsc::unbounded();
        match self.opts.web.clone() {
            None => wasm_bindgen_futures::spawn_local(crate::demo::run(cmds, sink)),
            Some(web) => {
                let (reply, decision) = futures::channel::oneshot::channel();
                self.pair_reply = Some(reply);
                wasm_bindgen_futures::spawn_local(web_live(web, cmds, sink, decision));
            }
        }
        self.net = Box::new(crate::net::ChannelDriver(tx));
        self.inbox = Some(rx);
        self.net_started = true;
    }

    fn refresh_rate(&mut self) {
        let Some(g) = &self.gfx else { return };
        // Keep the last known rate while no output is attached to the window.
        let Some(m) = g.window.current_monitor() else {
            return;
        };
        self.core
            .pacer
            .set_refresh_millihertz(m.refresh_rate_millihertz());
    }

    /// Re-reads the current monitor's refresh rate. Wayland sends no `Moved`
    /// event, so this is how a window moved to another output learns its rate.
    /// `upcoming`: frames about to be presented, counted in (the status bar
    /// built for a frame includes that frame).
    fn refresh_facts(&mut self, upcoming: u64) -> bool {
        self.refresh_rate();
        let Some(g) = &mut self.gfx else { return false };
        let s = g.recorder.summary();
        let c = self.core.counters();
        let next = StatusFacts {
            refresh_hz: self.core.pacer.refresh_hz(),
            present: format!("{:?}", g.surface.present_mode()),
            latency: format!("{:?}", self.core.pacer.mode()),
            cpu_p50_ms: s.cpu_p50.as_secs_f64() * 1000.0,
            cpu_p99_ms: s.cpu_p99.as_secs_f64() * 1000.0,
            cpu_samples: s.presented,
            presented: c.presents + upcoming,
            skipped: c.skipped,
            backend: g.backend.clone(),
            cold_frames: g.cold_frames,
            cold_max_ms: g.cold_max.as_secs_f64() * 1000.0,
            last_draws: g.last.draw_calls,
            last_bytes: g.last.upload_bytes,
        };
        let changed = next != self.facts;
        self.facts = next;
        changed
    }

    /// Apply effects and move the app's damage into the loop core.
    fn apply(&mut self, fx: Vec<Effect>, event_loop: Option<&ActiveEventLoop>) {
        for e in fx {
            match e {
                Effect::Net(cmd) => self.net.send(cmd),
                #[cfg(not(target_arch = "wasm32"))]
                Effect::OpenProfile(profile) => {
                    let result =
                        std::env::current_exe()
                            .map_err(|e| e.to_string())
                            .and_then(|exe| {
                                launch_profile_window(
                                    exe,
                                    profile.clone(),
                                    self.opts.profile_environment.clone(),
                                    self.proxy.clone(),
                                )
                            });
                    if let Err(error) = result {
                        let _ = self.app.update(UiEvent::Notice(format!(
                            "Could not open profile {profile}: {error}"
                        )));
                    }
                }
                #[cfg(target_arch = "wasm32")]
                Effect::OpenProfile(_) => {
                    let _ = self.app.update(UiEvent::Notice(
                        "Profile switching requires a native desktop client.".into(),
                    ));
                }
                // Desktop: exit. Browser: a tab does not close itself, so detach
                // returns to the landing state (`detach`); either way the daemon
                // is sent nothing and its sessions keep running.
                #[cfg(not(target_arch = "wasm32"))]
                Effect::Quit => {
                    if let Some(el) = event_loop {
                        el.exit();
                    }
                }
                #[cfg(target_arch = "wasm32")]
                Effect::Quit => {
                    self.layout_frozen = true;
                    crate::web::detach(self.opts.web.as_ref().map(|w| w.origin.as_str()));
                }
                Effect::CycleLatency => {
                    let next = match self.core.pacer.mode() {
                        LatencyMode::LowLatency => LatencyMode::Balanced,
                        LatencyMode::Balanced => LatencyMode::PowerSaver,
                        LatencyMode::PowerSaver => LatencyMode::LowLatency,
                    };
                    self.set_latency(next);
                    self.app.note_latency(next);
                }
                #[cfg(not(target_arch = "wasm32"))]
                Effect::ToggleRecorder => self.toggle_recorder(event_loop),
                #[cfg(target_arch = "wasm32")]
                Effect::ToggleRecorder => {
                    let fx = self.app.update(UiEvent::Notice(
                        "GUI recording is available in the desktop client".into(),
                    ));
                    self.apply(fx, event_loop);
                }
                Effect::SetLatency(mode) => self.set_latency(mode),
                Effect::SetOptionAsMeta(on) => self.keys.set_option_as_meta(on),
                Effect::PersistConfig { cfg, edited } => self.save_config(&cfg, edited),
                Effect::PersistSetupProgress(cfg) => self.save_setup_progress(&cfg),
                Effect::Cursor(c) => {
                    if let Some(g) = &self.gfx {
                        g.window.set_cursor(keys::cursor(c));
                    }
                }
                Effect::SetFontPx(px) => {
                    let cell = self.gfx.as_mut().map(|g| {
                        g.view.set_font_px(&mut g.text, px);
                        g.view.cell_size(&mut g.text)
                    });
                    if let Some((w, h)) = cell {
                        let fx = self.app.update(UiEvent::CellSize { w, h });
                        self.apply(fx, event_loop);
                    }
                }
                Effect::SetFontFamily(family) => {
                    let cell = self.gfx.as_mut().and_then(|g| {
                        g.text.set_monospace_family(&family).then(|| {
                            g.view.set_font_px(&mut g.text, self.app.mono_px);
                            g.view.cell_size(&mut g.text)
                        })
                    });
                    if let Some((w, h)) = cell {
                        let fx = self.app.update(UiEvent::CellSize { w, h });
                        self.apply(fx, event_loop);
                    }
                }
                Effect::LoadSystemFonts => self.load_system_fonts(event_loop),
                Effect::ReadClipboard => self.read_clipboard(event_loop),
                Effect::WriteClipboard(text) => self.write_clipboard(text),
                Effect::OpenUrl(url) => self.open_url(&url, event_loop),
                Effect::LoadHelp => self.load_help(),
                Effect::PairDecision(accept) => self.pair_decision(accept),
                Effect::PersistSession(doc) => self.save_session(&doc),
                #[cfg(not(target_arch = "wasm32"))]
                Effect::Media(command) => {
                    match self.media_tx.try_send((command, std::time::Instant::now())) {
                        Ok(()) => {}
                        Err(std::sync::mpsc::TrySendError::Full(_)) => {
                            let fx = self
                                .app
                                .update(UiEvent::MediaSnapshot(Err("media worker is busy".into())));
                            self.apply(fx, event_loop);
                        }
                        Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                            let fx = self.app.update(UiEvent::MediaSnapshot(Err(
                                "media worker is unavailable".into(),
                            )));
                            self.apply(fx, event_loop);
                        }
                    }
                }
                #[cfg(target_arch = "wasm32")]
                Effect::Media(_) => {
                    let fx = self.app.update(UiEvent::MediaSnapshot(Err(
                        "native media controls are unavailable in the browser".into(),
                    )));
                    self.apply(fx, event_loop);
                }
                #[cfg(not(target_arch = "wasm32"))]
                Effect::LoadReplay { token, cast } => self.load_replay(token, cast, event_loop),
                #[cfg(not(target_arch = "wasm32"))]
                Effect::ExportCast(cast) => self.export_cast(cast, event_loop),
                // The app refuses both before it asks (recordings are files on
                // the desktop); this keeps the match total on the browser.
                #[cfg(target_arch = "wasm32")]
                Effect::LoadReplay { .. } | Effect::ExportCast(_) => {
                    let fx = self.app.update(UiEvent::Notice(
                        "Replay and cast export need the native desktop client.".into(),
                    ));
                    self.apply(fx, event_loop);
                }
            }
        }
        let (d, urgent) = self.app.take_damage();
        #[cfg(any(
            target_arch = "wasm32",
            all(
                feature = "a11y",
                not(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))
            )
        ))]
        {
            self.a11y_sync.mark(&d);
        }
        self.core.merge(d, urgent);
        self.core.overlays = self.app.overlays();
        self.sync_ime();
        self.sync_window_title();
    }

    /// Return the cast captured from the selected pane at invocation on a
    /// worker, preserving the replay request's asynchronous answer path.
    #[cfg(not(target_arch = "wasm32"))]
    fn load_replay(
        &mut self,
        token: u64,
        cast: Box<crate::surfaces::replay::Cast>,
        event_loop: Option<&ActiveEventLoop>,
    ) {
        let proxy = self.proxy.clone();
        let spawned = std::thread::Builder::new()
            .name("thegn-replay".into())
            .spawn(move || {
                // The cast already contains the chosen pane's snapshot; this
                // worker never consults focus or reads a recording file.
                let _ = proxy.send_event(UserEvent::ReplayLoaded {
                    token,
                    result: Ok(cast),
                });
            });
        if let Err(error) = spawned {
            let fx = self.app.update(UiEvent::ReplayLoaded {
                token,
                result: Err(format!("Replay: could not start the reader: {error}")),
            });
            self.apply(fx, event_loop);
        }
    }

    /// Write an exported cast on a worker (owner-only, atomic, in the
    /// recordings directory); the outcome returns as [`UserEvent::CastExported`].
    /// `cast` was captured from the selected pane or the open replay before
    /// this worker started, so focus changes cannot change its contents.
    #[cfg(not(target_arch = "wasm32"))]
    fn export_cast(
        &mut self,
        cast: std::sync::Arc<crate::surfaces::replay::Cast>,
        event_loop: Option<&ActiveEventLoop>,
    ) {
        let proxy = self.proxy.clone();
        let spawned = std::thread::Builder::new()
            .name("thegn-gui-cast".into())
            .spawn(move || {
                let result = export_message(cast);
                // best-effort: the loop is gone only while the app exits.
                let _ = proxy.send_event(UserEvent::CastExported(result));
            });
        if let Err(error) = spawned {
            let fx = self.app.update(UiEvent::CastExported(Err(format!(
                "Export failed: could not start the writer: {error}"
            ))));
            self.apply(fx, event_loop);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn toggle_recorder(&mut self, event_loop: Option<&ActiveEventLoop>) {
        let notice = if let Some(g) = self.gfx.as_mut() {
            if let Some(recorder) = g.cast_recorder.take() {
                g.view.set_recording_capture(false);
                if !recorder.has_frames() {
                    let path = recorder.path().display().to_string();
                    match recorder.abort() {
                        Ok(()) => {
                            "GUI recording stopped before a frame was presented; empty cast removed"
                                .to_string()
                        }
                        Err((_, error)) => format!(
                            "GUI recording stopped before a frame was presented; could not remove {path}: {error}"
                        ),
                    }
                } else {
                    match recorder.finish() {
                        Ok(path) => format!("GUI recording saved: {}", path.display()),
                        Err((path, error)) => {
                            let cleanup = std::fs::remove_file(&path)
                                .err()
                                .map(|e| {
                                    format!("; partial cast remains at {}: {e}", path.display())
                                })
                                .unwrap_or_else(|| "; partial cast removed".to_string());
                            format!("GUI recording finalization failed: {error}{cleanup}")
                        }
                    }
                }
            } else {
                match recorder::Recorder::start(&self.app) {
                    Ok((recorder, _path)) => {
                        g.view.set_recording_capture(true);
                        // Trace the complete retained scene once so the first
                        // cast frame includes the exact visible chrome and
                        // any overlay already open.
                        g.view.full(
                            &self.app,
                            &self.facts,
                            &mut g.text,
                            &mut g.atlas,
                            &mut g.scene,
                        );
                        g.cast_recorder = Some(recorder);
                        "GUI recording started".to_string()
                    }
                    Err(error) => error,
                }
            }
        } else {
            "GUI recording unavailable before the native window is ready".to_string()
        };
        let fx = self.app.update(UiEvent::RecorderNotice(notice));
        self.apply(fx, event_loop);
    }

    /// Show the focused pane's title on the window, sending it only on a change.
    fn sync_window_title(&mut self) {
        let Some(gfx) = &self.gfx else { return };
        let title = self
            .app
            .focused()
            .map(|pane| format!("{} — thegn", pane.display_title()))
            .unwrap_or_else(|| "thegn".to_string());
        if let Some(title) = self.window_title.take_if_changed(title) {
            gfx.window.set_title(title);
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn sync_a11y(&mut self, now: Instant) {
        if !self.a11y_sync.take_due(now) {
            return;
        }
        let hit_map = self.app.hit_map();
        let map = hit_map.lock().clone();
        let next = crate::a11y::Tree::from_app(&self.app, &map);
        let diff = next.diff(&self.a11y_tree);
        if !diff.is_empty
            && let Some(adapter) = &mut self.a11y
            && let Err(error) = adapter.update(&next, &diff, self.proxy.clone())
        {
            log::warn!("could not update browser accessibility tree: {error:?}");
        }
        self.a11y_tree = next;
    }

    /// Desktop: hand the screen reader the current tree when it differs from
    /// the last one sent. Skipped entirely (the neutral tree is not even
    /// built) while no assistive technology is connected.
    #[cfg(all(
        feature = "a11y",
        not(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))
    ))]
    fn sync_a11y(&mut self, now: Instant) {
        let dirty = self.a11y_sync.take_due(now);
        let Some(native) = self
            .a11y_native
            .as_mut()
            .filter(|native| native.is_active())
        else {
            return;
        };
        if !dirty {
            return;
        }
        let map = self.app.hit_map().lock().clone();
        native.publish(crate::a11y::Tree::from_app(&self.app, &map));
    }

    /// Desktop: one accessibility adapter event.
    #[cfg(all(
        feature = "a11y",
        not(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))
    ))]
    fn a11y_event(&mut self, event: accesskit_winit::Event, event_loop: &ActiveEventLoop) {
        use accesskit_winit::WindowEvent as A11yEvent;
        match event.window_event {
            A11yEvent::InitialTreeRequested => {
                if let Some(native) = &mut self.a11y_native {
                    native.activate();
                }
                // Controls are named from the text the painter draws, so the
                // view repaints once with names on; the tree goes out now
                // (the adapter wants it at once) and again with the names.
                if let Some(gfx) = &mut self.gfx {
                    gfx.view.set_a11y_names(true);
                }
                self.core.geometry();
                self.a11y_sync.force();
                self.sync_a11y(Instant::now());
            }
            A11yEvent::ActionRequested(request) => {
                let map = self.app.hit_map().lock().clone();
                let tree = crate::a11y::Tree::from_app(&self.app, &map);
                if let Some((id, action)) = crate::a11y::native::action_for_request(&tree, &request)
                {
                    let effects = if action == accesskit::Action::Focus {
                        tree.focus(id, &mut self.app)
                    } else {
                        tree.activate(id, &mut self.app)
                    };
                    self.apply(effects, Some(event_loop));
                }
            }
            A11yEvent::AccessibilityDeactivated => {
                if let Some(native) = &mut self.a11y_native {
                    native.deactivate();
                }
                if let Some(gfx) = &mut self.gfx {
                    gfx.view.set_a11y_names(false);
                }
            }
        }
    }

    fn update(&mut self, ev: UiEvent, event_loop: &ActiveEventLoop) {
        let fx = self.app.update(ev);
        self.apply(fx, Some(event_loop));
    }

    fn update_no_loop(&mut self, ev: UiEvent) {
        let fx = self.app.update(ev);
        self.apply(fx, None);
    }

    /// Deliver the pairing confirmation's answer to the waiting driver.
    #[cfg(target_arch = "wasm32")]
    fn pair_decision(&mut self, accept: bool) {
        // The driver is gone only while the page unloads.
        if let Some(reply) = self.pair_reply.take()
            && reply.send(accept).is_err()
        {
            log::debug!("pairing answer dropped: the driver has gone");
        }
    }

    /// Desktop never pairs (it talks to the local unix socket).
    #[cfg(not(target_arch = "wasm32"))]
    fn pair_decision(&mut self, accept: bool) {
        log::debug!("pairing answer {accept} ignored: no pairing on the desktop");
    }

    /// Ask for the clipboard's text. The read happens off the loop (the
    /// `thegn-gui-clip` worker, or the browser's promise) and answers with
    /// [`UserEvent::Paste`]; the loop only keeps the request's deadline.
    fn read_clipboard(&mut self, event_loop: Option<&ActiveEventLoop>) {
        let id = match self.clip.begin(Instant::now()) {
            Begin::Send(id) => id,
            Begin::Busy => {
                let fx = self.app.update(UiEvent::Notice(
                    "paste: still waiting for the clipboard".into(),
                ));
                self.apply(fx, event_loop);
                return;
            }
        };
        #[cfg(not(any(target_arch = "wasm32", target_os = "ios")))]
        match &self.clip_thread {
            Some(t) => t.read(id),
            None => {
                self.clip.finish(id);
                let fx = self
                    .app
                    .update(UiEvent::Notice("paste: clipboard unavailable".into()));
                self.apply(fx, event_loop);
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            // `navigator.clipboard.readText()` needs the user gesture that
            // triggered the paste; a refusal becomes a status message.
            let proxy = self.proxy.clone();
            wasm_bindgen_futures::spawn_local(async move {
                let result = crate::web::read_clipboard().await;
                // best-effort: the loop is gone only while the page unloads.
                let _ = proxy.send_event(UserEvent::Paste { id, result });
            });
            let _ = event_loop;
        }
        #[cfg(target_os = "ios")]
        {
            self.clip.finish(id);
            let fx = self
                .app
                .update(UiEvent::Notice("paste: clipboard unavailable".into()));
            self.apply(fx, event_loop);
        }
    }

    /// Start the installed-font scan once, on a worker. The loop never waits
    /// for it: the worker answers through the event-loop proxy, which wakes
    /// the loop, so there is no timer and no polling.
    #[cfg(not(target_arch = "wasm32"))]
    fn start_font_scan(&mut self) {
        if std::mem::replace(&mut self.font_scan_started, true) {
            return;
        }
        let proxy = self.proxy.clone();
        // TODO(qos): declare a Utility thread class once `platform::qos` moves
        // to a leaf crate the GUI can link (as `net_native.rs`).
        let spawned = std::thread::Builder::new()
            .name("thegn-gui-fonts".into())
            .spawn(move || {
                let scanned = std::panic::catch_unwind(thegn_gfx::SystemFonts::scan)
                    .ok()
                    .map(Box::new);
                // best-effort: the loop is gone only while the app exits.
                let _ = proxy.send_event(UserEvent::SystemFonts(scanned));
            });
        if let Err(error) = spawned {
            log::error!("could not start the font scan: {error}");
            self.font_scan_started = false;
            let _ = self.proxy.send_event(UserEvent::SystemFonts(None));
        }
    }

    /// The font picker (or a saved family) needs the installed fonts. The
    /// browser has none to scan: its catalog is already complete.
    fn load_system_fonts(&mut self, event_loop: Option<&ActiveEventLoop>) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = event_loop;
            self.start_font_scan();
        }
        #[cfg(target_arch = "wasm32")]
        if let Some(g) = self.gfx.as_mut() {
            let families = g.text.monospace_families();
            let selected = g.text.monospace_family().to_string();
            let fx = self
                .app
                .update(UiEvent::SystemFontsReady { families, selected });
            self.apply(fx, event_loop);
        }
    }

    /// The scan answered: merge the installed fonts, re-apply the saved
    /// family now that it can resolve, and tell the app.
    #[cfg(not(target_arch = "wasm32"))]
    fn system_fonts_ready(
        &mut self,
        scanned: Option<Box<thegn_gfx::SystemFonts>>,
        event_loop: &ActiveEventLoop,
    ) {
        let Some(g) = self.gfx.as_mut() else {
            // No window to draw with (a suspended mobile surface): allow a
            // later request to scan again.
            self.font_scan_started = false;
            return;
        };
        match scanned {
            Some(fonts) => g.text.install_system_fonts(*fonts),
            None => {
                self.app.notice = Some("installed fonts are unavailable".into());
            }
        }
        let saved = self
            .app
            .surfaces
            .prefs
            .font_family
            .clone()
            .or_else(|| self.opts.config.font_family.clone());
        let mut cell = None;
        if let Some(family) = saved.as_deref()
            && g.text.monospace_family() != family
            && g.text.set_monospace_family(family)
        {
            g.view.set_font_px(&mut g.text, self.app.mono_px);
            cell = Some(g.view.cell_size(&mut g.text));
        }
        let families = g.text.monospace_families();
        let selected = g.text.monospace_family().to_string();
        self.update(UiEvent::SystemFontsReady { families, selected }, event_loop);
        if let Some((w, h)) = cell {
            self.update(UiEvent::CellSize { w, h }, event_loop);
        }
    }

    /// Fetch the help pages the browser bundle does not embed (`help-pages.txt`
    /// beside the page). The desktop client embeds them all and never asks.
    #[cfg(target_arch = "wasm32")]
    fn load_help(&mut self) {
        let proxy = self.proxy.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let result = crate::web::fetch_help().await;
            // best-effort: the loop is gone only while the page unloads.
            let _ = proxy.send_event(UserEvent::HelpPages(result));
        });
    }

    /// The desktop client embeds every page: nothing to fetch.
    #[cfg(not(target_arch = "wasm32"))]
    fn load_help(&mut self) {}

    /// Set the system clipboard (a user copy or an allowed OSC 52 store).
    fn write_clipboard(&mut self, text: String) {
        #[cfg(not(any(target_arch = "wasm32", target_os = "ios")))]
        {
            // The worker posts the outcome notice; a missing or dead worker
            // is an error the user must see, not a silent drop.
            let written = self.clip_thread.as_ref().is_some_and(|t| t.write(text));
            if let Some(notice) = clipboard::write_dispatch_notice(written) {
                // Through the event loop so it takes the `UiEvent::Notice` path
                // (dedupe reset, status-bar damage, toast) like a worker result.
                // best-effort: the loop is gone only while exiting.
                let _ = self.proxy.send_event(UserEvent::Notice(notice));
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            // The copy keystroke is the user gesture the browser wants.
            let proxy = self.proxy.clone();
            wasm_bindgen_futures::spawn_local(async move {
                let chars = text.chars().count();
                let result = outbound::write_clipboard(&text)
                    .await
                    .map_err(|e| e.to_string());
                // best-effort: the loop is gone only while the page unloads.
                let _ = proxy.send_event(UserEvent::Notice(clipboard::write_notice(result, chars)));
            });
        }
        #[cfg(target_os = "ios")]
        {
            let _ = text;
            self.app.notice = Some("copy: clipboard unavailable".into());
        }
    }

    /// Open a link the app vetted; a launcher failure becomes a notice.
    fn open_url(&mut self, url: &str, event_loop: Option<&ActiveEventLoop>) {
        if let Err(e) = outbound::open_url(url) {
            let fx = self.app.update(UiEvent::Notice(format!("open link: {e}")));
            self.apply(fx, event_loop);
        }
    }

    fn flush_key(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(ev) = self.keys.flush_event() {
            self.update(ev, event_loop);
        }
    }

    fn drain_net(&mut self, event_loop: &ActiveEventLoop) {
        self.waker.pending.store(false, Ordering::Release);
        let events: Vec<NetEvent> = self
            .inbox
            .as_ref()
            .map(|rx| rx.try_iter().collect())
            .unwrap_or_default();
        for ev in events {
            #[cfg(target_arch = "wasm32")]
            if matches!(ev, NetEvent::Unauthorized)
                && let Some(w) = &self.opts.web
            {
                crate::web::forget_token(&w.origin);
                self.layout_frozen = true;
            }
            #[cfg(target_arch = "wasm32")]
            self.restore_gate.observe(&ev);
            self.update(UiEvent::Net(ev), event_loop);
            #[cfg(target_arch = "wasm32")]
            self.restore_web_when_ready(event_loop);
        }
        self.update(
            UiEvent::PaneOutput {
                now: Instant::now(),
            },
            event_loop,
        );
    }

    #[cfg(target_arch = "wasm32")]
    fn restore_web_when_ready(&mut self, event_loop: &ActiveEventLoop) {
        if !self.restore_gate.ready() {
            return;
        }
        let Some(doc) = self.restore_doc.take() else {
            return;
        };
        let (fx, dropped) = self.app.restore_session_for_sessions(&doc);
        self.apply(fx, Some(event_loop));
        if let Some(notice) = crate::app::layout_restore::dropped_notice(dropped) {
            let fx = self.app.update(UiEvent::Notice(notice));
            self.apply(fx, Some(event_loop));
        }
    }

    /// Remember where the window was (desktop), for the next start.
    #[cfg(not(target_arch = "wasm32"))]
    fn save_window_geometry(&self) {
        let (Some(path), Some(g)) = (&self.opts.window_file, &self.gfx) else {
            return;
        };
        let mut store = self.opts.window_store.clone();
        let monitor = g.window.current_monitor();
        let key = monitor
            .as_ref()
            .map(window::display_key)
            .unwrap_or_else(|| "default".into());
        store.set(key, WindowGeometry::of(&g.window));
        let json = store.to_json();
        if let Err(e) = files::write_atomic(path, &json) {
            log::warn!(
                "could not save the window geometry to {}: {e}",
                path.display()
            );
        }
    }

    /// Enable the IME only while a text target has focus, and tell it where
    /// the caret is so its candidate window opens there.
    fn sync_ime(&mut self) {
        let Some(g) = &self.gfx else { return };
        let target = self.app.ime_target();
        let mobile_focused =
            !cfg!(any(target_os = "ios", target_os = "android")) || self.app.window_focused;
        let allowed = mobile_focused
            && (target != ImeTarget::Nowhere
                || (cfg!(any(target_os = "ios", target_os = "android"))
                    && self.app.touch_accessory_visible()));
        if allowed != self.ime.allowed {
            g.window.set_ime_allowed(allowed);
            self.ime = ImeState {
                allowed,
                area: None,
            };
        }
        if allowed {
            let area = self.app.ime_cursor_area();
            if area != self.ime.area {
                if let Some((x, y, w, h)) = area {
                    g.window.set_ime_cursor_area(
                        winit::dpi::PhysicalPosition::new(f64::from(x), f64::from(y)),
                        winit::dpi::PhysicalSize::new(f64::from(w), f64::from(h)),
                    );
                }
                self.ime.area = area;
            }
        }
        #[cfg(target_arch = "wasm32")]
        if let Some(input) = &self.web_ime {
            if let Some(canvas) = g.window.canvas() {
                input.attach_to_canvas(&canvas);
                let was_focused = input.is_focused();
                input.sync(
                    target,
                    self.app.ime_cursor_area(),
                    g.window.scale_factor() as f32,
                    self.app.ime_target_ready(),
                );
                if was_focused && !allowed {
                    let _ = canvas.focus();
                }
            } else {
                input.sync(
                    target,
                    self.app.ime_cursor_area(),
                    g.window.scale_factor() as f32,
                    self.app.ime_target_ready(),
                );
            }
        }
    }

    fn shutdown(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(mut t) = self.net_thread.take() {
            t.shutdown();
        }
        #[cfg(target_arch = "wasm32")]
        self.net.send(crate::net::NetCmd::Shutdown);
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn launch_profile_window(
    exe: std::path::PathBuf,
    profile: String,
    environment: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    proxy: winit::event_loop::EventLoopProxy<UserEvent>,
) -> Result<(), String> {
    use std::io::Read;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let ready_file = std::env::temp_dir().join(format!(
        "thegn-gui-profile-ready-{}-{nonce}",
        std::process::id()
    ));
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&ready_file)
        .map_err(|error| format!("could not prepare startup handshake: {error}"))?;

    let mut command = std::process::Command::new(exe);
    command
        .arg("--profile")
        .arg(&profile)
        .env_clear()
        .env(crate::cli::PROFILE_READY_FILE_ENV, &ready_file);
    for (key, value) in environment {
        if key != "THEGN_PROFILE"
            && key != "THEGN_CONTROL_SOCKET"
            && key != crate::cli::PROFILE_READY_FILE_ENV
        {
            command.env(key, value);
        }
    }
    command.stderr(std::process::Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let _ = std::fs::remove_file(&ready_file);
            return Err(error.to_string());
        }
    };
    let mut stderr = child.stderr.take().expect("piped child stderr");
    let (stderr_tx, stderr_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        const MAX_STARTUP_DIAGNOSTICS: usize = 16 * 1024;
        let mut output = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            match stderr.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    let remaining = MAX_STARTUP_DIAGNOSTICS.saturating_sub(output.len());
                    output.extend_from_slice(&chunk[..read.min(remaining)]);
                }
            }
        }
        let output = String::from_utf8_lossy(&output).into_owned();
        let _ = stderr_tx.send(output);
    });

    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(30);
        let startup_error = loop {
            if std::fs::read(&ready_file).is_ok_and(|contents| contents == b"ready") {
                let _ = std::fs::remove_file(&ready_file);
                let _ = child.wait();
                return;
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    break Some(format!(
                        "Profile {profile} exited before its window was ready ({status})."
                    ));
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Some(format!(
                        "Profile {profile} did not open a window within 30 seconds; startup was stopped."
                    ));
                }
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Some(format!(
                        "Could not check profile {profile} startup ({error}); startup was stopped."
                    ));
                }
            }
        };
        let _ = std::fs::remove_file(ready_file);
        if let Some(message) = startup_error {
            let detail = stderr_rx
                .recv_timeout(Duration::from_millis(500))
                .unwrap_or_default();
            let detail = detail.trim();
            let message = if detail.is_empty() {
                message
            } else {
                format!("{message} {detail}")
            };
            let _ = proxy.send_event(UserEvent::ProfileStartupFailed(message));
        }
    });
    Ok(())
}

impl ApplicationHandler<UserEvent> for Shell {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.was_suspended {
            // The app loop may have been parked long enough for the transport
            // to lose its socket. Refresh asks the client to re-list every
            // held topic; reconnecting streams also resubscribe with snapshots.
            self.net.send(crate::net::NetCmd::Refresh);
            self.was_suspended = false;
        }
        if !self.window_requested {
            self.window_requested = true;
            if let Err(e) = self.init_gfx(event_loop) {
                log::error!("GPU setup failed: {e}");
                #[cfg(target_arch = "wasm32")]
                crate::web::fatal(&format!("GPU setup failed: {e}"));
                event_loop.exit();
            } else {
                #[cfg(not(target_arch = "wasm32"))]
                if let Err(error) = crate::cli::signal_profile_ready() {
                    log::error!("profile startup readiness signal failed: {error}");
                    event_loop.exit();
                }
            }
        }
    }

    fn suspended(&mut self, _event_loop: &ActiveEventLoop) {
        #[cfg(any(target_os = "ios", target_os = "android"))]
        {
            // Mobile surfaces and GPU devices are not valid across an OS
            // background transition. Keep app and transport state, then
            // rebuild the surface and request a fresh snapshot on resume.
            self.gfx = None;
            self.touch = crate::platform_touch::TouchRecognizer::default();
            self.keys.reset();
            self.app.set_mods(self.keys.mods());
            let _ = self.app.update(UiEvent::Focused(false));
            self.ime = ImeState::default();
            self.window_title = TitleCache::default();
            self.core.pacer.set_visibility(Visibility::Hidden);
            self.window_requested = false;
            self.was_suspended = true;
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Wake => self.drain_net(event_loop),
            UserEvent::Paste { id, result } => {
                // An answer to a read we already gave up on is dropped.
                if self.clip.finish(id) {
                    let ev = match result {
                        Ok(t) => UiEvent::Paste(t),
                        Err(e) => UiEvent::Notice(format!("paste refused: {e}")),
                    };
                    self.update(ev, event_loop);
                }
            }
            UserEvent::Notice(n) => self.update(UiEvent::Notice(n), event_loop),
            #[cfg(not(target_arch = "wasm32"))]
            UserEvent::SystemFonts(scanned) => self.system_fonts_ready(scanned, event_loop),
            #[cfg(not(target_arch = "wasm32"))]
            UserEvent::ReplayLoaded { token, result } => {
                self.update(UiEvent::ReplayLoaded { token, result }, event_loop)
            }
            #[cfg(not(target_arch = "wasm32"))]
            UserEvent::CastExported(result) => {
                self.update(UiEvent::CastExported(result), event_loop)
            }
            #[cfg(not(target_arch = "wasm32"))]
            UserEvent::ProfileStartupFailed(n) => self.update(UiEvent::Notice(n), event_loop),
            UserEvent::MediaSnapshot(result) => {
                self.update(UiEvent::MediaSnapshot(result), event_loop)
            }
            UserEvent::HelpPages(result) => self.update(UiEvent::HelpPages(result), event_loop),
            // `about_to_wait` re-reads the pacer's deadline; no redraw needed.
            UserEvent::OnBattery(on) => self.core.pacer.set_on_battery(on),
            #[cfg(target_arch = "wasm32")]
            UserEvent::ImePreedit { session, text }
                if self.web_ime.as_ref().is_some_and(|input| {
                    crate::web_ime::accepts_session(input.session(), session)
                }) =>
            {
                self.update(
                    UiEvent::ImePreedit {
                        cursor: Some((text.len(), text.len())),
                        text,
                    },
                    event_loop,
                )
            }
            #[cfg(target_arch = "wasm32")]
            UserEvent::ImeCommit { session, text }
                if self.web_ime.as_ref().is_some_and(|input| {
                    crate::web_ime::accepts_session(input.session(), session)
                }) =>
            {
                self.update(UiEvent::Ime(text), event_loop)
            }
            #[cfg(target_arch = "wasm32")]
            UserEvent::ImeCancel { session }
                if self.web_ime.as_ref().is_some_and(|input| {
                    crate::web_ime::accepts_session(input.session(), session)
                }) =>
            {
                self.update(
                    UiEvent::ImePreedit {
                        text: String::new(),
                        cursor: None,
                    },
                    event_loop,
                )
            }
            #[cfg(target_arch = "wasm32")]
            UserEvent::ImePreedit { .. }
            | UserEvent::ImeCommit { .. }
            | UserEvent::ImeCancel { .. } => {}
            #[cfg(target_arch = "wasm32")]
            UserEvent::A11yActivate(id) => {
                let effects = self.a11y_tree.activate(id, &mut self.app);
                self.apply(effects, Some(event_loop));
            }
            // A request published before a modal opened is stale.
            #[cfg(target_arch = "wasm32")]
            UserEvent::A11ySidebarMove(_) if !self.app.a11y_not_behind_modal() => {}
            #[cfg(target_arch = "wasm32")]
            UserEvent::A11ySidebarMove(direction) => {
                let mut effects = self.app.update(crate::app::UiEvent::Action(
                    crate::actions::UiAction::FocusSidebar,
                ));
                effects.extend(self.app.update(crate::app::UiEvent::Action(
                    crate::actions::UiAction::Sidebar(direction),
                )));
                self.apply(effects, Some(event_loop));
            }
            // A request published before a modal opened is stale.
            #[cfg(target_arch = "wasm32")]
            UserEvent::A11yFocusSidebar if !self.app.a11y_not_behind_modal() => {}
            #[cfg(target_arch = "wasm32")]
            UserEvent::A11yFocusSidebar => {
                let effects = self.app.update(crate::app::UiEvent::Action(
                    crate::actions::UiAction::FocusSidebar,
                ));
                self.apply(effects, Some(event_loop));
            }
            // A request published before a modal opened is stale.
            #[cfg(target_arch = "wasm32")]
            UserEvent::A11yFocusCenter if !self.app.a11y_not_behind_modal() => {}
            #[cfg(target_arch = "wasm32")]
            UserEvent::A11yFocusCenter => {
                let effects = self.app.update(crate::app::UiEvent::Action(
                    crate::actions::UiAction::FocusCenter,
                ));
                self.apply(effects, Some(event_loop));
            }
            #[cfg(all(
                feature = "a11y",
                not(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))
            ))]
            UserEvent::A11y(event) => self.a11y_event(event, event_loop),
            UserEvent::GfxReady => {
                #[cfg(target_arch = "wasm32")]
                {
                    let ready = self.pending_gfx.borrow_mut().take();
                    match ready {
                        Some(Ok(g)) => {
                            crate::web::page_status_clear();
                            self.gfx_ready(g);
                        }
                        Some(Err(e)) => {
                            crate::web::fatal(&format!("GPU setup failed: {e}"));
                            event_loop.exit();
                        }
                        None => {}
                    }
                }
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        // The adapter sees every window event before the app does.
        #[cfg(all(
            feature = "a11y",
            not(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))
        ))]
        if let (Some(gfx), Some(native)) = (&self.gfx, &mut self.a11y_native) {
            native.process_event(&gfx.window, &event);
        }
        // A key press waits for its (possibly late) modifiers; anything else
        // releases it first so ordering is kept.
        if !matches!(
            event,
            WindowEvent::KeyboardInput { .. } | WindowEvent::ModifiersChanged(_)
        ) {
            self.flush_key(event_loop);
        }
        match event {
            #[cfg(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))]
            WindowEvent::Touch(touch) => self.touch_event(&touch, event_loop),
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                if size.width == 0 || size.height == 0 {
                    self.core.pacer.set_visibility(Visibility::Hidden);
                    return;
                }
                if self.core.pacer.hidden() {
                    self.core.pacer.set_visibility(Visibility::Focused);
                }
                if let Some(g) = &mut self.gfx {
                    g.surface.resize(&g.gpu, size.width, size.height);
                }
                self.refresh_rate();
                self.update(
                    UiEvent::Resized {
                        width: size.width,
                        height: size.height,
                    },
                    event_loop,
                );
                self.core.geometry();
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                let s = scale_factor as f32;
                let cell = self.gfx.as_mut().map(|g| {
                    g.view.set_scale(&mut g.text, s);
                    g.view.cell_size(&mut g.text)
                });
                self.update(UiEvent::ScaleFactor(s), event_loop);
                if let Some((w, h)) = cell {
                    self.update(UiEvent::CellSize { w, h }, event_loop);
                }
                self.refresh_rate();
            }
            WindowEvent::Moved(_) => self.refresh_rate(),
            WindowEvent::Occluded(hidden) => {
                self.update(UiEvent::Visible(!hidden), event_loop);
                self.core.pacer.set_visibility(if hidden {
                    Visibility::Hidden
                } else {
                    Visibility::Focused
                });
                if !hidden {
                    self.core.geometry();
                }
            }
            WindowEvent::Focused(focused) => {
                #[cfg(target_arch = "wasm32")]
                if !focused
                    && self
                        .web_ime
                        .as_ref()
                        .is_some_and(|input| input.is_focused())
                    && web_sys::window()
                        .and_then(|window| window.document())
                        .is_some_and(|document| {
                            document.visibility_state() == web_sys::VisibilityState::Visible
                        })
                {
                    // Focusing the canvas child textarea blurs the canvas in
                    // winit, but the browser window and app remain active.
                    return;
                }
                if !focused {
                    self.keys.reset();
                    self.app.set_mods(self.keys.mods());
                    #[cfg(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))]
                    {
                        self.touch = crate::platform_touch::TouchRecognizer::default();
                    }
                }
                if !self.core.pacer.hidden() {
                    self.core.pacer.set_visibility(if focused {
                        Visibility::Focused
                    } else {
                        Visibility::Unfocused
                    });
                }
                if focused {
                    // Focus often follows a move to another monitor.
                    self.refresh_rate();
                }
                self.update(UiEvent::Focused(focused), event_loop);
            }
            WindowEvent::ModifiersChanged(m) => {
                let ready = self.keys.modifiers_event(keys::mods(m.state()));
                self.app.set_mods(self.keys.mods());
                if let Some(ev) = ready {
                    self.update(ev, event_loop);
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if event.state.is_pressed() {
                    // Output that follows within the echo window is the
                    // program answering this key: drawn at once.
                    self.core.key_pressed(Instant::now());
                }
                if let Some(ev) = keys::gate_key(&mut self.keys, &event) {
                    self.update(ev, event_loop);
                }
                self.app.set_mods(self.keys.mods());
            }
            WindowEvent::Ime(i) => {
                if let Some(e) = keys::ime(&i) {
                    self.update(e, event_loop);
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.update(
                    UiEvent::PointerMoved {
                        x: position.x as f32,
                        y: position.y as f32,
                    },
                    event_loop,
                );
            }
            WindowEvent::CursorLeft { .. } => self.update(UiEvent::PointerLeft, event_loop),
            WindowEvent::MouseInput { state, button, .. } => {
                if let Some(b) = keys::button(button) {
                    self.update(
                        UiEvent::Button {
                            button: b,
                            pressed: state.is_pressed(),
                        },
                        event_loop,
                    );
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let ev = match delta {
                    MouseScrollDelta::LineDelta(x, y) => UiEvent::Wheel {
                        dx: x,
                        dy: y,
                        pixels: false,
                    },
                    MouseScrollDelta::PixelDelta(p) => UiEvent::Wheel {
                        dx: p.x as f32,
                        dy: p.y as f32,
                        pixels: true,
                    },
                };
                self.update(ev, event_loop);
            }
            WindowEvent::RedrawRequested => {
                let now = Instant::now();
                let stale = self
                    .facts_at
                    .is_none_or(|t| now.duration_since(t) >= FACTS_EVERY);
                let refresh_status = stale && self.core.pending() && self.refresh_facts(1);
                if stale && self.core.pending() {
                    self.facts_at = Some(now);
                }
                let Some(g) = &mut self.gfx else { return };
                let before = self.core.counters().presents;
                {
                    let mut painter = FramePainter {
                        gfx: g,
                        app: &self.app,
                        facts: &self.facts,
                        refresh_status,
                        log_stats: self.opts.log_stats,
                        mode: self.core.pacer.mode(),
                    };
                    self.core.frame(now, &mut painter);
                }
                if let Some(why) = self.core.take_fatal() {
                    log::error!("{why}");
                    event_loop.exit();
                    return;
                }
                if let Some(notice) = self.core.take_notice() {
                    self.update(UiEvent::Notice(notice), event_loop);
                }
                #[cfg(not(target_arch = "wasm32"))]
                if take_setup_marker_after_present(
                    &mut self.setup_marker_pending,
                    before,
                    self.core.counters().presents,
                ) {
                    let prefs = self.app.prefs().clone();
                    self.save_setup_progress(&prefs);
                }
                if self.core.counters().presents > before && self.app.animating() {
                    self.update(UiEvent::FramePresented, event_loop);
                }
                #[cfg(not(target_arch = "wasm32"))]
                if self.core.counters().presents > before {
                    // Off (the only state outside the fixture): this is one
                    // `Option` check. On: a tree build per presented frame,
                    // and a write only when the dump changed.
                    if let Some(path) = &self.render_receipt {
                        let map = self.app.hit_map().lock().clone();
                        let dump = crate::a11y::Tree::from_app(&self.app, &map).dump();
                        if dump != self.render_receipt_last {
                            match files::write_private_atomic(path, &dump) {
                                Ok(()) => self.render_receipt_last = dump,
                                Err(error) => {
                                    log::warn!("could not write native render receipt: {error}");
                                }
                            }
                        }
                    }
                }
                #[cfg(not(target_arch = "wasm32"))]
                if let Some(notice) = self.gfx.as_mut().and_then(|g| g.recording_notice.take()) {
                    let fx = self.app.update(UiEvent::RecorderNotice(notice));
                    self.apply(fx, Some(event_loop));
                }
                #[cfg(any(
                    target_arch = "wasm32",
                    all(
                        feature = "a11y",
                        not(any(
                            target_arch = "wasm32",
                            target_os = "ios",
                            target_os = "android"
                        ))
                    )
                ))]
                self.sync_a11y(now);
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.flush_key(event_loop);
        self.recover_gpu(event_loop);
        if self.gfx.is_none() {
            event_loop.set_control_flow(ControlFlow::Wait);
            return;
        }
        let now = Instant::now();
        // App deadlines (a debounced git refresh, a bell flash) exist only
        // while pending.
        if self.app.next_deadline().is_some_and(|t| t <= now) {
            self.update(UiEvent::Deadline { now }, event_loop);
        }
        if self.clip.expire(now) {
            self.update(
                UiEvent::Notice("paste: the clipboard did not answer in time".into()),
                event_loop,
            );
        }
        #[cfg(any(
            target_arch = "wasm32",
            all(
                feature = "a11y",
                not(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))
            )
        ))]
        if self
            .a11y_sync
            .deadline()
            .is_some_and(|deadline| deadline <= now)
        {
            self.sync_a11y(now);
        }
        #[cfg(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))]
        let touch_due = {
            let at_ms = now
                .duration_since(self.touch_epoch)
                .as_millis()
                .min(u128::from(u64::MAX)) as u64;
            if let Some(gesture) = self.touch.tick(at_ms) {
                self.handle_touch_gesture(gesture, event_loop);
            }
            self.touch
                .next_deadline_ms()
                .map(|deadline| self.touch_epoch + std::time::Duration::from_millis(deadline))
        };
        // The only timers are those pending: the app's, the clipboard read's
        // and the pacer's (output coalescing, a present retry). With no
        // damage and none of those, the plan is to block.
        let deadlines = vec![
            self.app.next_deadline(),
            self.clip.deadline(),
            #[cfg(any(
                target_arch = "wasm32",
                all(
                    feature = "a11y",
                    not(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))
                )
            ))]
            self.a11y_sync.deadline(),
            #[cfg(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))]
            touch_due,
        ];
        let plan = self.core.wake_plan(now, deadlines);
        if plan.redraw
            && let Some(g) = &self.gfx
        {
            g.window.request_redraw();
        }
        event_loop.set_control_flow(plan.until.map_or(ControlFlow::Wait, wait_until));
    }

    fn exiting(&mut self, _: &ActiveEventLoop) {
        #[cfg(not(target_arch = "wasm32"))]
        self.save_window_geometry();
        self.shutdown();
        log::info!("loop counters {:?}", self.core.counters());
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn spawn_media_worker(
    proxy: EventLoopProxy<UserEvent>,
) -> std::sync::mpsc::SyncSender<(crate::app::MediaCommand, std::time::Instant)> {
    let (tx, rx) = std::sync::mpsc::sync_channel(8);
    if let Err(error) = std::thread::Builder::new()
        .name("thegn-gui-media".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ = proxy.send_event(UserEvent::MediaSnapshot(Err(format!(
                        "media worker runtime unavailable: {error}"
                    ))));
                    return;
                }
            };
            while let Ok((command, enqueued_at)) = rx.recv() {
                // `thegn_media`'s types stop here: the app sees the GUI's own.
                let result = runtime
                    .block_on(run_media_command(command, enqueued_at))
                    .map(|snapshot| {
                        snapshot
                            .as_ref()
                            .map(crate::surfaces::media::MediaSnapshot::from)
                    });
                let _ = proxy.send_event(UserEvent::MediaSnapshot(result));
            }
        })
    {
        log::error!("could not start media worker: {error}");
    }
    tx
}

#[cfg(not(target_arch = "wasm32"))]
async fn run_media_command(
    command: crate::app::MediaCommand,
    enqueued_at: std::time::Instant,
) -> Result<Option<thegn_media::MediaSnapshot>, String> {
    use crate::app::MediaCommand as Command;
    use std::time::Duration;
    use thegn_media::{BackendKind, ResolveOpts};

    let deadline = enqueued_at + thegn_media::MEDIA_OP_BUDGET;
    let remaining = || deadline.saturating_duration_since(std::time::Instant::now());
    let expired_before = |stage: &str| format!("media command expired before {stage}");
    // Tokio polls the inner future before checking a zero-duration timeout.
    // Refuse to start each provider stage once the enqueue-time budget is gone.
    if remaining().is_zero() {
        return Err(expired_before("player discovery"));
    }
    let client = tokio::time::timeout(
        remaining(),
        thegn_media::client_for(ResolveOpts {
            backend: BackendKind::Auto,
            players_priority: Vec::new(),
            mpv_socket: "/tmp/mpvsocket".into(),
            mpd_socket: "127.0.0.1:6600".into(),
            mpd_password: None,
            // The panel reads, then writes: a control acts on the player the
            // snapshot it shows came from.
            pin_controls: true,
        }),
    )
    .await
    .map_err(|_| expired_before("player discovery completed"))?
    .map_err(|error| error.to_string())?;
    if remaining().is_zero() {
        return Err(expired_before("player state read"));
    }
    let snapshot = tokio::time::timeout(
        remaining().min(thegn_media::MEDIA_READ_BUDGET),
        client.snapshot_with_caps(),
    )
    .await
    .map_err(|_| {
        if std::time::Instant::now() >= deadline {
            expired_before("player state read completed")
        } else {
            "player state read timed out".to_string()
        }
    })?
    .map_err(|error| error.to_string())?;
    if command == Command::Refresh {
        return Ok(snapshot);
    }
    let state = snapshot.as_ref().map(|snapshot| &snapshot.state);
    let caps = snapshot
        .as_ref()
        .map(|snapshot| snapshot.caps)
        .unwrap_or_default();

    // Do not let an expired queued command dispatch a write. Once a write is
    // submitted, cancellation cannot establish whether the provider applied it.
    if remaining().is_zero() {
        return Err(expired_before("player control dispatch"));
    }
    tokio::time::timeout(remaining(), async {
        if std::time::Instant::now() >= deadline {
            return Err(thegn_media::MediaError::Unavailable(
                "media command expired before player control dispatch".into(),
            ));
        }
        match command {
            Command::PlayPause => client.play_pause().await,
            Command::Next => match state {
                Some(state) if state.can_go_next => client.next().await,
                Some(_) => Err(thegn_media::MediaError::Unsupported(
                    "track navigation".into(),
                )),
                None => Err(thegn_media::MediaError::NoPlayer),
            },
            Command::Previous => match state {
                Some(state) if state.can_go_previous => client.previous().await,
                Some(_) => Err(thegn_media::MediaError::Unsupported(
                    "track navigation".into(),
                )),
                None => Err(thegn_media::MediaError::NoPlayer),
            },
            Command::ShuffleToggle => {
                if !caps.shuffle {
                    return Err(thegn_media::MediaError::Unsupported("shuffle".into()));
                }
                let Some(current) = state.and_then(|state| state.shuffle) else {
                    return Err(thegn_media::MediaError::Backend(
                        "shuffle state is unavailable".into(),
                    ));
                };
                client.set_shuffle(!current).await
            }
            Command::LoopCycle => {
                if !caps.loop_mode {
                    return Err(thegn_media::MediaError::Unsupported("repeat".into()));
                }
                let Some(current) = state.and_then(|state| state.loop_mode) else {
                    return Err(thegn_media::MediaError::Backend(
                        "repeat state is unavailable".into(),
                    ));
                };
                client.set_loop(current.cycle()).await
            }
            Command::VolumeUp | Command::VolumeDown => {
                if !caps.volume {
                    return Err(thegn_media::MediaError::Unsupported("volume".into()));
                }
                let delta = if command == Command::VolumeUp {
                    0.05
                } else {
                    -0.05
                };
                client.volume_step(delta).await
            }
            Command::SeekForward | Command::SeekBack => {
                if !caps.seek || !state.is_some_and(|state| state.can_seek) {
                    return Err(thegn_media::MediaError::Unsupported("seek".into()));
                }
                let seconds = if state.is_some_and(|state| state.kind.is_video()) {
                    30
                } else {
                    10
                };
                client
                    .seek(
                        Duration::from_secs(seconds),
                        command == Command::SeekForward,
                    )
                    .await
            }
            Command::ChapterNext => {
                if !caps.chapters {
                    return Err(thegn_media::MediaError::Unsupported("chapters".into()));
                }
                client.chapter_next().await
            }
            Command::ChapterPrev => {
                if !caps.chapters {
                    return Err(thegn_media::MediaError::Unsupported("chapters".into()));
                }
                client.chapter_prev().await
            }
            Command::Fullscreen => {
                if !caps.fullscreen {
                    return Err(thegn_media::MediaError::Unsupported("fullscreen".into()));
                }
                client.toggle_fullscreen().await
            }
            Command::ListPlayers | Command::ListPlaylists => Err(
                thegn_media::MediaError::Unsupported("media selection".into()),
            ),
            Command::Refresh => Ok(()),
        }
    })
    .await
    .map_err(|_| "player control timed out; command outcome is unknown".to_string())?
    .map_err(|error| error.to_string())?;
    if remaining().is_zero() {
        return Err(expired_before("post-control player refresh"));
    }
    tokio::time::timeout(
        remaining().min(thegn_media::MEDIA_READ_BUDGET),
        client.snapshot_with_caps(),
    )
    .await
    .map_err(|_| "player control succeeded, but refreshing the player timed out".to_string())?
    .map_err(|error| error.to_string())
}

/// Browser live mode: confirm (when the link names an unchosen origin),
/// redeem a pairing code if there is one, wait out operator approval, then run
/// the live driver over the browser transport.
#[cfg(target_arch = "wasm32")]
async fn web_live(
    web: crate::web::WebLive,
    cmds: futures::channel::mpsc::UnboundedReceiver<crate::net::NetCmd>,
    sink: NetSink,
    decision: futures::channel::oneshot::Receiver<bool>,
) {
    use crate::net::ConnState;
    use thegn_client::platform::TokenStanding;
    use thegn_client::{Client, Endpoint, ReconnectPolicy};
    let mut standing = TokenStanding::Approved;
    let token = match (&web.pair_code, &web.token) {
        (Some(code), _) => {
            if let Some(prompt) = &web.confirm {
                // The code stays unsent, and the origin unremembered, until the
                // user says yes. A vanished shell counts as no.
                let warnings = prompt
                    .warnings
                    .iter()
                    .map(|w| w.label().to_string())
                    .collect();
                sink.send(NetEvent::PairConfirm {
                    origin: prompt.origin.clone(),
                    warnings,
                });
                if !matches!(decision.await, Ok(true)) {
                    crate::web::strip_fragment();
                    log::info!("pairing with {} cancelled", prompt.origin);
                    sink.send(NetEvent::Conn(ConnState::Failed(format!(
                        "pairing with {} cancelled",
                        prompt.origin
                    ))));
                    return;
                }
            }
            match thegn_client::platform::pair(&web.origin, code, "browser").await {
                Ok(p) => {
                    crate::web::store_token(&web.origin, &p.token);
                    crate::web::strip_fragment();
                    if !p.approved {
                        // Keep the token: the daemon answers 401 until an operator approves it.
                        crate::web::mark_pending(&web.origin);
                        standing = TokenStanding::AwaitingApproval;
                    }
                    p.token
                }
                Err(e) => {
                    crate::web::strip_fragment();
                    let msg = format!(
                        "pairing with {} failed: {e} — open a new pairing link",
                        web.origin
                    );
                    log::error!("{msg}");
                    sink.send(NetEvent::Conn(ConnState::Failed(msg)));
                    return;
                }
            }
        }
        (None, Some(t)) => {
            if web.pending {
                standing = TokenStanding::AwaitingApproval;
            }
            t.clone()
        }
        (None, None) => {
            sink.send(NetEvent::Conn(ConnState::Failed(
                "no token: open a pairing link".into(),
            )));
            return;
        }
    };
    let client = match Endpoint::web(&web.origin, token).and_then(Client::connect) {
        Ok(c) => c.with_reconnect(ReconnectPolicy::default()),
        Err(e) => {
            sink.send(NetEvent::Conn(ConnState::Failed(format!(
                "{}: {e}",
                web.origin
            ))));
            return;
        }
    };
    if standing == TokenStanding::AwaitingApproval {
        await_approval(&client, &sink, &web.origin).await;
    }
    crate::live::run(client, cmds, sink, crate::live::Programs::remote()).await;
}

/// Poll with jittered backoff until the daemon accepts the token. A 401 while
/// the token is parked means "keep waiting", never "discard"; a network error
/// is reported and retried too.
#[cfg(target_arch = "wasm32")]
async fn await_approval(client: &thegn_client::Client, sink: &NetSink, origin: &str) {
    use crate::net::ConnState;
    use std::time::Duration;
    use thegn_client::ReconnectPolicy;
    use thegn_client::platform::{TokenStanding, classify_auth_failure, jitter_unit};
    let policy = ReconnectPolicy {
        base: Duration::from_secs(1),
        max: Duration::from_secs(10),
        max_attempts: None,
    };
    let mut attempt = 0u32;
    loop {
        match client.list_sessions().await {
            Ok(_) => {
                crate::web::clear_pending(origin);
                return;
            }
            Err(e) => match classify_auth_failure(&e, TokenStanding::AwaitingApproval) {
                Some(_) => sink.send(NetEvent::AwaitingApproval),
                None => sink.send(NetEvent::Conn(ConnState::Reconnecting(e.to_string()))),
            },
        }
        attempt = attempt.saturating_add(1);
        if let Some(delay) = policy.delay_jittered(attempt, jitter_unit()) {
            crate::platform::sleep(delay).await;
        }
    }
}

/// Browser: pick WebGPU or WebGL2 and say why (`#backend=webgpu|webgl`
/// forces one).
#[cfg(target_arch = "wasm32")]
async fn web_instance(pref: Option<String>) -> wgpu::Instance {
    let has_gpu = web_sys::window()
        .map(|w| js_sys::Reflect::has(&w.navigator(), &"gpu".into()).unwrap_or(false))
        .unwrap_or(false);
    let (use_webgpu, why) = match pref.as_deref() {
        Some("webgl") => (false, "forced by #backend=webgl".to_string()),
        Some("webgpu") => (true, "forced by #backend=webgpu".to_string()),
        _ if !has_gpu => (
            false,
            "navigator.gpu is absent (no WebGPU in this browser/context)".to_string(),
        ),
        _ => {
            if wgpu::util::is_browser_webgpu_supported().await {
                (
                    true,
                    "navigator.gpu present and requestAdapter() returned an adapter".to_string(),
                )
            } else {
                (
                    false,
                    "navigator.gpu present but requestAdapter() returned no adapter \
                     (WebGPU disabled by the browser, flags, blocklist or shields)"
                        .to_string(),
                )
            }
        }
    };
    log::info!(
        "wgpu backend: {} — {why}",
        if use_webgpu {
            "WebGPU"
        } else {
            "WebGL2 (fallback)"
        }
    );
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = if use_webgpu {
        wgpu::Backends::BROWSER_WEBGPU
    } else {
        wgpu::Backends::GL
    };
    wgpu::Instance::new(desc)
}

/// How this platform clocks redraws. Where the windowing system paces
/// `RedrawRequested` to the display (Wayland frame callbacks, the browser's
/// `requestAnimationFrame`), the redraw cycle is the frame clock and the
/// pacer only decides whether a frame is due. Elsewhere (X11, Windows, and
/// macOS, where winit 0.30's redraw is not display-linked) a timer wakes the
/// loop at the pacer's deadline.
fn frame_clock(event_loop: &ActiveEventLoop) -> FrameClock {
    let _ = event_loop;
    #[cfg(target_arch = "wasm32")]
    return FrameClock::Vsync;
    #[cfg(target_os = "linux")]
    {
        use winit::platform::wayland::ActiveEventLoopExtWayland;
        return if event_loop.is_wayland() {
            FrameClock::Vsync
        } else {
            FrameClock::Timer
        };
    }
    #[allow(unreachable_code)]
    FrameClock::Timer
}

/// `ControlFlow::WaitUntil` takes winit's `Instant`, which is `web_time`'s on
/// the web and std's natively — the same types `thegn_gfx::pacing` uses.
fn wait_until(t: Instant) -> ControlFlow {
    ControlFlow::WaitUntil(t)
}

/// Build the event loop and run the shell (blocks on the desktop; returns
/// immediately in the browser, where the page's event loop drives it).
pub fn run(opts: Options) -> Result<(), Box<dyn std::error::Error>> {
    let event_loop = EventLoop::<UserEvent>::with_user_event().build()?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let shell = Shell::new(opts, event_loop.create_proxy());
    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut shell = shell;
        event_loop.run_app(&mut shell)?;
    }
    #[cfg(target_arch = "wasm32")]
    {
        use winit::platform::web::EventLoopExtWebSys;
        event_loop.spawn_app(shell);
    }
    Ok(())
}

/// Build and run the native Android shell with the `AndroidApp` supplied by
/// the platform activity. Android requires this handle before winit creates
/// its event loop.
///
/// Returns when the shell asks to exit or `activity_destroyed` reports that
/// the activity is gone. winit 0.30 drops Android's destroy event, and until
/// this returns Android's UI thread stays blocked in `onDestroy`, so the loop
/// is pumped by hand and the activity checked after every pump.
#[cfg(target_os = "android")]
pub fn run_android(
    opts: Options,
    app: winit::platform::android::activity::AndroidApp,
    activity_destroyed: impl Fn() -> bool,
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::mobile::{Stop, drive};
    use winit::platform::android::EventLoopBuilderExtAndroid;
    use winit::platform::pump_events::{EventLoopExtPumpEvents, PumpStatus};

    // Without it the clipboard worker answers "clipboard unavailable".
    if let Err(e) = clipboard::android::init(app.vm_as_ptr(), app.activity_as_ptr()) {
        log::error!("could not reach the Android clipboard: {e}");
    }
    let mut builder = EventLoop::<UserEvent>::with_user_event();
    builder.with_android_app(app);
    let mut event_loop = builder.build()?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let mut shell = Shell::new(opts, event_loop.create_proxy());
    let stop = drive(
        &mut shell,
        // With no timeout this blocks exactly as `run_app` does.
        |shell| match event_loop.pump_app_events(None, shell) {
            PumpStatus::Exit(code) => Some(code),
            PumpStatus::Continue => None,
        },
        // Android takes the window away before it destroys the activity, so
        // there is nothing to check while a surface is live.
        |shell| shell.gfx.is_none() && activity_destroyed(),
    );
    match stop {
        Stop::Exit(0) => Ok(()),
        Stop::Exit(code) => Err(format!("event loop exit code {code}").into()),
        Stop::Destroyed => {
            log::info!("Android activity destroyed; stopping the shell");
            shell.shutdown();
            Ok(())
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod setup_marker_tests {
    use super::take_setup_marker_after_present;

    #[test]
    fn a_failed_first_presentation_keeps_first_run_eligible() {
        let mut pending = true;
        assert!(!take_setup_marker_after_present(&mut pending, 0, 0));
        assert!(pending, "a failed frame cannot persist setup_started");
        assert!(take_setup_marker_after_present(&mut pending, 0, 1));
        assert!(!pending, "the first successful frame consumes the marker");
        assert!(!take_setup_marker_after_present(&mut pending, 1, 1));
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod title_cache_tests {
    use super::TitleCache;

    #[test]
    fn identical_titles_are_sent_once() {
        let mut cache = TitleCache::default();
        let sent = (0..100)
            .filter(|_| cache.take_if_changed("a — thegn".into()).is_some())
            .count();
        assert_eq!(sent, 1, "100 events with one title make one set_title");
    }

    #[test]
    fn a_changed_title_is_sent_and_a_return_is_sent_again() {
        let mut cache = TitleCache::default();
        assert_eq!(cache.take_if_changed("a".into()), Some("a"));
        assert_eq!(cache.take_if_changed("b".into()), Some("b"));
        assert_eq!(cache.take_if_changed("a".into()), Some("a"));
        assert_eq!(cache.take_if_changed("a".into()), None);
    }

    #[test]
    fn a_reset_cache_resends_the_title() {
        let mut cache = TitleCache::default();
        assert_eq!(cache.take_if_changed("a".into()), Some("a"));
        cache = TitleCache::default();
        assert_eq!(cache.take_if_changed("a".into()), Some("a"));
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod cast_export_tests {
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    use crate::surfaces::replay::{Cast, EventKind};

    use super::{export_message_with, recorder};

    #[test]
    fn native_export_saves_a_valid_replayable_cast_and_reports_its_path() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("thegn-gui-export-{}-{nonce}", std::process::id()));
        let source = Arc::new(
            Cast::parse(
                "gui_fixture.cast",
                &[
                    r#"{"version":2,"width":80,"height":24,"timestamp":123}"#,
                    r#"[0.25,"o","\u001b[2J\u001b[Hfirst frame"]"#,
                    r#"[1.5,"r","100x30"]"#,
                    r#"[2.0,"o","\u001b[2J\u001b[Hsecond frame"]"#,
                ]
                .join("\n"),
            )
            .expect("fixture cast"),
        );

        let message = export_message_with(source, |text| recorder::write_export_in(&dir, text))
            .expect("native export handler writes the cast");
        let entries = std::fs::read_dir(&dir)
            .expect("export destination exists")
            .collect::<Result<Vec<_>, _>>()
            .expect("read export destination");
        assert_eq!(entries.len(), 1, "one cast is written");
        let path = entries[0].path();
        assert!(
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("export_")
        );
        assert!(message.contains(&path.display().to_string()));
        assert!(message.starts_with("Exported 0:02 of recording → "));

        let text = std::fs::read_to_string(&path).expect("read exported cast");
        let mut lines = text.lines();
        let header: serde_json::Value =
            serde_json::from_str(lines.next().expect("asciicast header")).expect("header json");
        assert_eq!(header["version"], 2);
        assert_eq!(header["width"], 80);
        assert_eq!(header["height"], 24);
        assert_eq!(header["timestamp"], 123);

        let replay = Cast::parse(
            path.file_name()
                .unwrap()
                .to_str()
                .expect("export file name"),
            &text,
        )
        .expect("exported cast replays");
        assert_eq!(replay.duration_ms(), 2000);
        assert_eq!(replay.events[0].at_ms, 250);
        assert_eq!(replay.frame_at(250), Some(vec!["first frame".into()]));
        assert_eq!(
            replay.events[1].kind,
            EventKind::Resize {
                width: 100,
                height: 30,
            }
        );
        assert_eq!(replay.events[1].at_ms, 1500);
        assert_eq!(replay.size_at(1500), (100, 30));
        assert_eq!(replay.frame_at(2000), Some(vec!["second frame".into()]));
        std::fs::remove_dir_all(dir).expect("remove isolated export destination");
    }
}

#[cfg(test)]
mod a11y_sync_tests {
    use super::{A11Y_PANES_EVERY, A11ySync};
    use std::time::Duration;
    use thegn_gfx::pacing::Instant;
    use thegn_ui_core::{PaneId, render_plan::Damage};

    fn pane_damage() -> Damage {
        Damage {
            panes: [PaneId::MAX].into_iter().collect(),
            ..Damage::default()
        }
    }

    #[test]
    fn hundred_pane_frames_in_250ms_build_at_most_twice() {
        let t0 = Instant::now();
        let mut sync = A11ySync::default();
        let mut builds = 0;
        for frame in 0_u64..100 {
            sync.mark(&pane_damage());
            if sync.take_due(t0 + Duration::from_millis(frame * 2)) {
                builds += 1;
            }
        }

        assert_eq!(sync.deadline(), Some(t0 + A11Y_PANES_EVERY));
        if sync.take_due(t0 + A11Y_PANES_EVERY) {
            builds += 1;
        }
        assert_eq!(
            builds, 2,
            "the first and trailing pane rebuilds both happen"
        );
        assert!(sync.deadline().is_none());
    }

    #[test]
    fn focus_change_rebuilds_immediately() {
        let t0 = Instant::now();
        let mut sync = A11ySync::default();
        sync.mark(&pane_damage());
        assert!(sync.take_due(t0));

        sync.mark(&pane_damage());
        sync.mark(&Damage {
            chrome: true,
            ..Damage::default()
        });
        assert!(sync.take_due(t0 + Duration::from_millis(1)));
        assert!(sync.deadline().is_none());
    }

    #[test]
    fn idle_has_no_deadline_and_initial_dirty_state_builds_once() {
        let mut sync = A11ySync::default();
        assert!(sync.deadline().is_none());
        assert!(!sync.take_due(Instant::now()));

        let mut initial = A11ySync::dirty();
        assert!(initial.take_due(Instant::now()));
        assert!(!initial.take_due(Instant::now()));
    }
}
