//! The app's side of the chrome surfaces: opening and closing help, settings,
//! the key-binding viewer and the inbox, routing their keys, clicks and wheel,
//! applying a changed setting live and saving it, turning the app's older
//! one-line notices and connection changes into toasts, and feeding the status
//! bar's widgets from the topics the store holds.
//!
//! The state and every decision about it are in [`crate::surfaces`] (pure,
//! tested there); this file only connects them to the rest of the app and to
//! the effects the shell carries out.

use thegn_gfx::pacing::Instant;
use thegn_term::input::{Key, Mods};

use super::reqs::ReqKind;
use super::{App, Effect, Focus, KeyInput, PointerButton, UiAction};
use crate::hit::Hit;
use crate::net::{Affects, ConnState, NetCmd, Topic};
use crate::surfaces::geom::{self, Geom, Kind};
use crate::surfaces::help::{self, HelpState};
use crate::surfaces::inbox::{Act, InboxState};
use crate::surfaces::keymap_view::KeymapState;
use crate::surfaces::keys;
use crate::surfaces::settings::{self, Change, SettingsState, Step, Tab, Values};
use crate::surfaces::toast::{Level, classify};
use crate::surfaces::widgets::{self, Chip};
use crate::surfaces::{Overlay, SurfaceHit, WidgetBodies};
use crate::theme::Theme;

/// Lines a wheel notch scrolls inside a surface.
const WHEEL_ROWS: f32 = 3.0;

impl App {
    /// Restore setup progress and open the walkthrough on an eligible first run.
    pub fn start_setup(&mut self, first_run: bool) {
        let prefs = self.surfaces.prefs.clone();
        self.surfaces.setup_state.current = prefs
            .setup_step
            .min(crate::surfaces::setup::Step::ALL.len() - 1);
        // Progress is a checkpoint, so the steps before it were visited even
        // after a process restart.
        self.surfaces.setup_state.visited = (1u16
            .checked_shl(self.surfaces.setup_state.current as u32)
            .unwrap_or(0)
            .saturating_sub(1)) as u8;
        if first_run && !prefs.setup_started && !prefs.setup_complete {
            self.surfaces.prefs.setup_started = true;
            self.toggle_overlay(Kind::SetupWizard);
        }
    }

    // ---- reads for the view and the tests -----------------------------------

    /// The open overlay.
    pub fn overlay(&self) -> Option<&Overlay> {
        self.surfaces.overlay.as_ref()
    }

    /// Whether the worktree registry body is marked stale.
    pub(crate) fn worktrees_stale(&self) -> bool {
        self.store.stale(&Topic::Worktrees) == Some(true)
    }

    /// Where the open overlay's pieces are.
    pub fn surface_geom(&self) -> Option<Geom> {
        let o = self.surfaces.overlay.as_ref()?;
        let tabs = if matches!(o, Overlay::Settings(_)) {
            Tab::ALL.len()
        } else {
            0
        };
        let window = self.layout().window;
        // The read-only lists are as tall as what they list, within limits.
        let fit = match o {
            Overlay::Pipeline(_) | Overlay::Shares(_) => {
                let base = geom::geom(o.kind(), window, self.scale, 0);
                self.fit_body_height(o, base.body.w)
            }
            _ => None,
        };
        Some(geom::geom_fit(o.kind(), window, self.scale, tabs, fit))
    }

    /// The box height (logical px) the pipeline board or the shares list needs
    /// for what it holds, given a body `body_w` physical px wide.
    fn fit_body_height(&self, o: &Overlay, body_w: f32) -> Option<f32> {
        use crate::surfaces::readout::STRIP_H;
        let rows = geom::TWO_LINE_ROW_H;
        let list = match o {
            Overlay::Pipeline(_) => {
                // No body yet, refused or empty: room for a message.
                match self.pipeline_snapshot().data.filter(|v| !v.rows.is_empty()) {
                    Some(view) => {
                        let board = self.pipeline_board(&view, body_w);
                        let head = if board {
                            crate::surfaces::pipeline::STAGE_HEADER_H
                        } else {
                            0.0
                        };
                        head + crate::surfaces::pipeline::content_h(&view, board)
                    }
                    None => 2.0 * rows,
                }
            }
            Overlay::Shares(_) => match self.shares_snapshot().data.filter(|v| !v.items.is_empty())
            {
                Some(view) => view.items.len() as f32 * rows,
                None => 2.0 * rows,
            },
            _ => return None,
        };
        Some(geom::fit_height(STRIP_H + list))
    }

    pub fn calendar_view(&self, year: i32, month: u32) -> Option<&thegn_proto::view::CalendarView> {
        self.store.calendar(year, month)
    }

    pub fn calendar_stale(&self, year: i32, month: u32) -> Option<(Option<bool>, Option<u64>)> {
        let topic = Topic::Calendar { year, month };
        self.store
            .version(&topic)
            .map(|_| (self.store.stale(&topic), self.store.stale_since_ms(&topic)))
    }

    /// The values the settings rows show.
    pub fn prefs_values(&self) -> Values {
        Values {
            theme: self.theme.name.clone(),
            font_px: self.mono_px,
            font_family: self.mono_family.clone(),
            latency: self.surfaces.latency,
            reduced_motion: self.reduced_motion(),
            high_contrast: self.surfaces.prefs.high_contrast,
            cursor_blink: self.cursor_blink,
            copy_on_select: self.copy_on_select,
            osc52_write: self.osc52_write,
            app_first: self.bindings().app_first,
            option_as_meta: self.surfaces.prefs.option_as_meta,
        }
    }

    /// The status bar's widgets, left to right, before any are shed for width.
    pub fn widget_chips(&self) -> Vec<Chip> {
        let w = &self.surfaces.widgets;
        let mut v = Vec::new();
        v.extend(w.weather.as_ref().map(widgets::weather_chip));
        if self.topic_refusal("metrics").is_some() {
            v.push(widgets::refused_chip(widgets::Kind::Metrics, "metrics"));
        } else {
            v.extend(w.metrics.as_ref().and_then(widgets::metrics_chip));
        }
        if self.topic_refusal("usage").is_some() {
            v.push(widgets::refused_chip(widgets::Kind::Usage, "usage"));
        } else {
            v.extend(w.usage.as_ref().and_then(widgets::usage_chip));
        }
        if let Some(p) = &w.plugins {
            v.extend(widgets::plugin_chips(p));
        }
        v.extend(widgets::inbox_chip(
            self.surfaces.inbox.unread(),
            self.surfaces.inbox.worst_unread(),
        ));
        if self.key_lock() {
            v.push(widgets::lock_chip());
        }
        v
    }

    /// Reason daemon notification controls are unavailable, if any.
    pub(crate) fn notification_reason(&self) -> Option<String> {
        if !self.daemon_features.notifications_v1 {
            return Some("not available on this daemon".into());
        }
        if let Some(reason) = self.topic_refusal("notifications") {
            return Some(reason);
        }
        if self.store.stale(&Topic::Notifications) == Some(true) {
            return Some("notifications are stale; wait for a live update".into());
        }
        None
    }

    /// The settings as last applied (what is saved).
    pub fn prefs(&self) -> &crate::shell::ClientConfig {
        &self.surfaces.prefs
    }

    // ---- what the shell tells the app ---------------------------------------

    /// The settings the client started with (or last saved): the base the next
    /// change is saved over.
    pub fn set_prefs(&mut self, cfg: crate::shell::ClientConfig) {
        self.surfaces.toasts.set_reduced(cfg.reduced_motion);
        if cfg.high_contrast {
            self.theme = self.theme.high_contrast();
        }
        self.surfaces.prefs = cfg;
        // Saved pins can arrive after the worktree list.
        self.rebuild_rows();
    }

    /// The frame-latency mode in force (the pacer lives in the shell).
    pub fn note_latency(&mut self, mode: thegn_gfx::LatencyMode) {
        self.surfaces.latency = mode;
    }

    // ---- notifications ------------------------------------------------------

    /// Tell the user something: a toast now, an inbox entry for later.
    pub fn notify(&mut self, level: Level, text: &str) {
        let now = self.now;
        self.surfaces.toasts.push(now, level, text);
        self.surfaces.inbox.push(now, level, text);
        self.input_chrome();
    }

    /// Recorder events are explicit notifications, even during a pending key sequence.
    pub(super) fn notify_recorder(&mut self, text: &str) {
        self.surfaces.last_notice = Some(text.to_owned());
        self.notify(classify(text), text);
    }

    /// Mirror the app's one-line notice into a toast, once. A pending key
    /// sequence's hint is a status line, not a notice: it stays in the bar.
    fn route_notice(&mut self) {
        let Some(n) = self.notice.clone() else {
            self.surfaces.last_notice = None;
            return;
        };
        if self.surfaces.last_notice.as_deref() == Some(n.as_str()) {
            return;
        }
        self.surfaces.last_notice = Some(n.clone());
        if self.pending_keys().is_none() {
            self.notify(classify(&n), &n);
        }
    }

    /// A new shell lifecycle attempt is a fresh notice even when its text is
    /// identical to a prior attempt whose toast has already expired.
    pub(super) fn reset_notice_dedupe(&mut self) {
        self.surfaces.last_notice = None;
    }

    /// The connection changed from what the app showed to `new`.
    pub(super) fn on_conn_change(&mut self, new: &ConnState) {
        let was_reconnecting = matches!(self.conn, ConnState::Reconnecting(_));
        match new {
            ConnState::Connected => self.notify(Level::Success, "Connected to the daemon"),
            // A new attempt of the same outage is not a new message.
            ConnState::Reconnecting(_) if was_reconnecting => {}
            ConnState::Reconnecting(_) => self.notify(Level::Warn, "Connection lost, reconnecting"),
            ConnState::Failed(e) => {
                // The notice the caller sets says the same: toast it once.
                let text = format!("daemon: {e}");
                self.notify(Level::Error, &text);
                self.surfaces.last_notice = Some(text);
            }
            _ => {}
        }
    }

    // ---- deadlines ----------------------------------------------------------

    /// When the surfaces next need the loop: a toast's expiry, or a frame of
    /// its entrance fade. `None` while there is neither.
    pub(super) fn surfaces_deadline(&self) -> Option<Instant> {
        self.surfaces.toasts.deadline()
    }

    /// A deadline passed: expire toasts, step their fade.
    pub(super) fn fire_surfaces(&mut self, now: Instant) {
        // The fade first: it reports the frame on which it lands, which must be drawn.
        let fading = self.surfaces.toasts.advance(now);
        let expired = self.surfaces.toasts.tick(now);
        if fading || expired {
            self.damage.chrome = true;
        }
    }

    /// After every update: mirror notices, and fold the help page's measured
    /// size back into its scroll.
    pub(super) fn surfaces_epilogue(&mut self) {
        self.route_notice();
        if let Some(Overlay::Help(h)) = &mut self.surfaces.overlay
            && h.sync()
        {
            self.input_chrome();
        }
    }

    // ---- topics -------------------------------------------------------------

    /// The daemon serves the view stream: follow the widgets' topics (the
    /// plugin segments only where the daemon advertises `plugins.v1`).
    pub(super) fn follow_widget_topics(&mut self, fx: &mut Vec<Effect>) {
        for t in [Topic::Weather, Topic::Metrics, Topic::Usage] {
            fx.push(Effect::Net(NetCmd::Subscribe(t)));
        }
        fx.push(Effect::Net(NetCmd::Subscribe(Topic::Config)));
        if self.daemon_features.plugins_v1 {
            fx.push(Effect::Net(NetCmd::Subscribe(Topic::Plugins)));
        }
    }

    /// A streaming daemon that gains `plugins.v1` after the first greeting
    /// needs the follow that `follow_widget_topics` skipped. One that stops
    /// serving plugin views (`plugins.v1` or `views.v1` gone) takes the
    /// segments it published with it: the topic is unfollowed and its body
    /// dropped, so a clock or build segment cannot stay on screen frozen.
    /// Regaining the feature follows again through the same two paths.
    pub(super) fn on_plugins_feature(
        &mut self,
        first: bool,
        newly: bool,
        were_served: bool,
        fx: &mut Vec<Effect>,
    ) {
        let served = self.daemon_features.plugins_v1 && self.daemon_features.views_v1;
        if were_served && !served {
            fx.push(Effect::Net(NetCmd::Unsubscribe(Topic::Plugins)));
            self.told_unreadable.remove(&Topic::Plugins);
            if self.store.remove(&Topic::Plugins) {
                self.on_view_gone(&Topic::Plugins);
            }
            return;
        }
        if newly && !first && self.daemon_features.views_v1 {
            fx.push(Effect::Net(NetCmd::Subscribe(Topic::Plugins)));
        }
    }

    /// Rebuild shipped defaults, then the local preference fallback, then the
    /// daemon's latest full projection. Removing a daemon entry reveals the
    /// same fallback that was active before the override arrived.
    pub(super) fn refresh_keymap_from_config(&mut self) {
        let mut keymap = crate::actions::Keymap::new();
        keymap.app_first = self.surfaces.prefs.app_first;
        let focused_id = self.panel_worktree().and_then(|path| {
            self.store
                .worktrees()?
                .iter()
                .find(|worktree| worktree.path == path)
                .map(|worktree| worktree.id.clone())
        });
        self.keymap_context = focused_id.clone();
        let local: Vec<(&str, &str)> = self
            .surfaces
            .prefs
            .keybinds
            .iter()
            .map(|(action, chord)| (action.as_str(), chord.as_str()))
            .collect();
        keymap.apply_overrides(&local);
        if let Some(config) = self.store.config_keybinds() {
            let layers = focused_id
                .as_ref()
                .and_then(|id| config.worktree_keybind_layers.get(id))
                .unwrap_or(&config.keybind_layers);
            if layers.is_empty() {
                let pairs: Vec<(&str, &str)> = config
                    .keybinds
                    .iter()
                    .map(|(action, chord)| (action.as_str(), chord.as_str()))
                    .collect();
                for error in keymap.apply_preferred_overrides(&pairs).errors {
                    log::warn!("daemon keybind refused: {error:?}");
                }
            } else {
                for layer in layers {
                    let pairs: Vec<(&str, &str)> = layer
                        .iter()
                        .map(|(action, chord)| (action.as_str(), chord.as_str()))
                        .collect();
                    for error in keymap.apply_preferred_overrides(&pairs).errors {
                        log::warn!("daemon keybind refused: {error:?}");
                    }
                }
            }
        }
        // Mode-scoped local overrides (`[keybinds.vim_normal]` and friends) go
        // last: a flat override, local or daemon-supplied, replaces the action
        // in every mode, and must not take a mode's own override with it.
        for (mode_name, mode) in [
            ("vim_normal", crate::actions::InputMode::VimNormal),
            ("vim_insert", crate::actions::InputMode::VimInsert),
            ("emacs", crate::actions::InputMode::Emacs),
        ] {
            let pairs: Vec<(&str, &str)> = self
                .surfaces
                .prefs
                .mode_keybinds
                .iter()
                .filter(|(m, _, _)| m == mode_name)
                .map(|(_, action, chord)| (action.as_str(), chord.as_str()))
                .collect();
            if pairs.is_empty() {
                continue;
            }
            for error in keymap.apply_mode_overrides(mode, &pairs).errors {
                log::warn!("keybinds.{mode_name} refused: {error:?}");
            }
        }
        self.set_keymap(keymap);
        let active_keymap = self.bindings().clone();
        if let Some(Overlay::Keymap(view)) = &mut self.surfaces.overlay {
            view.refresh(&active_keymap);
        }
        self.damage.chrome = true;
    }

    /// This seat chose its own theme, so the daemon's is not followed.
    fn theme_is_local(&self) -> bool {
        self.theme_pinned || self.surfaces.prefs.theme.is_some()
    }

    /// Follow the daemon's `[theme]` when it changed, unless this seat chose
    /// its own. A daemon that sends none leaves the client's default theme.
    /// An unchanged theme is left alone, so a theme cycled to for this run
    /// survives a reload that touched something else.
    pub(super) fn refresh_theme_from_config(&mut self) {
        let next = self
            .store
            .config_theme()
            .map(|theme| Theme::from_palette(&theme.name, &theme.palette));
        if next == self.daemon_theme {
            return;
        }
        let name = next
            .as_ref()
            .map_or_else(|| Theme::default().name, |theme| theme.name.clone());
        self.daemon_theme = next;
        if self.theme_is_local() {
            return;
        }
        let Some(mut theme) = self.resolve_theme(&name) else {
            return;
        };
        if self.surfaces.prefs.high_contrast {
            theme = theme.high_contrast();
        }
        match &mut self.surfaces.overlay {
            // The draft stays on screen; closing puts the new theme in force.
            Some(Overlay::ThemeBuilder(builder)) => {
                builder.original = theme;
                return;
            }
            Some(Overlay::Settings(settings)) => {
                // Previewing the new theme's own name is no reason to wait:
                // closing would see nothing to restore and lose its overrides.
                let previewing = self.theme.name != settings.committed && self.theme.name != name;
                settings.committed.clone_from(&name);
                if previewing {
                    return;
                }
                if let Some(at) = settings.themes.iter().position(|t| t.name == name) {
                    settings.theme_sel = at;
                }
                settings.rev += 1;
            }
            _ => {}
        }
        self.theme = theme;
        self.geometry();
    }

    /// The store took a newer body of a widget topic.
    pub(super) fn on_widget_view(&mut self) {
        let next = WidgetBodies {
            weather: self.store.weather().cloned(),
            metrics: self.store.metrics().cloned(),
            usage: self.store.usage().cloned(),
            plugins: self.store.plugins().cloned(),
        };
        if next != self.surfaces.widgets {
            self.surfaces.widgets = next;
            self.damage.statusbar = true;
        }
        if matches!(
            self.surfaces.overlay,
            Some(Overlay::Usage(_)) | Some(Overlay::Monitor(_))
        ) {
            self.damage.chrome = true;
        }
    }

    /// A daemon that gains the feature while the inbox is open needs a follow.
    pub(super) fn on_notifications_feature(
        &mut self,
        available: bool,
        newly_available: bool,
        fx: &mut Vec<Effect>,
    ) {
        if available && newly_available {
            fx.push(Effect::Net(NetCmd::Subscribe(Topic::Notifications)));
        }
    }

    /// Merge the latest daemon snapshot and toast each id seen for the first time.
    pub(super) fn on_notification_view(&mut self) {
        let Some(view) = self.store.notifications().cloned() else {
            return;
        };
        self.refused_topics.remove(&Topic::Notifications);
        let now = self.now;
        let wall_secs = self.wall_now_ms() / 1_000;
        let rows: Vec<_> = view
            .items
            .iter()
            .map(|n| {
                let age_secs = wall_secs
                    .saturating_sub(u64::try_from(n.created_at.max(0)).unwrap_or(0))
                    .min(315_360_000);
                crate::surfaces::inbox::RemoteNotification {
                    id: n.id.to_string(),
                    kind: n.kind.clone(),
                    title: n.title.clone(),
                    body: n.body.clone(),
                    worktree: n.worktree.clone(),
                    url: n.url.clone(),
                    created_at: n.created_at,
                    at: now
                        .checked_sub(std::time::Duration::from_secs(age_secs))
                        .unwrap_or(now),
                    read: n.read,
                }
            })
            .collect();
        let arrived = self.surfaces.inbox.apply_remote(&rows, view.unread);
        for id in arrived {
            if let Some(item) = view.items.iter().find(|item| item.id.to_string() == id) {
                let text = if item.body.is_empty() {
                    item.title.clone()
                } else {
                    format!("{}: {}", item.title, item.body)
                };
                self.surfaces
                    .toasts
                    .push(now, crate::surfaces::inbox::level_of(&item.kind), &text);
            }
        }
        self.input_chrome();
    }

    /// The open usage or monitor overlay's content height and viewport height
    /// (logical px), from the same rows the painter lays out; `(0, 0)` for any
    /// other overlay and for a body with nothing to scroll.
    pub(super) fn readout_extent(&self) -> (f32, f32) {
        let Some(g) = self.surface_geom() else {
            return (0.0, 0.0);
        };
        let viewport = crate::surfaces::readout::viewport_logical(g.body.h, self.scale);
        let content = match &self.surfaces.overlay {
            Some(Overlay::Usage(_)) => {
                let refused = self.topic_refusal("usage").is_some();
                match (refused, self.usage_snapshot().data) {
                    (false, Some(f)) => {
                        crate::surfaces::usage::content_h(&crate::surfaces::usage::rows(&f))
                    }
                    _ => 0.0,
                }
            }
            Some(Overlay::Monitor(_)) => {
                let refused = self.topic_refusal("metrics").is_some();
                let facts = self.metrics_snapshot().data;
                let cols = crate::surfaces::monitor::tile_cols(g.body.w / self.scale.max(0.001));
                crate::surfaces::monitor::content_h(&crate::surfaces::monitor::rows(
                    if refused { None } else { facts.as_ref() },
                    refused,
                    cols,
                ))
            }
            Some(Overlay::Pipeline(_)) => {
                self.pipeline_snapshot().data.as_ref().map_or(0.0, |view| {
                    let board = self.pipeline_board(view, g.body.w);
                    crate::surfaces::pipeline::content_h(view, board)
                })
            }
            Some(Overlay::Shares(_)) => self
                .shares_snapshot()
                .data
                .map_or(0.0, |v| v.items.len() as f32 * geom::TWO_LINE_ROW_H),
            _ => 0.0,
        };
        let viewport = match self.surfaces.overlay.as_ref() {
            Some(Overlay::Pipeline(_)) => {
                let board = self
                    .pipeline_snapshot()
                    .data
                    .as_ref()
                    .is_some_and(|view| self.pipeline_board(view, g.body.w));
                crate::surfaces::pipeline::viewport_h(viewport, board)
            }
            _ => viewport,
        };
        (content, viewport)
    }

    /// Whether the pipeline board shows its stages as columns in a body
    /// `body_w` physical px wide.
    pub(super) fn pipeline_board(
        &self,
        view: &thegn_proto::view::PipelineView,
        body_w: f32,
    ) -> bool {
        crate::surfaces::pipeline::board_mode(
            body_w / self.scale.max(0.001),
            crate::surfaces::pipeline::stages(view).len(),
        )
    }

    /// Scroll the open usage or monitor overlay by `delta` logical px.
    pub(super) fn scroll_readout(&mut self, delta: i64) {
        let (content, viewport) = self.readout_extent();
        let clamp = |at: u32| {
            crate::surfaces::readout::clamp_scroll(
                i64::from(at).saturating_add(delta),
                content,
                viewport,
            )
        };
        match &mut self.surfaces.overlay {
            Some(Overlay::Usage(s)) => s.scroll = clamp(s.scroll),
            Some(Overlay::Monitor(s)) => s.scroll = clamp(s.scroll),
            Some(Overlay::Pipeline(s)) => s.scroll = clamp(s.scroll),
            Some(Overlay::Shares(s)) => s.scroll = clamp(s.scroll),
            _ => {}
        }
    }

    /// A widget topic ended: its chip goes.
    pub(super) fn on_widget_view_gone(&mut self, topic: &Topic) {
        if matches!(
            topic,
            Topic::Weather | Topic::Metrics | Topic::Usage | Topic::Plugins
        ) {
            self.on_widget_view();
        }
    }

    // ---- opening and closing ------------------------------------------------

    pub(super) fn open_overlay(&mut self, o: Overlay) {
        // A pending pairing question stays on top of everything.
        if self.pair.is_some() {
            return;
        }
        // One overlay at a time: the one on screen goes (reverting a preview).
        self.close_overlay();
        self.palette = None;
        if self.search.is_some() {
            self.close_search(true);
        }
        self.surfaces.overlay = Some(o);
        self.motion.palette_opened(self.now);
        self.input_chrome();
    }

    /// Close the overlay. A theme that was only being previewed goes back; the
    /// inbox counts as read once it has been looked at.
    pub fn close_overlay(&mut self) {
        let Some(o) = self.surfaces.overlay.take() else {
            return;
        };
        let return_to_setup = matches!(&o, Overlay::Settings(_)) && self.surfaces.setup_return;
        match &o {
            Overlay::Pipeline(_) if self.daemon_features.pipeline_v1 => {
                self.overlay_unsubscribe = Some(Topic::Pipeline)
            }
            Overlay::Shares(_) if self.daemon_features.shares_v1 => {
                self.overlay_unsubscribe = Some(Topic::Shares)
            }
            _ => {}
        }
        match o {
            Overlay::Calendar(s) => {
                self.calendar_due = None;
                if s.available {
                    self.calendar_unsubscribe = Some(Topic::Calendar {
                        year: s.year,
                        month: s.month,
                    });
                }
            }
            Overlay::Settings(s) if s.previewing() => self.set_theme_named(&s.committed),
            Overlay::ThemeBuilder(b) => self.builder_restore(&b),
            Overlay::SetupWizard(state) => self.surfaces.setup_state = state,
            Overlay::Inbox(_) => {}
            _ => {}
        }
        if return_to_setup {
            self.surfaces.setup_return = false;
            self.surfaces.overlay = Some(Overlay::SetupWizard(self.surfaces.setup_state.clone()));
        }
        self.input_chrome();
    }

    fn toggle_overlay(&mut self, kind: Kind) {
        if self.surfaces.overlay.as_ref().map(Overlay::kind) == Some(kind) {
            self.close_overlay();
            return;
        }
        // One overlay at a time: the one on screen goes (reverting a preview).
        self.close_overlay();
        let o = match kind {
            Kind::Help => {
                let page = if self.focus == Focus::Sidebar {
                    Some("sidebar")
                } else if self.tabs.is_empty() {
                    None
                } else {
                    Some("terminal-and-panes")
                };
                Overlay::Help(Box::new(HelpState::open(self.bindings(), page)))
            }
            Kind::Settings => Overlay::Settings(Box::new(
                SettingsState::open(Tab::Theme, &self.theme.name)
                    .with_customs(&self.surfaces.prefs.themes),
            )),
            Kind::Keymap => Overlay::Keymap(Box::new(KeymapState::open(self.bindings()))),
            Kind::Inbox => Overlay::Inbox(InboxState::open(self.now)),
            Kind::Diff => Overlay::Diff(Box::new(crate::surfaces::diff::DiffState::new(
                self.panel_worktree().unwrap_or_default(),
            ))),
            Kind::PullRequest => Overlay::PullRequest(Box::default()),
            Kind::Checks => Overlay::Checks(Box::default()),
            Kind::Queues => Overlay::Queues(Box::default()),
            Kind::Bindings => Overlay::Bindings(Box::default()),
            Kind::Usage => Overlay::Usage(crate::surfaces::usage::UsageState {
                refusal: self.topic_refusal("usage"),
                scroll: 0,
            }),
            Kind::Monitor => Overlay::Monitor(crate::surfaces::monitor::MonitorState {
                refusal: self.topic_refusal("metrics"),
                scroll: 0,
            }),
            Kind::Pipeline => {
                Overlay::Pipeline(crate::surfaces::pipeline::PipelineState::default())
            }
            Kind::Shares => Overlay::Shares(crate::surfaces::shares::SharesState::default()),
            Kind::Calendar => {
                let mut state = self.calendar_open_state();
                state.refusal = crate::surfaces::calendar::refusal(
                    state.year,
                    state.month,
                    self.notice.as_deref(),
                );
                Overlay::Calendar(state)
            }
            Kind::Search => Overlay::Search(Box::new(crate::surfaces::search::SearchState::open(
                crate::surfaces::search::Mode::Search,
            ))),
            Kind::Launch => Overlay::Launch(Box::default()),
            Kind::ThemeBuilder => Overlay::ThemeBuilder(Box::new(self.new_theme_builder())),
            Kind::SetupWizard => {
                // A completed first run starts a fresh manual walkthrough at
                // Welcome. Once it advances, setup_step is the rerun's durable
                // checkpoint and cancel/reopen must resume there.
                if self.surfaces.prefs.setup_complete && self.surfaces.prefs.setup_run_complete {
                    self.surfaces.setup_state.current = 0;
                    self.surfaces.setup_state.visited = 0;
                    self.surfaces.prefs.setup_run_complete = false;
                }
                self.surfaces.setup_state.focused = 1;
                Overlay::SetupWizard(self.surfaces.setup_state.clone())
            }
            Kind::Media => Overlay::Media(crate::surfaces::media::MediaPanelState {
                loading: true,
                ..Default::default()
            }),
            // A replay opens from a loaded recording (`enter_replay`), never
            // from a bare toggle.
            Kind::Replay => return,
            Kind::Gallery => Overlay::Gallery(Box::new(
                crate::view::app_view::gallery::GalleryState::open(),
            )),
        };
        self.open_overlay(o);
        self.pipeline_arm();
    }

    pub(super) fn open_search_overlay(
        &mut self,
        mode: crate::surfaces::search::Mode,
        _fx: &mut Vec<Effect>,
    ) {
        let mut state = crate::surfaces::search::SearchState::open(mode);
        state.stale = self.worktrees_stale();
        if mode == crate::surfaces::search::Mode::Replace {
            // The replacement DTO is deliberately scoped to one worktree.
            state.scope = crate::surfaces::search::Scope::Selected;
        }
        if !self.daemon_features.search_v1 {
            state.message = Some("not available on this daemon".into());
        } else if state.stale {
            state.message = Some("worktree data is stale; waiting for a live update".into());
        }
        self.open_overlay(Overlay::Search(Box::new(state)));
    }

    /// A browser build opened the help with only its core pages: ask the shell
    /// for the rest, once at a time. The header says it is loading; a failure
    /// is toasted and the next opening tries again.
    fn fetch_help_if_needed(&mut self, fx: &mut Vec<Effect>) {
        if !crate::surfaces::help_pages::needs_fetch()
            || crate::surfaces::help_pages::PAGES.is_complete()
            || self.help_fetching
        {
            return;
        }
        if let Some(Overlay::Help(h)) = &mut self.surfaces.overlay {
            h.begin_loading();
            self.help_fetching = true;
            fx.push(Effect::LoadHelp);
            self.input_chrome();
        }
    }

    /// The shell's answer to [`Effect::LoadHelp`].
    pub(super) fn on_help_pages(&mut self, result: Result<Vec<String>, String>) {
        self.help_fetching = false;
        match result {
            Ok(pages) => {
                if crate::surfaces::help_pages::PAGES.install(pages)
                    && let Some(Overlay::Help(h)) = &mut self.surfaces.overlay
                {
                    h.refresh();
                }
            }
            Err(why) => {
                if let Some(Overlay::Help(h)) = &mut self.surfaces.overlay {
                    h.load_failed();
                }
                self.notify(
                    Level::Warn,
                    &format!(
                        "help: the other pages could not be loaded ({why}); the core pages still work, and opening the help again retries"
                    ),
                );
            }
        }
        self.input_chrome();
    }

    /// Run one of the surface actions.
    pub(super) fn dispatch_surface(&mut self, a: &UiAction, fx: &mut Vec<Effect>) {
        match a {
            UiAction::OpenHelp => {
                self.toggle_overlay(Kind::Help);
                self.fetch_help_if_needed(fx);
            }
            UiAction::ShowDiff => self.dispatch_git_action(a, fx),
            UiAction::OpenSettings => self.toggle_overlay(Kind::Settings),
            UiAction::SetupWizard => self.toggle_overlay(Kind::SetupWizard),
            UiAction::ThemeBuilderOpen => self.toggle_overlay(Kind::ThemeBuilder),
            UiAction::OpenKeymap => self.toggle_overlay(Kind::Keymap),
            UiAction::OpenInbox => {
                self.toggle_overlay(Kind::Inbox);
                if matches!(self.surfaces.overlay, Some(Overlay::Inbox(_)))
                    && self.daemon_features.notifications_v1
                {
                    fx.push(Effect::Net(NetCmd::Subscribe(Topic::Notifications)));
                }
            }
            UiAction::OpenUsage => self.toggle_overlay(Kind::Usage),
            UiAction::OpenPluginGallery => self.toggle_overlay(Kind::Gallery),
            UiAction::OpenMonitor => self.toggle_overlay(Kind::Monitor),
            UiAction::MediaOpenPanel => {
                self.toggle_overlay(Kind::Media);
                if matches!(self.surfaces.overlay, Some(Overlay::Media(_))) {
                    fx.push(Effect::Media(super::MediaCommand::Refresh));
                }
            }
            UiAction::SearchFiles => {
                self.open_search_overlay(crate::surfaces::search::Mode::Search, fx)
            }
            UiAction::SearchReplaceOpen => {
                self.open_search_overlay(crate::surfaces::search::Mode::Replace, fx)
            }
            UiAction::OpenPipelineBoard => {
                self.toggle_overlay(Kind::Pipeline);
                if matches!(self.surfaces.overlay, Some(Overlay::Pipeline(_)))
                    && self.daemon_features.pipeline_v1
                {
                    fx.push(Effect::Net(NetCmd::Subscribe(Topic::Pipeline)));
                }
            }
            UiAction::OpenShares => {
                self.toggle_overlay(Kind::Shares);
                if matches!(self.surfaces.overlay, Some(Overlay::Shares(_)))
                    && self.daemon_features.shares_v1
                {
                    fx.push(Effect::Net(NetCmd::Subscribe(Topic::Shares)));
                }
            }
            UiAction::OpenCalendar => {
                self.toggle_overlay(Kind::Calendar);
                if let Some(Overlay::Calendar(state)) = &self.surfaces.overlay
                    && state.available
                {
                    fx.push(Effect::Net(NetCmd::Subscribe(Topic::Calendar {
                        year: state.year,
                        month: state.month,
                    })));
                }
                self.calendar_arm();
            }
            UiAction::ToggleAppKeys => {
                let on = !self.bindings().app_first;
                self.apply_change(Change::AppFirst(on), fx);
                self.notify(
                    Level::Info,
                    if on {
                        "App keys first: F1 and the palette chords go to the app"
                    } else {
                        "App keys first off: a typing pane keeps its chords"
                    },
                );
            }
            UiAction::DismissToasts if self.surfaces.toasts.dismiss_all() => self.input_chrome(),
            _ => {}
        }
    }

    // ---- settings -----------------------------------------------------------

    /// A built-in preset or a custom theme of the settings, by name. While this
    /// seat follows the daemon, the daemon's theme answers to its own name with
    /// its overrides (it may also be a user theme only the daemon has).
    pub fn resolve_theme(&self, name: &str) -> Option<Theme> {
        match &self.daemon_theme {
            Some(theme) if theme.name == name && !self.theme_is_local() => Some(theme.clone()),
            _ => Theme::resolve(name, &self.surfaces.prefs.themes),
        }
    }

    /// Every theme name the palette and the theme cycle offer: the presets,
    /// then the custom themes.
    pub fn theme_names(&self) -> Vec<String> {
        thegn_proto::theme::PRESETS
            .iter()
            .map(|n| (*n).to_string())
            .chain(self.surfaces.prefs.themes.iter().map(|t| t.name.clone()))
            .collect()
    }

    pub(super) fn set_theme_named(&mut self, name: &str) {
        match self.resolve_theme(name) {
            Some(t) => {
                self.theme = if self.surfaces.prefs.high_contrast {
                    t.high_contrast()
                } else {
                    t
                };
                self.geometry();
            }
            None => self.notice = Some(format!("no theme {name}")),
        }
    }

    /// Apply one setting now and save the settings.
    pub fn apply_change(&mut self, change: Change, fx: &mut Vec<Effect>) {
        let edited = match &change {
            Change::OptionAsMeta(_) => Some(crate::shell::ConfigSetting::OptionAsMeta),
            Change::AppFirst(_) => Some(crate::shell::ConfigSetting::AppFirst),
            Change::Osc52Write(_) => Some(crate::shell::ConfigSetting::Osc52Write),
            Change::ReducedMotion(_) => Some(crate::shell::ConfigSetting::ReducedMotion),
            _ => None,
        };
        match change {
            Change::Theme(name) => {
                // Recorded first: from here the name means this seat's own
                // theme, not the daemon's version of it.
                self.surfaces.prefs.theme = Some(name.clone());
                self.set_theme_named(&name);
            }
            Change::FontPx(px) => {
                self.set_mono_px(px, fx);
                self.surfaces.prefs.font_px = Some(px);
                // The settings show the size themselves: no toast over them.
                if matches!(self.surfaces.overlay, Some(Overlay::Settings(_))) {
                    self.notice = None;
                }
            }
            Change::Latency(m) => {
                self.surfaces.latency = m;
                fx.push(Effect::SetLatency(m));
                self.surfaces.prefs.latency = Some(m);
                self.damage.statusbar = true;
            }
            Change::ReducedMotion(on) => {
                self.set_reduced_motion(on);
                self.surfaces.toasts.set_reduced(on);
                self.surfaces.prefs.reduced_motion = on;
            }
            Change::HighContrast(on) => {
                self.surfaces.prefs.high_contrast = on;
                let name = self.theme.name.clone();
                if let Some(theme) = self.resolve_theme(&name) {
                    self.theme = if on { theme.high_contrast() } else { theme };
                }
            }
            Change::CursorBlink(on) => {
                self.cursor_blink = on;
                self.surfaces.prefs.steady_cursor = !on;
            }
            Change::CopyOnSelect(on) => {
                self.copy_on_select = on;
                self.surfaces.prefs.copy_on_select = on;
            }
            Change::Osc52Write(on) => {
                self.osc52_write = on;
                self.surfaces.prefs.osc52_write = on;
            }
            Change::AppFirst(on) => {
                let mut km = self.bindings().clone();
                km.app_first = on;
                self.set_keymap(km);
                self.surfaces.prefs.app_first = on;
                // The masthead's chip and its command hint depend on it.
                self.damage.bars = true;
            }
            Change::OptionAsMeta(on) => {
                fx.push(Effect::SetOptionAsMeta(on));
                self.surfaces.prefs.option_as_meta = on;
            }
        }
        fx.push(Effect::PersistConfig {
            cfg: Box::new(self.surfaces.prefs.clone()),
            edited,
        });
        self.input_chrome();
    }

    fn handle_settings_out(&mut self, out: settings::Out, fx: &mut Vec<Effect>) {
        match out {
            settings::Out::None => {}
            settings::Out::Close => self.close_overlay(),
            settings::Out::Preview(name) => self.set_theme_named(&name),
            settings::Out::Apply(c) => self.apply_change(c, fx),
        }
        self.input_chrome();
    }

    fn handle_help_out(&mut self, out: help::Out, fx: &mut Vec<Effect>) {
        match out {
            help::Out::None => {}
            help::Out::Close => self.close_overlay(),
            help::Out::OpenUrl(u) => match super::links::vet_url(&u, None) {
                // The address is in the app's own help text: no second click.
                Ok(v) => fx.push(Effect::OpenUrl(v.url)),
                Err(why) => self.notify(Level::Warn, &format!("open link refused: {why}")),
            },
            help::Out::Clipboard(t) => fx.push(Effect::WriteClipboard(t)),
            help::Out::Paste => fx.push(Effect::ReadClipboard),
        }
        self.input_chrome();
    }

    // ---- keys ---------------------------------------------------------------

    /// A key while an overlay is open: the chords that open or close surfaces
    /// first (so the key that opened one closes it), then the surface's own.
    pub(super) fn surface_key(&mut self, k: &KeyInput, fx: &mut Vec<Effect>) {
        if self.launch_key(k, fx) {
            return;
        }
        if self.theme_builder_key(k, fx) {
            return;
        }
        if self.search_overlay_key(k, fx) {
            return;
        }
        if matches!(self.surfaces.overlay, Some(Overlay::SetupWizard(_))) {
            if !self.diff_editor_focused()
                && let Some(key) = k.key
                && let Some(action) = keys::toggle_action(self.bindings(), key, k.mods)
            {
                self.dispatch_surface(&action, fx);
                return;
            }
            let typed = k.text.as_deref().unwrap_or("");
            if typed.eq_ignore_ascii_case("s") {
                if let Some(Overlay::SetupWizard(state)) = &mut self.surfaces.overlay {
                    state.advance();
                }
                self.input_chrome();
                return;
            }
            match keys::okey(k) {
                Some(keys::OKey::Close) => self.close_overlay(),
                Some(keys::OKey::Tab) => {
                    if let Some(Overlay::SetupWizard(state)) = &mut self.surfaces.overlay {
                        state.focus_next(false);
                    }
                }
                Some(keys::OKey::BackTab) => {
                    if let Some(Overlay::SetupWizard(state)) = &mut self.surfaces.overlay {
                        state.focus_next(true);
                    }
                }
                Some(keys::OKey::Left | keys::OKey::Up) => {
                    if let Some(Overlay::SetupWizard(state)) = &mut self.surfaces.overlay {
                        state.back();
                    }
                }
                Some(keys::OKey::Right | keys::OKey::Down) => {
                    if let Some(Overlay::SetupWizard(state)) = &mut self.surfaces.overlay {
                        state.advance();
                    }
                }
                Some(keys::OKey::Enter | keys::OKey::Space) => {
                    let action = match &self.surfaces.overlay {
                        Some(Overlay::SetupWizard(state)) => state.focused_action(),
                        _ => 11,
                    };
                    self.setup_activate(action);
                }
                _ => return,
            }
            self.input_chrome();
            return;
        }
        // The diff's message editor, while it has focus, owns every key but
        // Esc and the one focus-switch chord: no surface chord may fire while
        // the user is typing.
        if !self.diff_editor_focused()
            && let Some(key) = k.key
            && let Some(a) = keys::toggle_action(self.bindings(), key, k.mods)
        {
            self.dispatch_surface(&a, fx);
            return;
        }
        let maybe_ok = keys::okey(k);
        if matches!(
            self.surfaces.overlay,
            Some(Overlay::Pipeline(_) | Overlay::Shares(_))
        ) {
            let is_shares = matches!(self.surfaces.overlay, Some(Overlay::Shares(_)));
            let pipeline_paths: Vec<String> = self
                .pipeline_snapshot()
                .data
                .map(|v| {
                    crate::surfaces::pipeline::ordered_rows(&v)
                        .iter()
                        .map(|r| r.worktree_path.clone())
                        .collect()
                })
                .unwrap_or_default();
            let shares: Vec<(Option<String>, String)> = self
                .shares_snapshot()
                .data
                .map(|v| v.items.into_iter().map(|i| (i.url, i.worktree)).collect())
                .unwrap_or_default();
            let share_urls: Vec<Option<String>> =
                shares.iter().map(|(url, _)| url.clone()).collect();
            let count = if is_shares {
                share_urls.len()
            } else {
                pipeline_paths.len()
            };
            if is_shares
                && k.mods == Mods::NONE
                && k.text
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case("o"))
            {
                let url = match &self.surfaces.overlay {
                    Some(Overlay::Shares(s)) => share_urls.get(s.selected).cloned().flatten(),
                    _ => None,
                };
                if let Some(url) = url {
                    self.open_surface_link(&url, Some(&url), fx);
                } else {
                    self.notify(Level::Warn, "this share has no browser URL");
                }
                self.input_chrome();
                return;
            }
            let Some(ok) = maybe_ok else { return };
            let moved_selection = matches!(&ok, keys::OKey::Up | keys::OKey::Down);
            let (_, viewport) = self.readout_extent();
            let page = viewport.max(crate::surfaces::readout::SCROLL_STEP) as i64;
            let mut worktree = None;
            let mut close = false;
            let mut scroll = None;
            let mut copied = false;
            let mut copy_warning: Option<super::links::Refusal> = None;
            match (&mut self.surfaces.overlay, ok) {
                (Some(Overlay::Pipeline(s)), keys::OKey::Up) => {
                    s.selected = s.selected.saturating_sub(1)
                }
                (Some(Overlay::Pipeline(s)), keys::OKey::Down) => {
                    s.selected = s.selected.saturating_add(1).min(count.saturating_sub(1))
                }
                (Some(Overlay::Pipeline(_)), keys::OKey::PageUp) => scroll = Some(-page),
                (Some(Overlay::Pipeline(_)), keys::OKey::PageDown) => scroll = Some(page),
                (Some(Overlay::Pipeline(_)), keys::OKey::Top) => scroll = Some(i64::MIN / 2),
                (Some(Overlay::Pipeline(_)), keys::OKey::Bottom) => scroll = Some(i64::MAX / 2),
                (Some(Overlay::Pipeline(s)), keys::OKey::Enter) => {
                    worktree = pipeline_paths.get(s.selected).cloned();
                    close = worktree.is_some();
                }
                (Some(Overlay::Shares(s)), keys::OKey::Up) => {
                    s.selected = s.selected.saturating_sub(1)
                }
                (Some(Overlay::Shares(s)), keys::OKey::Down) => {
                    s.selected = s.selected.saturating_add(1).min(count.saturating_sub(1))
                }
                (Some(Overlay::Shares(_)), keys::OKey::PageUp) => scroll = Some(-page),
                (Some(Overlay::Shares(_)), keys::OKey::PageDown) => scroll = Some(page),
                (Some(Overlay::Shares(_)), keys::OKey::Top) => scroll = Some(i64::MIN / 2),
                (Some(Overlay::Shares(_)), keys::OKey::Bottom) => scroll = Some(i64::MAX / 2),
                (Some(Overlay::Shares(s)), keys::OKey::Enter) => {
                    let url = share_urls.get(s.selected).cloned().flatten();
                    if let Some(url) = url {
                        // Copying is always allowed (the user may want to
                        // inspect the text elsewhere); only OPENING is gated,
                        // so an address that could not be opened says so.
                        copy_warning = super::links::vet_url(&url, None).err();
                        fx.push(Effect::WriteClipboard(url));
                        copied = true;
                    }
                }
                (_, keys::OKey::Close) => close = true,
                _ => {}
            }
            if copied {
                match copy_warning {
                    None => self.notify(Level::Info, "Share URL copied"),
                    Some(why) => self.notify(
                        Level::Warn,
                        &format!("Share URL copied, but it will not open from here: {why}"),
                    ),
                }
            }
            if let Some(delta) = scroll {
                self.scroll_readout(delta);
            }
            if moved_selection {
                let pipeline = self.pipeline_snapshot().data;
                let board = match (&pipeline, self.surface_geom()) {
                    (Some(view), Some(g)) => self.pipeline_board(view, g.body.w),
                    _ => false,
                };
                let (content, viewport) = self.readout_extent();
                match &mut self.surfaces.overlay {
                    Some(Overlay::Pipeline(s)) => {
                        if let Some(view) = pipeline.as_ref()
                            && let Some((top, height)) =
                                crate::surfaces::pipeline::selected_span(view, s.selected, board)
                        {
                            s.scroll = crate::surfaces::readout::reveal_span(
                                s.scroll, top, height, content, viewport,
                            );
                        }
                    }
                    Some(Overlay::Shares(s)) => {
                        s.scroll = crate::surfaces::readout::reveal_row(
                            s.scroll,
                            s.selected,
                            crate::surfaces::geom::TWO_LINE_ROW_H,
                            content,
                            viewport,
                        );
                    }
                    _ => {}
                }
            }
            if close {
                self.close_overlay();
            }
            if let Some(path) = worktree {
                self.select(crate::model::RowKey::Worktree(path), fx);
            }
            self.input_chrome();
            return;
        }
        if matches!(self.surfaces.overlay, Some(Overlay::Bindings(_))) {
            self.binding_key(maybe_ok, fx);
            return;
        }
        if matches!(self.surfaces.overlay.as_ref(), Some(Overlay::Diff(_))) {
            self.diff_key(k, maybe_ok, fx);
            return;
        }
        if self.calendar_key(k, fx) {
            return;
        }
        if matches!(self.surfaces.overlay, Some(Overlay::Replay(_))) {
            self.replay_key(k, maybe_ok, fx);
            return;
        }
        // The gallery: Esc closes it, every other key is the renderer's.
        if matches!(self.surfaces.overlay, Some(Overlay::Gallery(_))) {
            match maybe_ok {
                Some(keys::OKey::Close) => self.close_overlay(),
                Some(ok) => {
                    if let Some(Overlay::Gallery(gallery)) = &mut self.surfaces.overlay {
                        gallery.key(ok);
                    }
                }
                None => {}
            }
            self.input_chrome();
            return;
        }
        if matches!(self.surfaces.overlay, Some(Overlay::Media(_))) {
            if matches!(maybe_ok, Some(keys::OKey::Close)) {
                self.close_overlay();
            } else if k.mods == Mods::NONE {
                let action = match k.text.as_deref() {
                    Some(" ") => Some(UiAction::MediaPlayPause),
                    Some("n") => Some(UiAction::MediaNext),
                    Some("p") => Some(UiAction::MediaPrevious),
                    Some("s") => Some(UiAction::MediaShuffleToggle),
                    Some("L") => Some(UiAction::MediaLoopCycle),
                    Some("+") => Some(UiAction::MediaVolumeUp),
                    Some("-") => Some(UiAction::MediaVolumeDown),
                    _ => match k.key {
                        Some(Key::Right) => Some(UiAction::MediaSeekForward),
                        Some(Key::Left) => Some(UiAction::MediaSeekBack),
                        _ => None,
                    },
                };
                if let Some(action) = action {
                    self.dispatch(action, fx);
                }
            }
            self.input_chrome();
            return;
        }
        let Some(ok) = maybe_ok else { return };
        // The read-only overlays take Esc and scrolling, nothing else.
        if matches!(
            self.surfaces.overlay,
            Some(Overlay::Usage(_) | Overlay::Monitor(_))
        ) {
            let (_, viewport) = self.readout_extent();
            let page = viewport.max(crate::surfaces::readout::SCROLL_STEP) as i64;
            let step = crate::surfaces::readout::SCROLL_STEP as i64;
            match ok {
                keys::OKey::Close => self.close_overlay(),
                keys::OKey::Up => self.scroll_readout(-step),
                keys::OKey::Down => self.scroll_readout(step),
                keys::OKey::PageUp => self.scroll_readout(-page),
                keys::OKey::PageDown => self.scroll_readout(page),
                keys::OKey::Top => self.scroll_readout(i64::MIN / 2),
                keys::OKey::Bottom => self.scroll_readout(i64::MAX / 2),
                _ => {}
            }
            self.input_chrome();
            return;
        }
        let review_worktree = self.panel_worktree().unwrap_or_default();
        let mut open_pr_url = None;
        let mut open_page_link = None;
        let mut close_pr = false;
        if let Some(Overlay::PullRequest(s)) = &mut self.surfaces.overlay {
            match ok {
                keys::OKey::Close => close_pr = true,
                keys::OKey::Up => s.scroll = s.scroll.saturating_sub(1),
                keys::OKey::Down => s.scroll = s.scroll.saturating_add(1),
                keys::OKey::Tab => {
                    s.step_link(true);
                }
                keys::OKey::BackTab => {
                    s.step_link(false);
                }
                // Enter opens the link the keyboard is on.
                keys::OKey::Enter => {
                    open_page_link = s.link.and_then(|i| s.links().get(i).cloned());
                }
                _ => {}
            }
            if !close_pr && k.key == Some(thegn_term::input::Key::Char('b')) {
                open_pr_url = s.pull_request.as_ref().map(|pr| pr.url.clone());
            }
        }
        if close_pr {
            self.close_overlay();
            self.input_chrome();
            return;
        }
        if let Some(link) = open_page_link {
            self.open_page_link(&link, fx);
            self.input_chrome();
            return;
        }
        if let Some(url) = open_pr_url {
            let link = super::links::LinkInfo {
                shown: url.clone(),
                url,
                cells: Vec::new(),
            };
            self.open_link(&link, fx);
            self.input_chrome();
            return;
        }
        if matches!(self.surfaces.overlay, Some(Overlay::PullRequest(_))) {
            self.input_chrome();
            return;
        }
        if matches!(self.surfaces.overlay, Some(Overlay::Queues(_)))
            && matches!(ok, keys::OKey::Close)
        {
            self.close_overlay();
            self.input_chrome();
            return;
        }
        // Alt+R / Alt+F / Alt+X: rerun all, rerun failed, cancel (the keys of
        // the three buttons; typing goes to the log search).
        if matches!(self.surfaces.overlay, Some(Overlay::Checks(_)))
            && k.mods == Mods::ALT
            && let Some(button) = match k.key {
                Some(Key::Char('r')) => Some(crate::surfaces::checks::CiButton::RerunAll),
                Some(Key::Char('f')) => Some(crate::surfaces::checks::CiButton::RerunFailed),
                Some(Key::Char('x')) => Some(crate::surfaces::checks::CiButton::Cancel),
                Some(Key::Char('t')) => Some(crate::surfaces::checks::CiButton::Trigger),
                _ => None,
            }
        {
            self.checks_action(button.code(), fx);
            return;
        }
        let mut close_checks_overlay = false;
        if let Some(Overlay::Checks(s)) = &mut self.surfaces.overlay {
            let mut fetch_logs = false;
            match ok.clone() {
                keys::OKey::Close => close_checks_overlay = true,
                keys::OKey::Up => {
                    s.selected = s.selected.saturating_sub(1);
                    fetch_logs = true;
                }
                keys::OKey::Down => {
                    s.selected = (s.selected + 1).min(s.checks.len().saturating_sub(1));
                    fetch_logs = true;
                }
                keys::OKey::Edit(e) => {
                    s.search.apply(e);
                    s.log_scroll = 0;
                }
                keys::OKey::Space => {
                    s.search
                        .apply(crate::ui::text_input::Edit::Insert(" ".into()));
                    s.log_scroll = 0;
                }
                _ => {}
            }
            if !close_checks_overlay {
                let req = s
                    .checks
                    .get(s.selected)
                    .and_then(|c| Some((c.run_id.clone()?, c.job_id.clone()?)));
                if fetch_logs && let Some((run, job)) = req {
                    let req = self.surfaces.reqs.issue(ReqKind::Logs);
                    fx.push(Effect::Net(crate::net::NetCmd::ReviewLogs {
                        worktree: review_worktree,
                        run,
                        job,
                        req,
                    }));
                }
            }
        }
        if close_checks_overlay {
            self.close_overlay();
        }
        if matches!(self.surfaces.overlay, Some(Overlay::Checks(_))) || close_checks_overlay {
            self.input_chrome();
            return;
        }
        let (Some(g), scale) = (self.surface_geom(), self.scale) else {
            return;
        };
        let v = self.prefs_values();
        let len = self.surfaces.inbox.len();
        let mut inbox_act = None;
        let mut settings_out = None;
        let mut help_out = None;
        match &mut self.surfaces.overlay {
            Some(Overlay::Help(h)) => {
                help_out = Some(h.key(ok, geom::capacity(g.list, geom::LIST_ROW_H * scale)))
            }
            Some(Overlay::Keymap(s)) => {
                let (_, rows, _) = geom::keymap_areas(g.body, scale);
                help_out = Some(s.key(ok, geom::capacity(rows, geom::LIST_ROW_H * scale)));
            }
            Some(Overlay::Settings(s)) => {
                let (list, _) = geom::theme_areas(g.body, scale);
                settings_out = Some(s.key(ok, &v, geom::capacity(list, geom::THEME_ROW_H * scale)));
            }
            Some(Overlay::Inbox(s)) => {
                s.now = self.now;
                inbox_act =
                    Some(s.key(&ok, len, geom::capacity(g.body, geom::INBOX_ROW_H * scale)));
            }
            Some(Overlay::Diff(_)) => {}
            Some(Overlay::PullRequest(_))
            | Some(Overlay::Queues(_))
            | Some(Overlay::Checks(_))
            | Some(Overlay::Usage(_))
            | Some(Overlay::Monitor(_))
            | Some(Overlay::Calendar(_))
            | Some(Overlay::Bindings(_))
            | Some(Overlay::ThemeBuilder(_))
            | Some(Overlay::Media(_))
            | Some(Overlay::Replay(_))
            | Some(Overlay::Gallery(_))
            | Some(Overlay::Pipeline(_))
            | Some(Overlay::Shares(_))
            | Some(Overlay::SetupWizard(_))
            | Some(Overlay::Search(_))
            | Some(Overlay::Launch(_)) => {}
            None => {}
        }
        if let Some(out) = help_out {
            self.handle_help_out(out, fx);
        }
        if let Some(out) = settings_out {
            self.handle_settings_out(out, fx);
        }
        if let Some(act) = inbox_act {
            self.handle_inbox_act(act, g, scale, fx);
        }
        self.input_chrome();
    }

    fn handle_inbox_act(&mut self, act: Act, g: Geom, scale: f32, fx: &mut Vec<Effect>) {
        match act {
            Act::None => {}
            Act::Close => self.close_overlay(),
            Act::Read(i) => {
                let entry = self.surfaces.inbox.get(i).cloned();
                if let Some(entry) = entry
                    && (entry.remote.is_none() || self.notification_reason().is_none())
                {
                    if let Some(worktree) = entry.worktree.as_deref()
                        && self.worktrees.iter().any(|w| w.path == worktree)
                    {
                        self.select(crate::model::RowKey::Worktree(worktree.to_owned()), fx);
                    }
                    if let Some(url) = entry.url.as_deref() {
                        // A notification's address is not shown beside its title,
                        // so there is no text to disagree with: vetted, then opened.
                        self.open_surface_link(url, None, fx);
                    }
                    if let Some(remote) = entry.remote {
                        if !entry.read
                            && !self.surfaces.inbox.busy()
                            && !self.unresolved.blocks(Affects::Notifications)
                            && let Ok(id) = remote.parse::<i64>()
                        {
                            let req = self.surfaces.reqs.issue(ReqKind::Notification);
                            self.surfaces.inbox.set_busy(true);
                            fx.push(Effect::Net(NetCmd::NotificationRead { id, req }));
                        }
                    } else {
                        self.surfaces.inbox.set_read(i, true);
                    }
                }
            }
            Act::Remove(i) => {
                if self
                    .surfaces
                    .inbox
                    .get(i)
                    .is_some_and(|entry| entry.remote.is_none())
                {
                    self.surfaces.inbox.remove(i);
                }
            }
            Act::MarkAll => {
                self.surfaces.inbox.mark_client_all_read();
                if !self.surfaces.inbox.busy()
                    && !self.unresolved.blocks(Affects::Notifications)
                    && self.notification_reason().is_none()
                    && self.surfaces.inbox.unread() > 0
                {
                    let req = self.surfaces.reqs.issue(ReqKind::Notification);
                    self.surfaces.inbox.set_busy(true);
                    fx.push(Effect::Net(NetCmd::NotificationReadAll { req }));
                }
            }
            Act::ClearAll => {
                self.surfaces.inbox.clear_client();
            }
        }
        let len = self.surfaces.inbox.len();
        if let Some(Overlay::Inbox(s)) = &mut self.surfaces.overlay {
            s.clamp(len, geom::capacity(g.body, geom::INBOX_ROW_H * scale));
        }
    }

    /// Clipboard text for the open overlay's query (swallowed by the others).
    /// `false` when no overlay is open.
    pub(super) fn surface_paste(&mut self, text: &str) -> bool {
        match &mut self.surfaces.overlay {
            None => return false,
            Some(Overlay::Help(h)) => h.paste(text),
            Some(Overlay::Keymap(k)) => k.paste(text),
            Some(Overlay::Checks(s)) => {
                s.search
                    .apply(crate::ui::text_input::Edit::Insert(text.to_owned()));
                s.log_scroll = 0;
            }
            Some(Overlay::Bindings(s)) => {
                s.filter
                    .apply(crate::ui::text_input::Edit::Insert(text.to_owned()));
                s.selected = 0;
                s.top = 0;
            }
            Some(Overlay::Search(_)) => return self.search_overlay_paste(text),
            Some(Overlay::ThemeBuilder(_)) => return self.theme_builder_text(text),
            Some(Overlay::Launch(s)) => {
                s.filter
                    .apply(crate::ui::text_input::Edit::Insert(text.to_owned()));
                s.selected = 0;
                s.top = 0;
            }
            Some(_) => {}
        }
        self.input_chrome();
        true
    }

    /// Committed IME text for the open overlay's query.
    pub(super) fn surface_commit(&mut self, text: &str) {
        match &mut self.surfaces.overlay {
            Some(Overlay::Help(h)) => h.insert(text),
            Some(Overlay::Keymap(k)) => k.insert(text),
            Some(Overlay::Diff(s)) => {
                s.message
                    .apply(crate::ui::text_input::Edit::Insert(text.into()));
            }
            Some(Overlay::Checks(s)) => {
                s.search
                    .apply(crate::ui::text_input::Edit::Insert(text.into()));
                s.log_scroll = 0;
            }
            Some(Overlay::Bindings(s)) => {
                s.filter.set_preedit(None);
                s.filter
                    .apply(crate::ui::text_input::Edit::Insert(text.into()));
                s.selected = 0;
                s.top = 0;
            }
            Some(Overlay::Search(_)) => {
                self.search_overlay_paste(text);
            }
            Some(Overlay::ThemeBuilder(_)) => {
                self.theme_builder_text(text);
            }
            Some(Overlay::Launch(s)) => {
                s.filter.set_preedit(None);
                s.filter
                    .apply(crate::ui::text_input::Edit::Insert(text.to_owned()));
                s.selected = 0;
                s.top = 0;
            }
            _ => {}
        }
        self.input_chrome();
    }

    pub(super) fn notification_result(
        &mut self,
        req: u64,
        all: bool,
        id: Option<i64>,
        result: Result<(), String>,
    ) {
        if !self.surfaces.reqs.accepts(ReqKind::Notification, req) {
            return;
        }
        self.surfaces.reqs.retire(ReqKind::Notification);
        self.surfaces.inbox.set_busy(false);
        match result {
            Ok(()) if all => {
                self.surfaces.inbox.mark_all_read();
                self.surfaces
                    .toasts
                    .push(self.now, Level::Success, "Notifications marked as read");
            }
            Ok(()) => {
                if let Some(id) = id {
                    self.surfaces.inbox.confirm_remote_read(&id.to_string());
                }
                // The view refresh carries the authoritative unread total.
                self.surfaces
                    .toasts
                    .push(self.now, Level::Success, "Notification marked as read");
            }
            Err(error) => self.notify(Level::Warn, &format!("notification update: {error}")),
        }
        self.input_chrome();
    }

    // ---- pointer ------------------------------------------------------------

    /// The pointer is over `h`: a toast being read is kept.
    pub(super) fn surface_hover(&mut self, h: Hit) {
        let id = match h {
            Hit::Surface(SurfaceHit::Toast(i) | SurfaceHit::ToastClose(i)) => self
                .surfaces
                .toasts
                .items()
                .get(usize::from(i))
                .map(|t| t.id),
            _ => None,
        };
        self.surfaces.toasts.set_hover(self.now, id);
    }

    /// A press on `h`. `true` when a surface took it (the page below must not
    /// see it): any press while an overlay is open, and a press on a toast or
    /// a chip at any time.
    pub(super) fn surface_press(
        &mut self,
        h: Hit,
        button: PointerButton,
        fx: &mut Vec<Effect>,
    ) -> bool {
        let left = button == PointerButton::Left;
        if let Hit::Surface(SurfaceHit::TouchKey(key)) = h {
            if left && self.touch_accessory_visible() {
                if key == crate::surfaces::TouchKey::Control {
                    self.touch_control = !self.touch_control;
                    self.input_chrome();
                } else if key == crate::surfaces::TouchKey::Paste {
                    self.touch_control = false;
                    self.input_chrome();
                    self.dispatch(crate::actions::UiAction::Paste, fx);
                } else if key == crate::surfaces::TouchKey::More {
                    self.touch_control = false;
                    self.input_chrome();
                    self.dispatch(crate::actions::UiAction::OpenPalette, fx);
                } else {
                    let key = match key {
                        crate::surfaces::TouchKey::Escape => Some(Key::Escape),
                        crate::surfaces::TouchKey::Tab => Some(Key::Tab),
                        crate::surfaces::TouchKey::Left => Some(Key::Left),
                        crate::surfaces::TouchKey::Down => Some(Key::Down),
                        crate::surfaces::TouchKey::Up => Some(Key::Up),
                        crate::surfaces::TouchKey::Right => Some(Key::Right),
                        crate::surfaces::TouchKey::Control
                        | crate::surfaces::TouchKey::Paste
                        | crate::surfaces::TouchKey::More => None,
                    };
                    let bytes = key.and_then(|key| {
                        let mods = if self.touch_control {
                            Mods::CTRL
                        } else {
                            Mods::NONE
                        };
                        self.focused().and_then(|pane| {
                            thegn_term::input::encode_key(key, mods, &pane.term.modes())
                        })
                    });
                    if let Some(bytes) = bytes {
                        self.send_to_focused(bytes, fx);
                    }
                    self.touch_control = false;
                    self.input_chrome();
                }
            }
            return true;
        }
        if let Hit::Surface(s) = h {
            match s {
                SurfaceHit::ToastClose(i) | SurfaceHit::Toast(i) => {
                    if left
                        && let Some(id) = self
                            .surfaces
                            .toasts
                            .items()
                            .get(usize::from(i))
                            .map(|t| t.id)
                    {
                        self.surfaces.toasts.dismiss(id);
                        self.input_chrome();
                    }
                    return true;
                }
                SurfaceHit::InboxBadge => {
                    if left {
                        self.dispatch_surface(&UiAction::OpenInbox, fx);
                    }
                    return true;
                }
                SurfaceHit::AppKeys => {
                    if left {
                        self.dispatch_surface(&UiAction::ToggleAppKeys, fx);
                    }
                    return true;
                }
                // A changed file's stage or unstage chip.
                SurfaceHit::PanelStage(i) | SurfaceHit::PanelUnstage(i)
                    if self.surfaces.overlay.is_none() =>
                {
                    if left {
                        self.focus_panel_item(super::panel_focus::PanelItem::File(i));
                        let key = if matches!(s, SurfaceHit::PanelStage(_)) {
                            crate::actions::PanelKey::Stage
                        } else {
                            crate::actions::PanelKey::Unstage
                        };
                        self.panel_file_op(key, usize::from(i), fx);
                    }
                    return true;
                }
                // A panel item (a button or a row): the pointer and the keyboard
                // reach the same item, so a press moves the keyboard there too.
                s if self.surfaces.overlay.is_none()
                    && super::panel_focus::item_of_hit(s).is_some() =>
                {
                    if let Some(item) = super::panel_focus::item_of_hit(s) {
                        if left {
                            self.focus_panel_item(item);
                            self.dispatch(super::panel_focus::action_of(item), fx);
                        } else if button == PointerButton::Right
                            && let super::panel_focus::PanelItem::File(i) = item
                        {
                            // A changed file's menu: stage, unstage, discard…
                            self.focus_panel_item(item);
                            let at = self.pointer;
                            self.open_panel_file_menu(usize::from(i), at);
                        }
                    }
                    return true;
                }
                _ => {}
            }
        }
        if self.surfaces.overlay.is_none() {
            return false;
        }
        // The gallery's body is the renderer's: a press there is the
        // renderer's click, at the pointer, on what it last drew.
        if left
            && matches!(h, Hit::Surface(SurfaceHit::Page))
            && let Some(Overlay::Gallery(gallery)) = &mut self.surfaces.overlay
        {
            let (x, y) = self.pointer;
            gallery.click(x, y);
            self.input_chrome();
            return true;
        }
        match h {
            Hit::PaletteOutside => self.close_overlay(),
            Hit::Surface(s) if left => self.surface_click(s, fx),
            _ => {}
        }
        true
    }

    pub(super) fn surface_click(&mut self, s: SurfaceHit, fx: &mut Vec<Effect>) {
        let (Some(g), scale) = (self.surface_geom(), self.scale) else {
            return;
        };
        if matches!(self.surfaces.overlay, Some(Overlay::SetupWizard(_))) {
            match s {
                SurfaceHit::Action(code @ 10..=13) => self.setup_activate(code),
                SurfaceHit::Close => self.close_overlay(),
                _ => {}
            }
            self.input_chrome();
            return;
        }
        if matches!(self.surfaces.overlay, Some(Overlay::ThemeBuilder(_)))
            && !matches!(s, SurfaceHit::Close | SurfaceHit::Panel)
        {
            self.theme_builder_click(s, fx);
            return;
        }
        let v = self.prefs_values();
        let mut settings_out = None;
        let mut preview = None;
        let mut help_out = None;
        let mut inbox_act = None;
        let mut close = false;
        let mut load_diff = false;
        let mut open_pr_url = None;
        let mut diff_action = None;
        let mut checks_action = None;
        let mut search_action = None;
        let mut page_link = None;
        let pipeline_paths: Vec<String> = self
            .pipeline_snapshot()
            .data
            .map(|v| {
                crate::surfaces::pipeline::ordered_rows(&v)
                    .iter()
                    .map(|r| r.worktree_path.clone())
                    .collect()
            })
            .unwrap_or_default();
        let share_count = self.shares_snapshot().data.map_or(0, |v| v.items.len());
        let share_worktrees: Vec<String> = self
            .shares_snapshot()
            .data
            .map(|v| v.items.into_iter().map(|i| i.worktree).collect())
            .unwrap_or_default();
        let share_urls: Vec<Option<String>> = self
            .shares_snapshot()
            .data
            .map(|v| v.items.into_iter().map(|i| i.url).collect())
            .unwrap_or_default();
        let mut shares_worktree = None;
        let mut open_share_url: Option<String> = None;
        let mut calendar_slot: Option<usize> = None;
        let mut search_option: Option<u8> = None;
        let mut pipeline_worktree = None;
        let review_worktree = self.panel_worktree().unwrap_or_default();
        match (&mut self.surfaces.overlay, s) {
            (_, SurfaceHit::Close) => close = true,
            (Some(Overlay::Help(h)), SurfaceHit::Row(i)) => {
                h.sel = usize::from(i);
                h.open_selected();
                h.want_match = false;
            }
            (Some(Overlay::Help(h)), SurfaceHit::Link(i)) => {
                let target = h.measured().links.get(usize::from(i)).map(|l| l.1.clone());
                h.link = Some(usize::from(i));
                if let Some(t) = target {
                    help_out = Some(h.follow(&t));
                }
            }
            (Some(Overlay::Help(h)), SurfaceHit::Page) => h.focus = help::Focus::Page,
            (Some(Overlay::Keymap(k)), SurfaceHit::Row(i)) => {
                k.sel = usize::from(i);
                k.rev += 1;
            }
            (Some(Overlay::Settings(st)), SurfaceHit::Tab(i)) => {
                if let Some(t) = Tab::ALL.get(usize::from(i)) {
                    st.set_tab(*t, &v);
                }
            }
            (Some(Overlay::Settings(st)), SurfaceHit::Row(i)) => {
                if st.tab == Tab::Theme {
                    let (list, _) = geom::theme_areas(g.body, scale);
                    let rows = geom::capacity(list, geom::THEME_ROW_H * scale);
                    // A click keeps the theme it picks: shown, then kept.
                    preview = Some(st.pick_theme(usize::from(i), rows));
                    settings_out = Some(st.commit_theme());
                } else {
                    st.select_row(usize::from(i), &v);
                }
            }
            (Some(Overlay::Settings(st)), SurfaceHit::Control(i)) => {
                settings_out = Some(st.step_row(usize::from(i), Step::Toggle, &v))
            }
            (Some(Overlay::Settings(st)), SurfaceHit::StepDown(i)) => {
                settings_out = Some(st.step_row(usize::from(i), Step::Dec, &v))
            }
            (Some(Overlay::Settings(st)), SurfaceHit::StepUp(i)) => {
                settings_out = Some(st.step_row(usize::from(i), Step::Inc, &v))
            }
            (Some(Overlay::Inbox(st)), SurfaceHit::Row(i)) => {
                st.sel = usize::from(i);
                inbox_act = Some(Act::Read(usize::from(i)));
            }
            (Some(Overlay::Pipeline(st)), SurfaceHit::Row(i)) => {
                st.selected = usize::from(i).min(pipeline_paths.len().saturating_sub(1));
                pipeline_worktree = pipeline_paths.get(st.selected).cloned();
            }
            (Some(Overlay::Shares(st)), SurfaceHit::Row(i)) => {
                st.selected = usize::from(i).min(share_count.saturating_sub(1));
                shares_worktree = share_worktrees.get(st.selected).cloned();
            }
            (Some(Overlay::Shares(_)), SurfaceHit::Link(i)) => {
                open_share_url = share_urls.get(usize::from(i)).cloned().flatten()
            }
            (Some(Overlay::Calendar(_)), SurfaceHit::Row(i)) => {
                calendar_slot = Some(usize::from(i))
            }
            // A click chooses the row; only Enter applies it.
            (Some(Overlay::Bindings(st)), SurfaceHit::Row(i)) => {
                if st.selected != usize::from(i) {
                    st.confirm = None;
                }
                st.selected = usize::from(i);
            }
            (Some(Overlay::Search(st)), SurfaceHit::Row(i)) => {
                st.selected = usize::from(i);
            }
            (Some(Overlay::Search(st)), SurfaceHit::Search) => st.focused_field = 0,
            (Some(Overlay::Search(st)), SurfaceHit::Action(6)) => st.focused_field = 1,
            (Some(Overlay::Search(st)), SurfaceHit::Action(7)) => st.focused_field = 2,
            (Some(Overlay::Search(st)), SurfaceHit::Action(8)) => st.focused_field = 3,
            (Some(Overlay::Search(_)), SurfaceHit::Action(4 | 5)) => search_action = Some(s),
            (Some(Overlay::Search(_)), SurfaceHit::Action(code @ 30..=33)) => {
                search_option = Some(code)
            }
            (Some(Overlay::Launch(st)), SurfaceHit::Row(i)) => st.selected = usize::from(i),
            (Some(Overlay::Launch(st)), SurfaceHit::Action(i @ 10..=14)) => {
                st.kind = crate::surfaces::launch::KindFilter::ALL[usize::from(i - 10)];
                st.selected = 0;
            }
            (Some(Overlay::Inbox(_)), SurfaceHit::Action(0)) => inbox_act = Some(Act::MarkAll),
            (Some(Overlay::Inbox(_)), SurfaceHit::Action(1)) => inbox_act = Some(Act::ClearAll),
            (Some(Overlay::Diff(st)), SurfaceHit::Row(i)) => {
                st.select(usize::from(i));
                st.focus = crate::surfaces::diff::DiffFocus::Diff;
                st.rev = st.rev.wrapping_add(1);
                load_diff = true;
            }
            // A click in the message editor puts the keyboard there.
            (Some(Overlay::Diff(st)), SurfaceHit::Search) => {
                st.focus = crate::surfaces::diff::DiffFocus::Editor;
                st.rev = st.rev.wrapping_add(1);
            }
            (Some(Overlay::Checks(st)), SurfaceHit::Row(i)) => {
                st.selected = usize::from(i).min(st.checks.len().saturating_sub(1));
                st.log_scroll = 0;
                if let Some(c) = st.checks.get(st.selected)
                    && let (Some(run), Some(job)) = (&c.run_id, &c.job_id)
                {
                    let req = self.surfaces.reqs.issue(ReqKind::Logs);
                    fx.push(Effect::Net(crate::net::NetCmd::ReviewLogs {
                        worktree: review_worktree,
                        run: run.clone(),
                        job: job.clone(),
                        req,
                    }));
                }
            }
            (Some(Overlay::PullRequest(st)), SurfaceHit::Action(2)) => {
                open_pr_url = st.pull_request.as_ref().map(|pr| pr.url.clone());
            }
            (Some(Overlay::PullRequest(st)), SurfaceHit::Link(k)) => {
                let k = usize::from(k);
                st.link = Some(k);
                page_link = st.links().get(k).cloned();
            }
            (Some(Overlay::PullRequest(st)), SurfaceHit::Action(3)) => {
                st.thread_filter = st.thread_filter.next();
                st.scroll = st
                    .scroll
                    .min(st.pull_request.as_ref().map_or(0, |pr| pr.threads.len()));
            }
            (Some(Overlay::Diff(_)), SurfaceHit::Action(c)) => diff_action = Some(c),
            (Some(Overlay::Checks(_)), SurfaceHit::Action(c)) => checks_action = Some(c),
            // A click on a diff row selects it; Shift+click extends the range
            // from the row last selected (the unified view only: its rows are
            // the hunk's lines one to one).
            (Some(Overlay::Diff(st)), SurfaceHit::Link(line))
                if self.daemon_features.git_index_v1
                    && st.mode == crate::surfaces::diff::DiffMode::Unified =>
            {
                let rows = match &st.file {
                    crate::surfaces::diff::FileLoad::Ready(b) => {
                        b.hunks.get(st.hunk_selected).map_or(0, |h| h.lines.len())
                    }
                    _ => 0,
                };
                let extend = self.mods.contains(Mods::SHIFT);
                st.select_line(usize::from(line) + 1, rows, extend);
                st.focus = crate::surfaces::diff::DiffFocus::Diff;
            }
            _ => {}
        }
        if let Some(c) = diff_action {
            self.diff_action(c, fx);
        }
        if let Some(c) = checks_action {
            self.checks_action(c, fx);
        }
        if let Some(action) = search_action {
            if let Some(Overlay::Search(state)) = &mut self.surfaces.overlay {
                if action == SurfaceHit::Action(4) {
                    state.mode = crate::surfaces::search::Mode::Replace;
                    state.confirm_apply = false;
                } else {
                    state.confirm_apply = true;
                }
            }
            if action == SurfaceHit::Action(5) {
                self.apply_global_replace(fx);
            }
        }
        if let Some(link) = page_link {
            self.open_page_link(&link, fx);
        }
        if close {
            self.close_overlay();
        }
        if let Some(path) = pipeline_worktree {
            self.select(crate::model::RowKey::Worktree(path), fx);
        }
        if let Some(path) = shares_worktree {
            self.select(crate::model::RowKey::Worktree(path), fx);
        }
        if let Some(url) = open_pr_url {
            let link = super::links::LinkInfo {
                shown: url.clone(),
                url,
                cells: Vec::new(),
            };
            self.open_link(&link, fx);
        }
        if let Some(url) = open_share_url {
            self.open_surface_link(&url, Some(&url), fx);
        }
        if let Some(slot) = calendar_slot {
            self.calendar_click(slot, fx);
        }
        if let Some(code) = search_option {
            self.search_option_click(code);
        }
        if let Some(p) = preview {
            self.set_preview(p);
        }
        if let Some(out) = help_out {
            self.handle_help_out(out, fx);
        }
        if let Some(out) = settings_out {
            self.handle_settings_out(out, fx);
        }
        if let Some(act) = inbox_act {
            self.handle_inbox_act(act, g, scale, fx);
        }
        if load_diff {
            self.load_selected_diff(fx);
        }
        self.input_chrome();
    }

    fn setup_activate(&mut self, code: u8) {
        if let Some(Overlay::SetupWizard(state)) = &mut self.surfaces.overlay {
            state.focused = match code {
                10 => 0,
                12 => 2,
                13 if state.step() == crate::surfaces::setup::Step::Appearance => 3,
                _ => 1,
            };
        }
        match code {
            10 => {
                if let Some(Overlay::SetupWizard(state)) = &mut self.surfaces.overlay {
                    state.back();
                }
            }
            11 => {
                let (step, finished) = match &mut self.surfaces.overlay {
                    Some(Overlay::SetupWizard(state)) => {
                        let step = state.step();
                        (step, !state.advance())
                    }
                    _ => return,
                };
                if finished && step == crate::surfaces::setup::Step::Tour {
                    self.surfaces.prefs.setup_complete = true;
                    self.surfaces.prefs.setup_run_complete = true;
                    self.close_overlay();
                }
            }
            12 => self.close_overlay(),
            13 => {
                if matches!(self.surfaces.overlay.as_ref(), Some(Overlay::SetupWizard(state)) if state.step() == crate::surfaces::setup::Step::Appearance)
                {
                    self.surfaces.setup_return = true;
                    self.close_overlay();
                    self.toggle_overlay(Kind::Settings);
                }
            }
            _ => return,
        }
        self.input_chrome();
    }

    /// Show a theme chosen with a click before it is kept.
    fn set_preview(&mut self, out: settings::Out) {
        if let settings::Out::Preview(name) = out {
            self.set_theme_named(&name);
        }
    }

    /// The wheel over an open overlay. `true` when one is open (it takes the wheel).
    pub(super) fn surface_wheel(&mut self, dy: f32, pixels: bool, fx: &mut Vec<Effect>) -> bool {
        let (Some(g), scale) = (self.surface_geom(), self.scale) else {
            return false;
        };
        if matches!(self.surfaces.overlay, Some(Overlay::SetupWizard(_))) {
            return true;
        }
        let (x, y) = self.pointer;
        let over = |r: thegn_gfx::Rect| x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h;
        let row_h = match self.surfaces.overlay.as_ref().map(Overlay::kind) {
            Some(Kind::Help | Kind::Keymap) => geom::LIST_ROW_H,
            Some(Kind::Settings) => geom::THEME_ROW_H,
            Some(Kind::Inbox) => geom::INBOX_ROW_H,
            Some(
                Kind::Diff
                | Kind::PullRequest
                | Kind::Queues
                | Kind::Checks
                | Kind::Usage
                | Kind::Monitor
                | Kind::Calendar,
            ) => geom::LIST_ROW_H,
            Some(Kind::Pipeline | Kind::Shares) => geom::TWO_LINE_ROW_H,
            Some(Kind::Bindings) => geom::TWO_LINE_ROW_H,
            Some(Kind::Search) => geom::TWO_LINE_ROW_H,
            Some(Kind::Launch) => geom::TWO_LINE_ROW_H,
            Some(Kind::ThemeBuilder) => geom::BUILDER_ROW_H,
            Some(Kind::SetupWizard) => geom::LIST_ROW_H,
            Some(Kind::Media) => geom::LIST_ROW_H,
            Some(Kind::Replay) => geom::LIST_ROW_H,
            Some(Kind::Gallery) => geom::LIST_ROW_H,
            None => return false,
        };
        // Rows to move: a notch is three rows, a touchpad's pixels are exact;
        // what is less than a row waits for the next event.
        let want = if pixels {
            dy / (row_h * scale).max(1.0)
        } else {
            dy * WHEEL_ROWS
        };
        let total = self.surfaces.wheel_rem + want;
        let whole = total.trunc();
        self.surfaces.wheel_rem = total - whole;
        let delta = -(whole as isize);
        let bindings_rows = self.bindings_capacity();
        let readout = self.readout_extent();
        let mut search_page = None;
        match &mut self.surfaces.overlay {
            Some(Overlay::Help(h)) => {
                if over(g.list) {
                    let rows = geom::capacity(g.list, geom::LIST_ROW_H * scale);
                    let max = h.list_len().saturating_sub(rows.max(1));
                    h.top = (h.top as isize + delta).clamp(0, max as isize) as usize;
                    h.rev += 1;
                } else {
                    h.scroll_by(if pixels {
                        -dy
                    } else {
                        -dy * WHEEL_ROWS * geom::LIST_ROW_H * scale
                    });
                }
            }
            Some(Overlay::Keymap(k)) => {
                let (_, area, _) = geom::keymap_areas(g.body, scale);
                k.scroll(delta, geom::capacity(area, geom::LIST_ROW_H * scale));
            }
            Some(Overlay::Settings(st)) => {
                if st.tab == Tab::Theme {
                    let (list, _) = geom::theme_areas(g.body, scale);
                    st.scroll_themes(delta, geom::capacity(list, geom::THEME_ROW_H * scale));
                }
            }
            Some(Overlay::Inbox(st)) => {
                let len = self.surfaces.inbox.len();
                st.scroll(
                    delta,
                    len,
                    geom::capacity(g.body, geom::INBOX_ROW_H * scale),
                );
            }
            Some(Overlay::Diff(st)) => {
                let areas = geom::diff_areas(g.body, scale);
                if x >= areas.split {
                    let count = match &st.file {
                        crate::surfaces::diff::FileLoad::Ready(body) => {
                            body.hunks.get(st.hunk_selected).map_or(0, |h| {
                                if st.mode == crate::surfaces::diff::DiffMode::SideBySide {
                                    crate::surfaces::diff::side_by_side(h).len()
                                } else {
                                    h.lines.len()
                                }
                            })
                        }
                        _ => 0,
                    };
                    // The first row of the lines area is the hunk header.
                    let rows =
                        geom::capacity(areas.lines, geom::diff_line_h(scale)).saturating_sub(1);
                    st.line_top = (st.line_top as isize + delta)
                        .clamp(0, count.saturating_sub(rows.max(1)) as isize)
                        as usize;
                } else {
                    st.top = (st.top as isize + delta).max(0) as usize;
                }
                st.rev = st.rev.wrapping_add(1);
            }
            Some(Overlay::Checks(st)) => {
                let count = st.matching_lines().len();
                st.log_scroll = (st.log_scroll as isize + delta)
                    .clamp(0, count.saturating_sub(1) as isize)
                    as usize;
            }
            Some(Overlay::PullRequest(st)) => {
                st.scroll = (st.scroll as isize + delta).max(0) as usize;
            }
            Some(Overlay::Queues(_)) => {}
            Some(Overlay::Calendar(_)) => {}
            Some(Overlay::ThemeBuilder(_)) => self.theme_builder_wheel(delta),
            Some(Overlay::Usage(st)) => {
                st.scroll = crate::surfaces::readout::clamp_scroll(
                    i64::from(st.scroll) + delta as i64 * geom::LIST_ROW_H as i64,
                    readout.0,
                    readout.1,
                );
            }
            Some(Overlay::Monitor(st)) => {
                st.scroll = crate::surfaces::readout::clamp_scroll(
                    i64::from(st.scroll) + delta as i64 * geom::LIST_ROW_H as i64,
                    readout.0,
                    readout.1,
                );
            }
            Some(Overlay::Pipeline(st)) => {
                st.scroll = crate::surfaces::readout::clamp_scroll(
                    i64::from(st.scroll) + delta as i64 * geom::TWO_LINE_ROW_H as i64,
                    readout.0,
                    readout.1,
                );
            }
            Some(Overlay::Shares(st)) => {
                st.scroll = crate::surfaces::readout::clamp_scroll(
                    i64::from(st.scroll) + delta as i64 * geom::TWO_LINE_ROW_H as i64,
                    readout.0,
                    readout.1,
                );
            }
            Some(Overlay::Bindings(state)) => {
                let old = state.selected;
                state.scroll(delta, bindings_rows);
                if state.selected != old {
                    state.confirm = None;
                }
            }
            Some(Overlay::Search(state)) => {
                let count = super::search_global::list_len(state);
                let old = state.selected;
                state.selected = (state.selected as isize + delta)
                    .clamp(0, count.saturating_sub(1) as isize)
                    as usize;
                if state.mode == crate::surfaces::search::Mode::Search
                    && state.selected > old
                    && state.truncated
                    && !state.in_flight
                    && state.results.len() < 2000
                    && state.selected + 1 == state.results.len()
                {
                    search_page = Some(state.results.len());
                }
            }
            Some(
                Overlay::SetupWizard(_)
                | Overlay::Media(_)
                | Overlay::Replay(_)
                | Overlay::Gallery(_),
            ) => {}
            Some(Overlay::Launch(state)) => {
                let count = state.filtered().len();
                state.selected = (state.selected as isize + delta)
                    .clamp(0, count.saturating_sub(1) as isize)
                    as usize;
                let error_h = if state.error.is_some() {
                    geom::PICKER_ERROR_H
                } else {
                    0.0
                };
                let visible = ((g.body.h / scale.max(0.001)
                    - crate::ui::tokens::size::CONTROL_H
                    - crate::ui::tokens::space::XS
                    - error_h)
                    / geom::TWO_LINE_ROW_H)
                    .floor()
                    .max(1.0) as usize;
                state.top = state
                    .top
                    .min(state.selected)
                    .max(state.selected.saturating_add(1).saturating_sub(visible))
                    .min(count.saturating_sub(visible));
            }
            None => return false,
        }
        if let Some(offset) = search_page {
            self.submit_global_search(offset, fx);
        }
        self.input_chrome();
        true
    }
}

#[cfg(test)]
mod tests;
