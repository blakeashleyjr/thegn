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
    LatencyMode, Renderer, Scene, SoftwarePolicy, SurfaceTarget, Visibility, wgpu,
};
use thegn_ui_core::{PaneId, Waker};
use winit::application::ApplicationHandler;
use winit::event::{MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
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
mod window;

use clipboard::{Begin, ClipboardGate};
pub use config::ClientConfig;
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

/// How the shell starts.
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Built-in demo data instead of a daemon.
    pub demo: bool,
    /// The daemon's control socket (desktop live mode).
    #[cfg(not(target_arch = "wasm32"))]
    pub socket: Option<std::path::PathBuf>,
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
}

/// The loop's user events.
#[derive(Debug)]
pub enum UserEvent {
    /// The network driver has something (coalesced: at most one pending).
    Wake,
    /// Browser: asynchronous GPU setup finished.
    GfxReady,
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
        text: CosmicText::new(),
        atlas,
        scene: Scene::new(),
        view: View::new(scale, theme),
        recorder: FrameRecorder::new(true),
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
        self.present_outcome() == PresentOutcome::Presented
    }

    fn reconfigure(&mut self) {
        // `SurfaceTarget::resize` is a no-op at an unchanged size; switching
        // to the current latency mode reconfigures unconditionally.
        let g = &mut *self.gfx;
        g.surface.set_latency_mode(&g.gpu, self.mode);
    }

    fn present_outcome(&mut self) -> PresentOutcome {
        let g = &mut *self.gfx;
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
        PresentOutcome::Presented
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
    #[cfg(not(any(target_arch = "wasm32", target_os = "ios", target_os = "android")))]
    clip_thread: Option<clipboard::ClipThread>,
    ime: ImeState,
    #[cfg(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))]
    touch: crate::platform_touch::TouchRecognizer,
    #[cfg(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))]
    touch_epoch: Instant,
    /// Native mobile lifecycle callbacks may recreate the graphics surface
    /// without recreating the network client.
    net_started: bool,
    was_suspended: bool,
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
    /// The painted model changed since the accessibility tree was built.
    #[cfg(any(
        target_arch = "wasm32",
        all(
            feature = "a11y",
            not(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))
        )
    ))]
    a11y_dirty: bool,
}

/// What the shell last told the window about text input.
#[derive(Debug, Default)]
struct ImeState {
    allowed: bool,
    area: Option<(f32, f32, f32, f32)>,
}

/// Facts refresh at most this often, and only on frames that happen anyway.
const FACTS_EVERY: std::time::Duration = std::time::Duration::from_millis(250);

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
        use crate::platform_touch::Gesture;
        let (x, y, button) = match gesture {
            Gesture::Tap { x, y } => (x, y, Some(crate::app::PointerButton::Left)),
            Gesture::ContextMenu { x, y } => (x, y, Some(crate::app::PointerButton::Right)),
            Gesture::Scroll { dx, dy } => {
                self.update(
                    UiEvent::Wheel {
                        dx: -dx,
                        dy: -dy,
                        pixels: true,
                    },
                    event_loop,
                );
                return;
            }
            Gesture::Pinch { delta } => {
                let action = if delta > 0.0 {
                    crate::actions::UiAction::ZoomIn
                } else {
                    crate::actions::UiAction::ZoomOut
                };
                self.update(UiEvent::Action(action), event_loop);
                return;
            }
        };
        self.update(UiEvent::PointerMoved { x, y }, event_loop);
        if let Some(button) = button {
            self.update(
                UiEvent::Button {
                    button,
                    pressed: true,
                },
                event_loop,
            );
            self.update(
                UiEvent::Button {
                    button,
                    pressed: false,
                },
                event_loop,
            );
        }
    }

    fn new(opts: Options, proxy: EventLoopProxy<UserEvent>) -> Self {
        let theme = opts
            .theme
            .as_deref()
            .and_then(|name| Theme::resolve(name, &opts.config.themes))
            .unwrap_or_default();
        let mut app = App::new(theme, opts.demo);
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
        let waker = Arc::new(ProxyWaker {
            proxy: proxy.clone(),
            pending: AtomicBool::new(false),
        });
        #[cfg(not(any(target_arch = "wasm32", target_os = "ios", target_os = "android")))]
        let clip_thread = match clipboard::ClipThread::spawn(proxy.clone()) {
            Ok(t) => Some(t),
            Err(e) => {
                log::error!("could not start the clipboard worker: {e}");
                None
            }
        };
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
            #[cfg(not(any(target_arch = "wasm32", target_os = "ios", target_os = "android")))]
            clip_thread,
            ime: ImeState::default(),
            #[cfg(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))]
            touch: crate::platform_touch::TouchRecognizer::default(),
            #[cfg(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))]
            touch_epoch: Instant::now(),
            net_started: false,
            was_suspended: false,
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
            a11y_dirty: true,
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
        let instance = Gpu::instance_for_display(event_loop.owned_display_handle());
        let surface = thegn_gfx::create_surface(&instance, window.clone())?;
        let gpu = pollster::block_on(Gpu::new(instance, Some(&surface), self.gpu_options()))?;
        log::info!("adapter: {}", gpu.describe());
        let gfx = finish_gfx(
            window,
            gpu,
            surface,
            self.core.pacer.mode(),
            &self.app.theme,
        )?;
        self.gfx_ready(gfx);
        Ok(())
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
    fn save_config(&mut self, cfg: &ClientConfig) {
        let Some(path) = self.opts.config_file.clone() else {
            return;
        };
        let src = files::read_or_empty(&path);
        let out = cfg.patch_toml(&src);
        if let Err(e) = files::write_atomic(&path, &out) {
            log::warn!("could not save the settings to {}: {e}", path.display());
            self.app.notify(
                crate::surfaces::toast::Level::Warn,
                &format!("settings not saved: {e}"),
            );
        }
    }

    /// The browser keeps its settings in `localStorage`.
    #[cfg(target_arch = "wasm32")]
    fn save_config(&mut self, cfg: &ClientConfig) {
        if let Err(e) = crate::web::save_config(&cfg.to_json()) {
            log::warn!("could not save the settings: {e}");
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn start_net(&mut self) {
        if self.net_started {
            return;
        }
        use crate::net_native::{NetKind, NetThread};
        let (sink, rx) = NetSink::new(self.waker.clone());
        let kind = match (&self.opts.remote, &self.opts.socket, self.opts.demo) {
            (Some(r), _, false) => NetKind::Remote {
                origin: r.origin.clone(),
                token: r.token.clone(),
                allow_plaintext_remote: r.allow_plaintext_remote,
            },
            (None, Some(s), false) => NetKind::Live { socket: s.clone() },
            _ => NetKind::Demo,
        };
        match NetThread::spawn(kind, sink) {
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
        if let Some(g) = &self.gfx {
            let mhz = g
                .window
                .current_monitor()
                .and_then(|m| m.refresh_rate_millihertz());
            self.core.pacer.set_refresh_millihertz(mhz);
        }
    }

    /// `upcoming`: frames about to be presented, counted in (the status bar
    /// built for a frame includes that frame).
    fn refresh_facts(&mut self, upcoming: u64) -> bool {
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
                Effect::SetLatency(mode) => self.set_latency(mode),
                Effect::SetOptionAsMeta(on) => self.keys.set_option_as_meta(on),
                Effect::PersistConfig(cfg) => self.save_config(&cfg),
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
                Effect::ReadClipboard => self.read_clipboard(event_loop),
                Effect::WriteClipboard(text) => self.write_clipboard(text),
                Effect::OpenUrl(url) => self.open_url(&url, event_loop),
                Effect::LoadHelp => self.load_help(),
                Effect::PairDecision(accept) => self.pair_decision(accept),
                Effect::PersistSession(doc) => self.save_session(&doc),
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
            self.a11y_dirty |= d.full
                || d.chrome
                || d.switch
                || !d.panes.is_empty()
                || d.bars
                || d.statusbar
                || d.sidebar;
        }
        self.core.merge(d, urgent);
        self.core.overlays = self.app.overlays();
        self.sync_ime();
        self.sync_window_title();
    }

    fn sync_window_title(&self) {
        let Some(gfx) = &self.gfx else { return };
        let title = self
            .app
            .focused()
            .map(|pane| format!("{} — thegn", pane.display_title()))
            .unwrap_or_else(|| "thegn".to_string());
        gfx.window.set_title(&title);
    }

    #[cfg(target_arch = "wasm32")]
    fn sync_a11y(&mut self) {
        if !self.a11y_dirty {
            return;
        }
        self.a11y_dirty = false;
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
    fn sync_a11y(&mut self) {
        let dirty = std::mem::take(&mut self.a11y_dirty);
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
                self.a11y_dirty = true;
                self.sync_a11y();
            }
            A11yEvent::ActionRequested(request) => {
                let map = self.app.hit_map().lock().clone();
                let tree = crate::a11y::Tree::from_app(&self.app, &map);
                if let Some((id, action)) = crate::a11y::native::action_for_request(&tree, &request) {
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
        #[cfg(not(any(target_arch = "wasm32", target_os = "ios", target_os = "android")))]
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
        #[cfg(any(target_os = "ios", target_os = "android"))]
        {
            self.clip.finish(id);
            let fx = self
                .app
                .update(UiEvent::Notice("paste: clipboard unavailable".into()));
            self.apply(fx, event_loop);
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
        #[cfg(not(any(target_arch = "wasm32", target_os = "ios", target_os = "android")))]
        if let Some(t) = &self.clip_thread {
            t.write(text);
        }
        #[cfg(target_arch = "wasm32")]
        {
            // The copy keystroke is the user gesture the browser wants.
            let proxy = self.proxy.clone();
            wasm_bindgen_futures::spawn_local(async move {
                if let Err(e) = outbound::write_clipboard(&text).await {
                    // best-effort: the loop is gone only while the page unloads.
                    let _ = proxy.send_event(UserEvent::Notice(format!("copy: {e}")));
                }
            });
        }
        #[cfg(any(target_os = "ios", target_os = "android"))]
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
        if let Some(k) = self.keys.flush() {
            self.update(UiEvent::Key(k), event_loop);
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
        let mobile_focused = !cfg!(any(target_os = "ios", target_os = "android"))
            || self.app.window_focused;
        let allowed = mobile_focused
            && (self.app.ime_target() != ImeTarget::Nowhere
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
            UserEvent::HelpPages(result) => self.update(UiEvent::HelpPages(result), event_loop),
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
                let ready = self.keys.on_modifiers(keys::mods(m.state()));
                self.app.set_mods(self.keys.mods());
                if let Some(k) = ready {
                    self.update(UiEvent::Key(k), event_loop);
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if event.state.is_pressed() {
                    // Output that follows within the echo window is the
                    // program answering this key: drawn at once.
                    self.core.key_pressed(Instant::now());
                }
                if let Some(k) = keys::gate_key(&mut self.keys, &event) {
                    self.update(UiEvent::Key(k), event_loop);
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
                self.sync_a11y();
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.flush_key(event_loop);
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
    crate::live::run(client, cmds, sink, crate::live::default_shell()).await;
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
#[cfg(target_os = "android")]
pub fn run_android(
    opts: Options,
    app: winit::platform::android::activity::AndroidApp,
) -> Result<(), Box<dyn std::error::Error>> {
    use winit::platform::android::EventLoopBuilderExtAndroid;

    let mut builder = EventLoop::<UserEvent>::with_user_event();
    builder.with_android_app(app);
    let event_loop = builder.build()?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let mut shell = Shell::new(opts, event_loop.create_proxy());
    event_loop.run_app(&mut shell)?;
    Ok(())
}
