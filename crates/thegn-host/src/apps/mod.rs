//! App tabs — a generic framework for hosting full sibling TUIs as top-level
//! tabs alongside the `work` IDE. Apps register in [`registry::APP_BUILDERS`];
//! one is registered today: **`observe`**, the gtui dashboards tile
//! ([`start_slot_tile`] → [`build_observe_tile`] →
//! `gtui_embed::embed::ObserveTile`), which [`AppHost::from_config`] gives a
//! slot when `[observe]` is enabled. It is live code, not scaffolding — the
//! run loop drives it (input routing, frame takeover, the app-event channel).
//! What *is* speculative is the plural: the slot vector, chip strip, and
//! multi-tab switching are built for more apps than the one that exists.
//!
//! Each app implements [`tg_kit::AppTile`] and is driven by the host loop the
//! same way standalone runs drive it: [`pump`] folds async results delivered
//! via a [`ChangeHook`] (wired to the host's `TerminalWaker`), [`render`]
//! paints a ratatui buffer, and [`bridge::blit`] copies that buffer into the
//! termwiz surface. Apps lazy-start on first focus; only the focused tile
//! renders and pumps.
//!
//! This module is the host-side machinery (the bridge, the input translator,
//! the slot bookkeeping, and the live-`Palette` → [`tg_kit::Theme`] converter).
//! Run-loop wiring (input routing, frame takeover, the app-event channel) hangs
//! off [`AppHost`].
//!
//! [`pump`]: tg_kit::AppTile::pump
//! [`render`]: tg_kit::AppTile::render
//! [`ChangeHook`]: tg_kit::ChangeHook

pub mod bridge;
pub mod input;
pub(crate) mod plugin;
pub mod registry;

use tg_kit::ratatui::buffer::Buffer;
use tg_kit::{AppTile, Theme};
use thegn_core::theme::Palette;

static OBSERVE_HOST_FEED: std::sync::OnceLock<gtui_embed::embed::HostFeed> =
    std::sync::OnceLock::new();
static OBSERVE_FEED_ARMED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// The process-wide Observe host feed: filled by the stats ticker from startup
/// while `[observe]` is enabled, read by every Observe tile built since.
pub(crate) fn observe_host_feed() -> &'static gtui_embed::embed::HostFeed {
    OBSERVE_HOST_FEED.get_or_init(gtui_embed::embed::HostFeed::new)
}

/// Push one masthead sample (called by the stats ticker for every sample).
pub(crate) fn feed_observe_sample(
    at_ms: u64,
    snap: &thegn_metrics::StatsSnapshot,
    cadence_secs: f64,
) {
    feed_if_armed(
        &OBSERVE_FEED_ARMED,
        observe_host_feed(),
        at_ms,
        snap,
        cadence_secs,
    );
}

fn set_observe_feed_visible(enabled: bool, visible: bool) {
    set_feed_visibility(&OBSERVE_FEED_ARMED, enabled, visible);
}

fn set_feed_visibility(armed: &std::sync::atomic::AtomicBool, enabled: bool, visible: bool) {
    armed.store(enabled && visible, std::sync::atomic::Ordering::Release);
}

fn feed_if_armed(
    armed: &std::sync::atomic::AtomicBool,
    feed: &gtui_embed::embed::HostFeed,
    at_ms: u64,
    snap: &thegn_metrics::StatsSnapshot,
    cadence_secs: f64,
) {
    if !armed.load(std::sync::atomic::Ordering::Acquire) {
        return;
    }
    if crate::e2e_freeze::active() {
        let frozen = crate::e2e_freeze::stats();
        feed.push(at_ms as f64 / 1000.0, &frozen, cadence_secs);
    } else {
        feed.push(at_ms as f64 / 1000.0, snap, cadence_secs);
    }
}

fn arm_feed(
    armed: &std::sync::atomic::AtomicBool,
    feed: &gtui_embed::embed::HostFeed,
    enabled: bool,
) {
    let was = armed.swap(enabled, std::sync::atomic::Ordering::AcqRel);
    if was && !enabled {
        feed.clear();
    }
}

/// Which top-level tab is active. `Work` is the existing worktree IDE chrome;
/// `Tile(i)` is the app in slot `i`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveApp {
    Work,
    Tile(usize),
}

/// Whether a bracketed paste belongs to an embedded app or may fall through
/// to the worktree terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteRoute {
    NotHandled,
    Consumed,
}

/// The lifecycle of an app slot. Apps cost nothing until first focused.
pub enum SlotState {
    /// Not yet constructed.
    Unloaded,
    /// Construction kicked off (e.g. a daemon connect on a blocking task);
    /// the chip shows a spinner until the tile arrives.
    // `observe` builds synchronously in `start_slot_tile`, so nothing takes the
    // async-start path yet; kept for the first tile that connects off-thread.
    #[allow(dead_code)]
    Starting,
    /// Live and drivable.
    Running(Box<dyn AppTile>),
    /// Construction or the connection failed; carries a user-facing reason.
    /// The cause is logged at build time and shown on a masthead chip click
    /// (`AppHost::tab_failure_status`).
    Failed(String),
}

impl SlotState {
    pub fn tile_mut(&mut self) -> Option<&mut (dyn AppTile + 'static)> {
        match self {
            SlotState::Running(t) => Some(t.as_mut()),
            _ => None,
        }
    }
}

/// One app tab.
pub struct AppSlot {
    /// Stable id / config key for an embedded app tab.
    pub id: String,
    /// Chip label fallback before the tile is running (the running tile's
    /// `title()` takes over, badges included).
    pub label: String,
    pub state: SlotState,
    /// The last visibility told to the tile (`None` until first told), so
    /// [`AppHost::sync_visibility`] only calls `on_visible` on a change.
    visible_told: Option<bool>,
    /// Shared with the tile's async change hook so hidden results cannot wake
    /// the host loop.
    change_wake_enabled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The last focus state told to the tile. The initial hidden state is
    /// recorded without sending a focus-loss callback.
    focus_told: Option<bool>,
    /// The last dimensions delivered through `on_resize`.
    last_size: Option<(u16, u16)>,
    plugin_binding: Option<PluginBinding>,
    /// Palette generation last delivered to this running tile.
    theme_told: Option<u64>,
    /// The last rendered buffer, re-blitted on frames where the tile reported
    /// no change.
    pub last_buf: Option<Buffer>,
}

type PluginBinding = (
    std::sync::Weak<std::sync::Mutex<plugin::AppState>>,
    plugin::Rebind,
);

impl AppSlot {
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> AppSlot {
        AppSlot {
            id: id.into(),
            label: label.into(),
            state: SlotState::Unloaded,
            visible_told: None,
            change_wake_enabled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            focus_told: None,
            last_size: None,
            plugin_binding: None,
            theme_told: None,
            last_buf: None,
        }
    }

    /// The chip text: the running tile's live title (badge included) or the
    /// configured fallback label.
    pub fn chip_label(&self) -> String {
        match &self.state {
            SlotState::Running(t) => t.title(),
            SlotState::Starting => format!("{}…", self.label),
            // The cause is logged when the build fails; a tab chip has no
            // room for it.
            SlotState::Failed(_) => format!("{} (failed)", self.label),
            _ => self.label.clone(),
        }
    }
}

impl Drop for AppSlot {
    fn drop(&mut self) {
        self.change_wake_enabled
            .store(false, std::sync::atomic::Ordering::Release);
        if let SlotState::Running(tile) = &mut self.state
            && let Err(_panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                tile.shutdown();
            }))
        {
            tracing::warn!(
                target: "thegn::apps",
                app = %self.id,
                "app shutdown panicked"
            );
        }
    }
}

/// The set of app tabs and which one is active. Lives on the host App state.
pub struct AppHost {
    pub slots: Vec<AppSlot>,
    pub active: ActiveApp,
    tab_order: Vec<ActiveApp>,
    default_tab: String,
    plugin_default_pending: bool,
    observe_config_snapshot: thegn_core::config_observe::ObserveConfig,
    observe_enabled: bool,
}

impl AppHost {
    /// Build from an explicit slot list. `from_config` is what the host calls;
    /// this stays as the seam tests and future callers construct through.
    #[allow(dead_code)]
    pub fn new(slots: Vec<AppSlot>) -> AppHost {
        let tab_order = std::iter::once(ActiveApp::Work)
            .chain((0..slots.len()).map(ActiveApp::Tile))
            .collect();
        AppHost {
            slots,
            active: ActiveApp::Work,
            tab_order,
            default_tab: "work".into(),
            plugin_default_pending: false,
            observe_config_snapshot: thegn_core::config_observe::ObserveConfig::default(),
            observe_enabled: false,
        }
    }

    pub fn from_config(cfg: &thegn_core::config::Config) -> AppHost {
        let mut host = AppHost::new(Vec::new());
        host.reconcile(cfg);
        host
    }

    /// Reconcile config against stable app ids. Existing enabled slots (and
    /// their live tiles) survive reorder; removed slots are dropped, and new
    /// slots remain lazy. An unchanged default preserves the user's selection.
    /// When the configured default changes, it takes effect immediately. If
    /// the active tile is removed or disabled, the configured default wins.
    pub fn reconcile(&mut self, cfg: &thegn_core::config::Config) {
        self.observe_enabled = cfg.observe.enabled;
        arm_feed(
            &OBSERVE_FEED_ARMED,
            observe_host_feed(),
            cfg.observe.enabled && self.active_id() == Some("observe"),
        );
        if self.observe_config_snapshot != cfg.observe {
            if let Some(slot) = self.slots.iter_mut().find(|slot| slot.id == "observe") {
                *slot = AppSlot::new(slot.id.clone(), slot.label.clone());
            }
            self.observe_config_snapshot = cfg.observe.clone();
        }
        let active_id = self.active_id().map(str::to_owned);
        let previous_default = self.default_tab.clone();
        if thegn_core::config::AppsConfig::is_plugin_tab_id(&cfg.apps.default_tab)
            && cfg.apps.default_tab != self.default_tab
        {
            self.plugin_default_pending = true;
        }
        let default_id = if thegn_core::config::AppsConfig::is_plugin_tab_id(&cfg.apps.default_tab)
        {
            cfg.apps.default_tab.clone()
        } else {
            cfg.apps.normalized_default_tab(cfg.observe.enabled)
        };
        let enabled_ids: std::collections::HashSet<&str> =
            registry::enabled(cfg).map(|builder| builder.id).collect();
        let plugin_ids: Vec<String> = self
            .slots
            .iter()
            .filter(|slot| slot.id.starts_with("plugin:"))
            .map(|slot| slot.id.clone())
            .collect();
        let mut tab_ids = Vec::new();
        for id in cfg
            .apps
            .tab_order
            .iter()
            .cloned()
            .chain(cfg.apps.effective_tab_order(cfg.observe.enabled))
            .chain(plugin_ids.iter().cloned())
        {
            if (id == "work" || enabled_ids.contains(id.as_str()) || plugin_ids.contains(&id))
                && !tab_ids.contains(&id)
            {
                tab_ids.push(id);
            }
        }
        let wanted_slots: Vec<&str> = tab_ids
            .iter()
            .filter(|id| id.as_str() != "work")
            .map(String::as_str)
            .collect();
        let wanted_order: Vec<&str> = tab_ids.iter().map(String::as_str).collect();
        let current_slots: Vec<&str> = self.slots.iter().map(|slot| slot.id.as_str()).collect();
        let current_order: Vec<&str> = self
            .tab_order
            .iter()
            .filter_map(|target| match target {
                ActiveApp::Work => Some("work"),
                ActiveApp::Tile(index) => self.slots.get(*index).map(|slot| slot.id.as_str()),
            })
            .collect();
        if default_id == previous_default
            && current_slots == wanted_slots
            && current_order == wanted_order
        {
            return;
        }
        let mut old_slots: std::collections::HashMap<String, AppSlot> = self
            .slots
            .drain(..)
            .map(|slot| (slot.id.clone(), slot))
            .collect();
        let mut slots = Vec::new();
        for id in &tab_ids {
            if id.starts_with("plugin:") {
                if let Some(slot) = old_slots.remove(id) {
                    slots.push(slot);
                }
                continue;
            }
            if !enabled_ids.contains(id.as_str()) {
                continue;
            }
            let Some(builder) = registry::builder(id) else {
                continue;
            };
            slots.push(
                old_slots
                    .remove(builder.id)
                    .unwrap_or_else(|| AppSlot::new(builder.id, builder.label)),
            );
        }
        self.slots = slots;
        self.tab_order = tab_ids
            .iter()
            .filter_map(|id| {
                if id == "work" {
                    Some(ActiveApp::Work)
                } else {
                    self.slots
                        .iter()
                        .position(|slot| slot.id == *id)
                        .map(ActiveApp::Tile)
                }
            })
            .collect();
        if self.tab_order.is_empty() {
            self.tab_order.push(ActiveApp::Work);
        }
        let target_for = |id: &str, slots: &[AppSlot]| {
            if id == "work" {
                Some(ActiveApp::Work)
            } else {
                slots
                    .iter()
                    .position(|slot| slot.id == id)
                    .map(ActiveApp::Tile)
            }
        };
        let selected = if default_id != previous_default {
            target_for(&default_id, &self.slots)
        } else {
            active_id
                .as_deref()
                .and_then(|id| target_for(id, &self.slots))
        };
        self.active = selected
            .or_else(|| target_for(&default_id, &self.slots))
            .unwrap_or(ActiveApp::Work);
        self.default_tab = default_id;
        self.sync_change_wake_gate();
        set_observe_feed_visible(self.observe_enabled, self.active_id() == Some("observe"));
    }

    pub(crate) fn sync_plugins(
        &mut self,
        loading: bool,
        descriptors: Vec<plugin::AppTabDescriptor>,
        focus_request: Option<String>,
        cfg: &thegn_core::config::Config,
    ) -> bool {
        if loading {
            let mut changed = false;
            for slot in &self.slots {
                if let Some((shared, _)) = &slot.plugin_binding
                    && let Some(shared) = shared.upgrade()
                {
                    let mut app = shared.lock().unwrap_or_else(|error| error.into_inner());
                    if app.ready || app.writer.is_some() {
                        app.writer = None;
                        app.ready = false;
                        app.epoch = app.epoch.wrapping_add(1);
                        changed = true;
                    }
                }
            }
            return changed;
        }
        let desired: std::collections::HashSet<String> = descriptors
            .iter()
            .map(|descriptor| descriptor.id.clone())
            .collect();
        let active_id = self.active_id().unwrap_or("work").to_owned();
        let before_ids: Vec<String> = self.slots.iter().map(|slot| slot.id.clone()).collect();
        let mut changed = false;
        self.slots.retain(|slot| {
            let keep = !slot.id.starts_with("plugin:") || desired.contains(&slot.id);
            changed |= !keep;
            keep
        });
        for descriptor in descriptors {
            if let Some(slot) = self.slots.iter_mut().find(|slot| slot.id == descriptor.id) {
                if let Some((old, rebind)) = &mut slot.plugin_binding
                    && !old.ptr_eq(&std::sync::Arc::downgrade(&descriptor.shared))
                {
                    *rebind.lock().unwrap_or_else(|error| error.into_inner()) = Some((
                        descriptor.surface.clone(),
                        descriptor.label.clone(),
                        descriptor.shared.clone(),
                    ));
                    *old = std::sync::Arc::downgrade(&descriptor.shared);
                    slot.label = descriptor.label;
                    slot.last_buf = None;
                    changed = true;
                }
            } else {
                let mut slot = AppSlot::new(descriptor.id.clone(), descriptor.label.clone());
                let theme = kit_theme(&crate::chrome::palette_snapshot());
                let tile = plugin::PluginTile::new(
                    descriptor.id,
                    descriptor.surface,
                    descriptor.label,
                    descriptor.shared.clone(),
                    theme,
                );
                slot.plugin_binding = Some((
                    std::sync::Arc::downgrade(&descriptor.shared),
                    tile.rebind_handle(),
                ));
                slot.state = SlotState::Running(Box::new(tile));
                slot.theme_told = Some(crate::chrome::palette_generation());
                self.slots.push(slot);
                changed = true;
            }
        }
        let after_ids: Vec<String> = self.slots.iter().map(|slot| slot.id.clone()).collect();
        let mut order = Vec::new();
        for id in cfg
            .apps
            .tab_order
            .iter()
            .map(String::as_str)
            .chain(std::iter::once("work"))
            .chain(after_ids.iter().map(String::as_str))
        {
            let target = if id == "work" {
                Some(ActiveApp::Work)
            } else {
                self.slots
                    .iter()
                    .position(|slot| slot.id == id)
                    .map(ActiveApp::Tile)
            };
            if let Some(target) = target
                && !order.contains(&target)
            {
                order.push(target);
            }
        }
        if self.tab_order != order {
            self.tab_order = order;
            changed = true;
        }
        let previous_active = self.active;
        self.active = if active_id == "work" {
            ActiveApp::Work
        } else {
            self.slots
                .iter()
                .position(|slot| slot.id == active_id)
                .map(ActiveApp::Tile)
                .unwrap_or(ActiveApp::Work)
        };
        if self.plugin_default_pending
            && let Some(index) = self
                .slots
                .iter()
                .position(|slot| slot.id == cfg.apps.default_tab)
        {
            self.active = ActiveApp::Tile(index);
            self.plugin_default_pending = false;
            changed = true;
        }
        let mut focus_applied = false;
        if let Some(id) = focus_request
            && let Some(index) = self.slots.iter().position(|slot| slot.id == id)
        {
            self.active = ActiveApp::Tile(index);
            focus_applied = true;
        }
        changed |= self.active != previous_active || before_ids != after_ids || focus_applied;
        if self.active != previous_active || before_ids != after_ids {
            self.sync_change_wake_gate();
        }
        changed
    }

    pub fn active_id(&self) -> Option<&str> {
        match self.active {
            ActiveApp::Work => Some("work"),
            ActiveApp::Tile(index) => self.slots.get(index).map(|slot| slot.id.as_str()),
        }
    }

    pub fn tab_labels(&self) -> Vec<String> {
        self.tab_order
            .iter()
            .map(|target| match *target {
                ActiveApp::Work => "work".to_string(),
                ActiveApp::Tile(i) => self
                    .slots
                    .get(i)
                    .map(AppSlot::chip_label)
                    .unwrap_or_else(|| "?".into()),
            })
            .collect()
    }

    pub fn active_tab_index(&self) -> usize {
        self.tab_order
            .iter()
            .position(|target| *target == self.active)
            .unwrap_or(0)
    }

    pub fn tab_target(&self, index: usize) -> Option<ActiveApp> {
        self.tab_order.get(index).copied()
    }

    /// The status line for a tab whose tile failed to build, or `None` when the
    /// target is `work` or a tile that is not in the failed state. The chip only
    /// has room for "(failed)"; a click on it surfaces the reason here.
    pub(crate) fn tab_failure_status(&self, target: ActiveApp) -> Option<String> {
        let ActiveApp::Tile(i) = target else {
            return None;
        };
        let slot = self.slots.get(i)?;
        match &slot.state {
            SlotState::Failed(reason) => Some(format!("{} failed to load: {reason}", slot.label)),
            _ => None,
        }
    }

    /// How many app tabs exist (Work + enabled tiles). With just one, the
    /// Alt+digit switch chords are pointless and the loop lets them fall
    /// through to the worktree-slot jumps.
    pub fn tab_count(&self) -> usize {
        self.tab_order.len()
    }

    pub fn cycle(&self, active: ActiveApp, delta: isize) -> ActiveApp {
        if self.tab_order.is_empty() {
            return ActiveApp::Work;
        }
        let cur = self
            .tab_order
            .iter()
            .position(|target| *target == active)
            .unwrap_or(0) as isize;
        let next = (cur + delta).rem_euclid(self.tab_order.len() as isize) as usize;
        self.tab_order[next]
    }

    pub(crate) fn active_is_plugin(&self) -> bool {
        self.active_id().is_some_and(|id| id.starts_with("plugin:"))
    }

    pub(crate) fn command_active(&mut self, command: &str) -> bool {
        let ActiveApp::Tile(index) = self.active else {
            return false;
        };
        let Some(slot) = self.slots.get_mut(index) else {
            return false;
        };
        let Some(tile) = slot.state.tile_mut() else {
            return false;
        };
        let handled = tile.command(command);
        if handled {
            slot.last_buf = None;
        }
        handled
    }

    /// Active app caret mapped into the compositor's vertical band.
    pub(crate) fn active_cursor_in_band(
        &mut self,
        top: usize,
        width: usize,
        bottom: usize,
    ) -> Option<(usize, usize)> {
        self.active_tile_mut()
            .and_then(|tile| tile.cursor())
            .and_then(|(x, y)| {
                let (x, y) = (usize::from(x), top + usize::from(y));
                (x < width && y < bottom).then_some((x, y))
            })
    }

    /// The active tile, if an app tab (not `work`) is focused and running.
    pub fn active_tile_mut(&mut self) -> Option<&mut (dyn AppTile + 'static)> {
        match self.active {
            ActiveApp::Tile(i) => self.slots.get_mut(i).and_then(|s| s.state.tile_mut()),
            ActiveApp::Work => None,
        }
    }

    /// Select a top-level tab. Visibility callbacks and cache invalidation are
    /// synchronized by `sync_visibility` on the next loop turn.
    pub fn set_active(&mut self, target: ActiveApp) {
        self.active = target;
        self.sync_change_wake_gate();
        set_observe_feed_visible(self.observe_enabled, self.active_id() == Some("observe"));
    }

    fn sync_change_wake_gate(&self) {
        for (index, slot) in self.slots.iter().enumerate() {
            slot.change_wake_enabled.store(
                self.active == ActiveApp::Tile(index),
                std::sync::atomic::Ordering::Release,
            );
        }
    }

    /// Deliver a key event to the active tile. Returns whether a tile owned it.
    pub fn handle_active_input(&mut self, event: tg_kit::InputEvent) -> bool {
        let ActiveApp::Tile(index) = self.active else {
            return false;
        };
        let Some(slot) = self.slots.get_mut(index) else {
            return true;
        };
        let Some(tile) = slot.state.tile_mut() else {
            return true;
        };
        match tile.handle_input(event) {
            tg_kit::InputResult::Ignored => {}
            tg_kit::InputResult::Consumed => slot.last_buf = None,
            tg_kit::InputResult::Exit => {
                slot.last_buf = None;
                slot.change_wake_enabled
                    .store(false, std::sync::atomic::Ordering::Release);
                self.active = ActiveApp::Work;
            }
        }
        true
    }

    /// Render the active tile into its cached buffer, returning it for blitting.
    /// `area` is the tile-local rectangle (origin zero) in the host surface.
    pub(crate) fn prepare_active_size(&mut self, width: u16, height: u16) {
        let ActiveApp::Tile(index) = self.active else {
            return;
        };
        let Some(slot) = self.slots.get_mut(index) else {
            return;
        };
        let SlotState::Running(tile) = &mut slot.state else {
            return;
        };
        if slot.last_size != Some((width, height)) {
            tile.on_resize(width, height);
            slot.last_size = Some((width, height));
            slot.last_buf = None;
        }
    }

    pub fn render_active(&mut self, area: tg_kit::ratatui::layout::Rect) -> Option<&Buffer> {
        self.prepare_active_size(area.width, area.height);
        let ActiveApp::Tile(index) = self.active else {
            return None;
        };
        let slot = self.slots.get_mut(index)?;
        let SlotState::Running(tile) = &mut slot.state else {
            slot.last_buf = None;
            slot.last_size = None;
            return None;
        };
        if slot.last_buf.is_none() || tile.wants_redraw() {
            let buf = slot.last_buf.get_or_insert_with(|| Buffer::empty(area));
            if buf.area == area {
                buf.reset();
            } else {
                *buf = Buffer::empty(area);
            }
            tile.render(area, buf);
        }
        slot.last_buf.as_ref()
    }

    /// Deliver a bracketed paste to the visible tile. An active tile owns the
    /// paste even when it is still loading, has failed, or ignores the event:
    /// allowing it to fall through could inject text into the hidden shell.
    pub fn route_paste(&mut self, text: &str) -> PasteRoute {
        let ActiveApp::Tile(index) = self.active else {
            return PasteRoute::NotHandled;
        };
        let Some(slot) = self.slots.get_mut(index) else {
            return PasteRoute::Consumed;
        };
        if let SlotState::Running(tile) = &mut slot.state {
            slot.last_buf = None;
            if tile.handle_input(tg_kit::InputEvent::Paste(text.to_owned()))
                == tg_kit::InputResult::Exit
            {
                slot.change_wake_enabled
                    .store(false, std::sync::atomic::Ordering::Release);
                self.active = ActiveApp::Work;
            }
        }
        PasteRoute::Consumed
    }

    /// Tell each running tile whether it is the visible and focused tab,
    /// on change only.
    /// Hidden tiles must stop periodic work (see `AppTile::on_visible`). Cheap
    /// (a flag compare per slot), so the loop calls it every iteration rather
    /// than hooking each place `active` is assigned.
    pub fn sync_visibility(&mut self) -> bool {
        let active = self.active;
        let mut observe_shown = false;
        let generation = crate::chrome::palette_generation();
        let mut theme = None;
        let mut theme_thunk = || {
            theme
                .get_or_insert_with(|| kit_theme(&crate::chrome::palette_snapshot()))
                .clone()
        };
        for (i, slot) in self.slots.iter_mut().enumerate() {
            notify_slot_theme(slot, generation, &mut theme_thunk);
            let SlotState::Running(tile) = &mut slot.state else {
                slot.visible_told = None;
                slot.focus_told = None;
                slot.theme_told = None;
                slot.last_buf = None;
                slot.last_size = None;
                continue;
            };
            let visible = active == ActiveApp::Tile(i);
            slot.change_wake_enabled
                .store(visible, std::sync::atomic::Ordering::Release);
            if visible {
                if slot.visible_told != Some(true) {
                    slot.visible_told = Some(true);
                    slot.last_buf = None;
                    tile.on_visible(true);
                    observe_shown |= slot.id == "observe";
                }
                if slot.focus_told != Some(true) {
                    slot.focus_told = Some(true);
                    tile.on_focus(true);
                }
            } else {
                if slot.focus_told == Some(true) {
                    slot.focus_told = Some(false);
                    tile.on_focus(false);
                } else if slot.focus_told.is_none() {
                    slot.focus_told = Some(false);
                }
                if slot.visible_told != Some(false) {
                    slot.visible_told = Some(false);
                    tile.on_visible(false);
                }
            }
        }
        set_observe_feed_visible(self.observe_enabled, self.active_id() == Some("observe"));
        observe_shown
    }

    /// Pump only plugin slots; Observe keeps its existing app-channel path.
    pub(crate) fn pump_plugins(&mut self) -> bool {
        let ActiveApp::Tile(index) = self.active else {
            return false;
        };
        let Some(slot) = self.slots.get_mut(index) else {
            return false;
        };
        if !slot.id.starts_with("plugin:") {
            return false;
        }
        if let SlotState::Running(tile) = &mut slot.state {
            let changed = tile.pump();
            if changed {
                slot.last_buf = None;
            }
            changed
        } else {
            false
        }
    }

    /// Pump the built-in Observe tile from its existing app-change channel.
    pub(crate) fn pump_observe(&mut self) -> bool {
        let ActiveApp::Tile(index) = self.active else {
            return false;
        };
        let Some(slot) = self.slots.get_mut(index) else {
            return false;
        };
        if slot.id != "observe" {
            return false;
        }
        if let SlotState::Running(tile) = &mut slot.state {
            let changed = tile.pump();
            if changed {
                slot.last_buf = None;
            }
            changed
        } else {
            false
        }
    }

    /// Drive every running tile's `pump` (cheap channel drain). Returns whether
    /// the active tile changed (the only one that triggers a redraw).
    #[cfg(test)]
    pub fn pump_all(&mut self) -> bool {
        let active_idx = match self.active {
            ActiveApp::Tile(i) => Some(i),
            ActiveApp::Work => None,
        };
        let mut active_dirty = false;
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if let SlotState::Running(t) = &mut slot.state {
                let changed = t.pump();
                if changed {
                    slot.last_buf = None;
                }
                if Some(i) == active_idx {
                    active_dirty |= changed;
                }
            }
        }
        active_dirty
    }
}

/// Construct an unloaded slot's tile by id (`observe`), storing it as
/// `Running`. Returns whether a tile was built. All the per-app wiring lives here
/// so the run-loop call site (`ensure_app_loaded`) stays a thin dispatch — both
/// `run.rs` and this dispatch are on a tokio runtime thread, so
/// `Handle::current()` is valid. Unknown ids no-op (unreachable: `from_config`
/// only creates slots the registry can build).
pub fn start_slot_tile(
    slot: &mut AppSlot,
    idx: usize,
    app_tx: &tokio::sync::mpsc::UnboundedSender<usize>,
    waker: &termwiz::terminal::TerminalWaker,
    cfg: &thegn_core::config::Config,
    visible: bool,
) -> bool {
    // Plugin ids have no registry builder; sync_plugins installs them as Running.
    if slot.id.starts_with("plugin:") {
        return false;
    }
    match registry::builder(&slot.id) {
        Some(b) => {
            slot.change_wake_enabled
                .store(visible, std::sync::atomic::Ordering::Release);
            let generation = crate::chrome::palette_generation();
            let hook = app_change_hook(app_tx, idx, waker, slot.change_wake_enabled.clone());
            record_build_result_at_generation(
                slot,
                (b.build)(hook, cfg, tokio::runtime::Handle::current()),
                generation,
            )
        }
        None => false,
    }
}

#[cfg(test)]
fn record_build_result(slot: &mut AppSlot, result: Result<Box<dyn AppTile>, String>) -> bool {
    record_build_result_at_generation(slot, result, crate::chrome::palette_generation())
}

fn record_build_result_at_generation(
    slot: &mut AppSlot,
    result: Result<Box<dyn AppTile>, String>,
    generation: u64,
) -> bool {
    match result {
        Ok(tile) => {
            slot.state = SlotState::Running(tile);
            slot.theme_told = Some(generation);
        }
        Err(error) => {
            tracing::warn!(target: "thegn::apps", app = %slot.id, %error, "app construction failed");
            slot.state = SlotState::Failed(error);
            slot.theme_told = None;
        }
    }
    true
}

fn notify_slot_theme(slot: &mut AppSlot, generation: u64, theme: &mut impl FnMut() -> Theme) {
    if slot.theme_told != Some(generation)
        && let SlotState::Running(tile) = &mut slot.state
    {
        let next_theme = theme();
        tile.on_theme(&next_theme);
        slot.theme_told = Some(generation);
        slot.last_buf = None;
    }
}

/// A tile's [`ChangeHook`](tg_kit::ChangeHook): fired off-thread when the tile
/// has new data, it posts the slot index on the app channel and pulses the
/// terminal waker so the loop drains `app_rx` → `pump_observe()` → repaint. The
/// receiver treats the index only as a wake signal; it never looks up the old
/// slot index after reconciliation.
fn app_change_hook(
    app_tx: &tokio::sync::mpsc::UnboundedSender<usize>,
    idx: usize,
    waker: &termwiz::terminal::TerminalWaker,
    enabled: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> tg_kit::ChangeHook {
    let tx = app_tx.clone();
    let wk = waker.clone();
    let hook: tg_kit::ChangeHook = std::sync::Arc::new(move || {
        let _ = tx.send(idx); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
        let _ = wk.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
    });
    visibility_gated_change_hook(enabled, hook)
}

fn visibility_gated_change_hook(
    enabled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    hook: tg_kit::ChangeHook,
) -> tg_kit::ChangeHook {
    std::sync::Arc::new(move || {
        if enabled.load(std::sync::atomic::Ordering::Acquire) {
            hook();
        }
    })
}

/// Construct the "Observe" (gtui) app tile from resolved config.
pub fn build_observe_tile(
    hook: tg_kit::ChangeHook,
    cfg: &thegn_core::config_observe::ObserveConfig,
    rt: tokio::runtime::Handle,
    theme: Theme,
    host_feed: gtui_embed::embed::HostFeed,
) -> Result<Box<dyn AppTile>, String> {
    let tile = gtui_embed::embed::ObserveTile::new(
        hook,
        cfg,
        rt,
        theme,
        gtui_embed::embed::HostSourceInit::Fed(host_feed),
    )
    .map_err(|error| error.to_string())?;
    Ok(Box::new(tile))
}

/// Parse a `Palette` `"R;G;B"` fragment to an sRGB triple (missing channels → 0).
fn rgb(frag: &str) -> tg_kit::Rgb {
    let mut it = frag.split(';').map(|n| n.trim().parse::<u8>().unwrap_or(0));
    (
        it.next().unwrap_or(0),
        it.next().unwrap_or(0),
        it.next().unwrap_or(0),
    )
}

/// Convert the host's live chrome [`Palette`] into a [`tg_kit::Theme`] so
/// embedded tiles render in the user's exact thegn colors (theme-cycle and
/// `[theme.colors]` overrides included). The field mapping mirrors
/// [`tg_kit::Theme::prism`]; a parity test pins the two together.
///
pub fn kit_theme(p: &Palette) -> Theme {
    let rgb_token = |token| {
        p.resolve_style_token(token, thegn_core::termcaps::ColorDepth::Truecolor)
            .unwrap_or_else(|| rgb(p.style_token(token)))
    };
    Theme {
        bg0: rgb_token(thegn_proto::theme::StyleToken::Bg0),
        bg1: rgb_token(thegn_proto::theme::StyleToken::Bg1),
        panel: rgb_token(thegn_proto::theme::StyleToken::Panel),
        panel2: rgb_token(thegn_proto::theme::StyleToken::Panel2),
        raise: rgb_token(thegn_proto::theme::StyleToken::Raise),
        border: rgb_token(thegn_proto::theme::StyleToken::Border),
        focus: rgb_token(thegn_proto::theme::StyleToken::Focus),
        text: rgb_token(thegn_proto::theme::StyleToken::Text),
        dim: rgb_token(thegn_proto::theme::StyleToken::Dim),
        faint: rgb_token(thegn_proto::theme::StyleToken::Faint),
        ghost: rgb_token(thegn_proto::theme::StyleToken::Ghost),
        ghost2: rgb_token(thegn_proto::theme::StyleToken::Ghost2),
        ghost3: rgb_token(thegn_proto::theme::StyleToken::Ghost3),
        accent: rgb_token(thegn_proto::theme::StyleToken::Accent),
        chip_fg: rgb_token(thegn_proto::theme::StyleToken::ChipFg),
        teal: rgb_token(thegn_proto::theme::StyleToken::Teal),
        magenta: rgb_token(thegn_proto::theme::StyleToken::Magenta),
        purple: rgb_token(thegn_proto::theme::StyleToken::Purple),
        green: rgb_token(thegn_proto::theme::StyleToken::Green),
        amber: rgb_token(thegn_proto::theme::StyleToken::Amber),
        red: rgb_token(thegn_proto::theme::StyleToken::Red),
        blue: rgb_token(thegn_proto::theme::StyleToken::Blue),
        orange: rgb_token(thegn_proto::theme::StyleToken::Orange),
    }
}

/// Which app-tab switch chord a keystroke is, if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabChord {
    /// `Alt+<digit>` — select the tab at this 0-based index (may not exist).
    Select(usize),
    /// `Alt+}` / `Alt+{` — step this far through [`AppHost::cycle`].
    Cycle(isize),
}

/// Whether the run loop's pre-keymap app-tab intercept claims this keystroke.
///
/// This is the *whole* guard, factored out of the `event_loop` match so it can
/// be tested: the intercept runs before `keymap.dispatch`, so a keymap unit
/// test cannot see a chord this function wrongly claims — which is exactly how
/// THE-70's bugs survived a suite that pinned every binding.
///
/// Two rules, both load-bearing:
///
/// - **Exact modifiers per chord.** `Ctrl+Alt+<digit>` is `summon-pin-N` and
///   `Ctrl+Alt+]`/`[` are `GrowStrip`/`ShrinkStrip`; other supersets fall through.
/// - **`tab_count > 1` gates both arms.** With a lone Work tab there is nothing
///   to switch or cycle between, and [`AppHost::cycle`] always returns a target
///   (the tab we are already on), so an ungated cycle arm swallowed
///   `Alt+}`/`{` on every configuration.
pub fn tab_chord(
    mods: termwiz::input::Modifiers,
    key: &termwiz::input::KeyCode,
    tab_count: usize,
) -> Option<TabChord> {
    use termwiz::input::{KeyCode, Modifiers};
    if tab_count <= 1 {
        return None;
    }
    let alt_shift = Modifiers::ALT | Modifiers::SHIFT;
    if mods == Modifiers::ALT {
        return match key {
            KeyCode::Char(c @ '1'..='9') => Some(TabChord::Select(*c as usize - '1' as usize)),
            // Many terminals encode Alt+Shift+] as Alt+'}'.
            KeyCode::Char('}') => Some(TabChord::Cycle(1)),
            KeyCode::Char('{') => Some(TabChord::Cycle(-1)),
            _ => None,
        };
    }
    // Others retain the bracket character and report Shift separately.
    if mods == alt_shift {
        return match key {
            KeyCode::Char(']') | KeyCode::Char('}') => Some(TabChord::Cycle(1)),
            KeyCode::Char('[') | KeyCode::Char('{') => Some(TabChord::Cycle(-1)),
            _ => None,
        };
    }
    None
}

/// How soon after a mouse report an `Alt+{` cycle chord is treated as
/// the torn head of a split SGR report (THE-2753b), not a deliberate keypress. A torn
/// `ESC [` is held 40 ms by termwiz and another 40 ms by the host residue filter before
/// it reaches the chord, plus event-loop latency under load, so the window must be
/// well above those stacked holds.
const MOUSE_CHORD_GUARD: std::time::Duration = std::time::Duration::from_millis(200);

/// True when `chord` is a tab-cycle chord arriving within [`MOUSE_CHORD_GUARD`] of a
/// mouse event: a torn SGR report must not flip the app tab. Direct `Alt+<digit>`
/// selects are not guarded.
pub fn cycle_chord_is_mouse_residue(
    chord: &TabChord,
    last_mouse: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    matches!(chord, TabChord::Cycle(_)) && mouse_chord_is_residue(last_mouse, now)
}

/// True when a bracket-family chord is close enough to a mouse report to be
/// treated as its torn CSI residue. Alt+digit tab selection is deliberately excluded.
pub fn mouse_chord_is_residue(
    last_mouse: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    last_mouse.is_some_and(|t| now.saturating_duration_since(t) < MOUSE_CHORD_GUARD)
}

/// Record every terminal mouse report for the bracket-chord residue guard.
pub fn note_mouse_event(
    last_mouse: &mut Option<std::time::Instant>,
    _event: &termwiz::input::MouseEvent,
    now: std::time::Instant,
) {
    *last_mouse = Some(now);
}

/// Whether this is one of the Alt bracket/brace chords that can be confused
/// with the head of a split CSI mouse report.
pub fn is_mouse_residue_chord(
    mods: termwiz::input::Modifiers,
    key: &termwiz::input::KeyCode,
) -> bool {
    use termwiz::input::{KeyCode, Modifiers};
    (mods == Modifiers::ALT || mods == (Modifiers::ALT | Modifiers::SHIFT))
        && matches!(key, KeyCode::Char('[' | ']' | '{' | '}'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use termwiz::input::{KeyCode, Modifiers};

    #[test]
    fn cycle_chord_right_after_a_wheel_event_is_ignored() {
        let t0 = std::time::Instant::now();
        let soon = t0 + std::time::Duration::from_millis(10);
        let held = t0 + std::time::Duration::from_millis(90);
        let later = t0 + std::time::Duration::from_millis(500);
        assert!(cycle_chord_is_mouse_residue(
            &TabChord::Cycle(-1),
            Some(t0),
            soon
        ));
        // Still caught after both 40 ms introducer holds have expired.
        assert!(cycle_chord_is_mouse_residue(
            &TabChord::Cycle(1),
            Some(t0),
            held
        ));
        assert!(!cycle_chord_is_mouse_residue(
            &TabChord::Cycle(-1),
            Some(t0),
            later
        ));
        assert!(mouse_chord_is_residue(Some(t0), held));
        assert!(!mouse_chord_is_residue(None, soon));
        assert!(!cycle_chord_is_mouse_residue(
            &TabChord::Cycle(1),
            None,
            soon
        ));
        assert!(!cycle_chord_is_mouse_residue(
            &TabChord::Select(1),
            Some(t0),
            soon
        ));
    }

    #[test]
    fn every_mouse_report_arms_cycle_and_bracket_residue_guards() {
        use termwiz::input::{MouseButtons, MouseEvent};

        let t0 = std::time::Instant::now();
        let soon = t0 + std::time::Duration::from_millis(100);
        for mouse_buttons in [
            MouseButtons::LEFT,
            MouseButtons::NONE,
            MouseButtons::VERT_WHEEL,
        ] {
            let event = MouseEvent {
                x: 1,
                y: 1,
                mouse_buttons,
                modifiers: Modifiers::NONE,
            };
            let mut last_mouse = None;
            note_mouse_event(&mut last_mouse, &event, t0);

            assert!(cycle_chord_is_mouse_residue(
                &TabChord::Cycle(1),
                last_mouse,
                soon,
            ));
            assert!(mouse_chord_is_residue(last_mouse, soon));
        }
        assert!(!mouse_chord_is_residue(
            Some(t0),
            t0 + std::time::Duration::from_millis(201),
        ));
        assert!(!is_mouse_residue_chord(Modifiers::ALT, &KeyCode::Char('1')));
        assert!(is_mouse_residue_chord(Modifiers::ALT, &KeyCode::Char('[')));
        assert!(is_mouse_residue_chord(
            Modifiers::ALT | Modifiers::SHIFT,
            &KeyCode::Char('}'),
        ));
    }

    #[test]
    fn observe_feed_fills_only_while_armed() {
        let armed = std::sync::atomic::AtomicBool::new(false);
        let feed = gtui_embed::embed::HostFeed::new();
        let snap = thegn_metrics::StatsSnapshot::default();

        feed_if_armed(&armed, &feed, 1_000, &snap, 2.0);
        assert!(feed.is_empty());

        arm_feed(&armed, &feed, true);
        feed_if_armed(&armed, &feed, 1_000, &snap, 2.0);
        assert_eq!(feed.len(), 1);

        arm_feed(&armed, &feed, false);
        assert!(feed.is_empty());
    }

    #[test]
    fn kit_theme_and_seg_slot_paths_resolve_shared_style_labels_from_same_palette() {
        use crate::chrome::S;
        use crate::seg::Tok as TuiTok;
        use thegn_core::theme::Hue;
        use thegn_proto::theme::StyleToken as GuiTok;

        let palette = Palette {
            bg0: "1;2;3".into(),
            bg1: "4;5;6".into(),
            panel: "7;8;9".into(),
            panel2: "10;11;12".into(),
            raise: "13;14;15".into(),
            border: "16;17;18".into(),
            focus: "19;20;21".into(),
            text: "22;23;24".into(),
            dim: "25;26;27".into(),
            faint: "28;29;30".into(),
            ghost: "31;32;33".into(),
            ghost2: "34;35;36".into(),
            ghost3: "37;38;39".into(),
            accent: "40;41;42".into(),
            chip_fg: "43;44;45".into(),
            hues: thegn_core::theme::Hues {
                teal: "46;47;48".into(),
                magenta: "49;50;51".into(),
                purple: "52;53;54".into(),
                green: "55;56;57".into(),
                amber: "58;59;60".into(),
                red: "61;62;63".into(),
                blue: "64;65;66".into(),
                orange: "67;68;69".into(),
            },
            ..Palette::default()
        };
        let gui = kit_theme(&palette);
        let tokens = [
            (GuiTok::Bg0, TuiTok::Slot(S::Bg0)),
            (GuiTok::Bg1, TuiTok::Slot(S::Bg1)),
            (GuiTok::Panel, TuiTok::Slot(S::Panel)),
            (GuiTok::Panel2, TuiTok::Slot(S::Panel2)),
            (GuiTok::Raise, TuiTok::Slot(S::Raise)),
            (GuiTok::Border, TuiTok::Slot(S::Border)),
            (GuiTok::Focus, TuiTok::Slot(S::Focus)),
            (GuiTok::Text, TuiTok::Slot(S::Text)),
            (GuiTok::Dim, TuiTok::Slot(S::Dim)),
            (GuiTok::Faint, TuiTok::Slot(S::Faint)),
            (GuiTok::Ghost, TuiTok::Slot(S::Ghost)),
            (GuiTok::Accent, TuiTok::Slot(S::Accent)),
            (GuiTok::Teal, TuiTok::Hue(Hue::Teal)),
            (GuiTok::Magenta, TuiTok::Hue(Hue::Magenta)),
            (GuiTok::Purple, TuiTok::Hue(Hue::Purple)),
            (GuiTok::Green, TuiTok::Hue(Hue::Green)),
            (GuiTok::Amber, TuiTok::Hue(Hue::Amber)),
            (GuiTok::Red, TuiTok::Hue(Hue::Red)),
            (GuiTok::Blue, TuiTok::Hue(Hue::Blue)),
        ];
        assert_eq!(tokens.len(), 19);

        for (gui_token, tui_token) in tokens {
            let tui_label_token = match tui_token {
                TuiTok::Slot(slot) => crate::chrome::style_token(slot).unwrap(),
                TuiTok::Hue(hue) => crate::chrome::hue_style_token(hue),
                _ => unreachable!(),
            };
            assert_eq!(tui_label_token.label(), gui_token.label());
            let (r, g, b) = gui.rgb(gui_token);
            assert_eq!(
                tui_token.resolve(&palette, thegn_core::termcaps::ColorDepth::Truecolor),
                crate::chrome::theme_color(&format!("{r};{g};{b}")),
                "{}",
                gui_token.label()
            );
        }
        assert_eq!(gui.rgb(GuiTok::Text), (22, 23, 24));
        assert_eq!(gui.rgb(GuiTok::Red), (61, 62, 63));
    }

    #[test]
    fn tui_only_style_tokens_resolve_from_the_selected_palette() {
        use crate::chrome::S;
        use crate::seg::Tok;
        use thegn_proto::theme::{Hues, StyleToken};

        let palette = Palette {
            ghost2: "34;35;36".into(),
            ghost3: "37;38;39".into(),
            chip_fg: "43;44;45".into(),
            hues: Hues {
                orange: "67;68;69".into(),
                ..Hues::prism()
            },
            ..Palette::default()
        };
        let cases = [
            (StyleToken::Ghost2, Tok::Slot(S::Ghost2), (34, 35, 36)),
            (StyleToken::Ghost3, Tok::Slot(S::Ghost3), (37, 38, 39)),
            (StyleToken::ChipFg, Tok::Slot(S::ChipFg), (43, 44, 45)),
            (
                StyleToken::Orange,
                Tok::Hue(thegn_core::theme::Hue::Orange),
                (67, 68, 69),
            ),
        ];
        for (token, tui_token, expected) in cases {
            let (r, g, b) = expected;
            assert_eq!(
                palette.resolve_style_token(token, thegn_core::termcaps::ColorDepth::Truecolor),
                Some(expected),
                "{}",
                token.label()
            );
            assert_eq!(
                tui_token.resolve(&palette, thegn_core::termcaps::ColorDepth::Truecolor),
                crate::chrome::theme_color_rgb((r, g, b)),
                "{}",
                token.label()
            );
        }
    }

    #[test]
    fn observe_host_feed_pauses_on_hide_and_resumes_on_show() {
        let armed = std::sync::atomic::AtomicBool::new(false);
        let feed = gtui_embed::embed::HostFeed::new();
        let snap = thegn_metrics::StatsSnapshot::default();
        set_feed_visibility(&armed, true, true);
        feed_if_armed(&armed, &feed, 1_000, &snap, 2.0);
        assert_eq!(feed.len(), 1);

        set_feed_visibility(&armed, true, false);
        feed_if_armed(&armed, &feed, 2_000, &snap, 2.0);
        assert_eq!(
            feed.len(),
            1,
            "hidden Observe does not admit ticker samples"
        );

        set_feed_visibility(&armed, true, true);
        feed_if_armed(&armed, &feed, 3_000, &snap, 2.0);
        assert_eq!(feed.len(), 2, "showing Observe resumes feed admission");
    }

    /// The intercept claims plain `Alt+<digit>` and shifted brace cycle keys.
    #[test]
    fn tab_chord_claims_only_exact_alt_with_more_than_one_tab() {
        // Claimed: exact Alt, >1 tab.
        assert_eq!(
            tab_chord(Modifiers::ALT, &KeyCode::Char('1'), 3),
            Some(TabChord::Select(0)),
        );
        assert_eq!(
            tab_chord(Modifiers::ALT, &KeyCode::Char('9'), 3),
            Some(TabChord::Select(8)),
        );
        assert_eq!(
            tab_chord(Modifiers::ALT, &KeyCode::Char('}'), 2),
            Some(TabChord::Cycle(1)),
        );
        assert_eq!(
            tab_chord(Modifiers::ALT, &KeyCode::Char('{'), 2),
            Some(TabChord::Cycle(-1)),
        );
        // These are now keymap actions for rotating pane splits.
        assert_eq!(tab_chord(Modifiers::ALT, &KeyCode::Char(']'), 2), None);
        assert_eq!(tab_chord(Modifiers::ALT, &KeyCode::Char('['), 2), None);
    }

    /// `Ctrl+Alt+N` is `summon-pin-N` and `Ctrl+Alt+]`/`[` are the strip
    /// resizers. The old `contains(ALT)` guard ate every one of them — pins
    /// died the moment a second app tab existed, and the strip resizers were
    /// unreachable on every configuration.
    #[test]
    fn tab_chord_never_claims_a_ctrl_alt_chord() {
        let ctrl_alt = Modifiers::CTRL | Modifiers::ALT;
        for key in [
            KeyCode::Char('1'),
            KeyCode::Char('9'),
            KeyCode::Char('}'),
            KeyCode::Char('{'),
        ] {
            assert_eq!(tab_chord(ctrl_alt, &key, 5), None, "Ctrl+Alt+{key:?}");
        }
        // Nor any other superset of ALT.
        assert_eq!(
            tab_chord(Modifiers::ALT | Modifiers::SHIFT, &KeyCode::Char('1'), 5),
            None,
        );
        assert_eq!(
            tab_chord(Modifiers::ALT | Modifiers::SHIFT, &KeyCode::Char(']'), 5),
            Some(TabChord::Cycle(1))
        );
        assert_eq!(
            tab_chord(Modifiers::ALT | Modifiers::SHIFT, &KeyCode::Char('['), 5),
            Some(TabChord::Cycle(-1))
        );
        assert_eq!(
            tab_chord(Modifiers::ALT | Modifiers::SUPER, &KeyCode::Char(']'), 5),
            None,
        );
        // …and a bare digit belongs to the pane, not the tab strip.
        assert_eq!(tab_chord(Modifiers::NONE, &KeyCode::Char('1'), 5), None);
    }

    /// With one tab (or none) there is nothing to switch between, so both arms
    /// must fall through: `Alt+<digit>` to `summon-worktree-N`, `Alt+]`/`[` to
    /// the split-rotation actions in the keymap.
    #[test]
    fn tab_chord_falls_through_without_a_second_tab() {
        for count in [0usize, 1] {
            for key in [KeyCode::Char('1'), KeyCode::Char('}'), KeyCode::Char('{')] {
                assert_eq!(tab_chord(Modifiers::ALT, &key, count), None, "{count} tabs");
            }
        }
    }

    /// `cycle` wraps, so the delta the intercept hands it must round-trip
    /// through the real tab order rather than being asserted in isolation.
    #[test]
    fn tab_chord_cycle_deltas_match_apphost_cycle() {
        let host = AppHost {
            slots: Vec::new(),
            active: ActiveApp::Work,
            tab_order: vec![ActiveApp::Work, ActiveApp::Tile(0), ActiveApp::Tile(1)],
            default_tab: "work".into(),
            plugin_default_pending: false,
            observe_config_snapshot: thegn_core::config_observe::ObserveConfig::default(),
            observe_enabled: false,
        };
        let delta = |k: char| match tab_chord(Modifiers::ALT, &KeyCode::Char(k), host.tab_count()) {
            Some(TabChord::Cycle(d)) => d,
            other => panic!("expected a cycle chord, got {other:?}"),
        };
        assert_eq!(host.cycle(ActiveApp::Work, delta('}')), ActiveApp::Tile(0));
        assert_eq!(host.cycle(ActiveApp::Work, delta('{')), ActiveApp::Tile(1));
    }

    #[test]
    fn rgb_parses_and_tolerates_short_fragments() {
        assert_eq!(rgb("110;231;216"), (110, 231, 216));
        assert_eq!(rgb("10;20"), (10, 20, 0));
        assert_eq!(rgb("bad;data;here"), (0, 0, 0));
    }

    /// The contract: tg-kit's baked prism defaults must equal the host's
    /// default chrome palette, field for field. If thegn changes a default
    /// color, this fails until tg-kit's `Theme::prism()` is updated to match.
    #[test]
    fn kit_prism_matches_host_default_palette() {
        assert_eq!(kit_theme(&Palette::default()), Theme::prism());
    }

    /// THE-501: compare tg-kit's loader against the real host Config path for
    /// every built-in, including override combinations that affect derived
    /// palette tokens and accent/focus handling.
    #[test]
    fn standalone_loader_matches_host_for_every_preset() {
        use tg_kit::theme::ThemeOutcome;
        for name in thegn_core::theme::PRESETS {
            let plain = format!("[theme]\npreset = \"{name}\"\n");
            let host: thegn_core::config::Config = toml::from_str(&plain).unwrap();
            let load = Theme::from_config_str(&plain);
            assert_eq!(
                load.theme,
                kit_theme(&host.palette()),
                "preset {name} drifted"
            );
            assert!(load.is_faithful(), "preset {name}: {:?}", load);
            let want = if *name == "prism" {
                ThemeOutcome::Prism
            } else {
                ThemeOutcome::Preset((*name).to_string())
            };
            assert_eq!(load.outcome, want);

            let overridden = format!(
                "[theme]\npreset = \"{name}\"\naccent = \"#ff0000\"\n[theme.colors]\nbg0 = \"#010203\"\n"
            );
            let host: thegn_core::config::Config = toml::from_str(&overridden).unwrap();
            let load = Theme::from_config_str(&overridden);
            assert_eq!(
                load.theme,
                kit_theme(&host.palette()),
                "preset {name} with bg0/accent overrides drifted"
            );
            assert_eq!(load.theme.bg0, (1, 2, 3), "bg0 override for {name}");
            assert_eq!(load.theme.accent, (255, 0, 0), "accent override for {name}");
            assert_eq!(load.theme.focus, kit_theme(&host.palette()).focus);
            assert!(load.is_faithful(), "overridden preset {name}: {:?}", load);
        }
        let light = Theme::from_config_str("[theme]\npreset = \"light\"\n").theme;
        assert_ne!(
            light.green,
            Theme::prism().green,
            "light hues are paper-safe"
        );
    }

    #[test]
    fn user_palette_overrides_flow_through() {
        let p = Palette {
            accent: "1;2;3".into(),
            ..Default::default()
        };
        assert_eq!(kit_theme(&p).accent, (1, 2, 3));
    }

    #[test]
    fn app_host_with_no_registered_tabs_is_work_only() {
        // No embedded app builders are registered, so unknown ids are dropped
        // and `work` is the only tab regardless of what the config requests.
        let mut cfg = thegn_core::config::Config::default();
        cfg.apps.tab_order = vec!["work".into()];
        cfg.apps.default_tab = "work".into();

        let host = AppHost::from_config(&cfg);

        assert!(host.slots.is_empty());
        assert_eq!(host.tab_labels(), vec!["work"]);
        assert_eq!(host.active, ActiveApp::Work);
        assert_eq!(host.active_tab_index(), 0);
        assert_eq!(host.tab_target(0), Some(ActiveApp::Work));
        // Cycling stays on the only tab.
        assert_eq!(host.cycle(ActiveApp::Work, 1), ActiveApp::Work);
    }

    #[test]
    fn observe_tab_registered_only_when_enabled() {
        let mut cfg = thegn_core::config::Config::default();
        // Default: observe disabled ⇒ work-only.
        assert!(AppHost::from_config(&cfg).slots.is_empty());

        cfg.observe.enabled = true;
        let host = AppHost::from_config(&cfg);
        assert_eq!(host.slots.len(), 1);
        assert_eq!(host.slots[0].id, "observe");
        assert_eq!(host.tab_labels(), vec!["work", "Observe"]);
        // The observe tile is reachable as the second tab.
        assert_eq!(host.tab_target(1), Some(ActiveApp::Tile(0)));
        assert_eq!(host.cycle(ActiveApp::Work, 1), ActiveApp::Tile(0));
    }

    struct VisTile(std::sync::Arc<std::sync::Mutex<Vec<bool>>>);

    impl AppTile for VisTile {
        fn id(&self) -> &str {
            "observe"
        }
        fn title(&self) -> String {
            "Observe".into()
        }
        fn pump(&mut self) -> bool {
            false
        }
        fn wants_redraw(&self) -> bool {
            false
        }
        fn handle_input(&mut self, _ev: tg_kit::InputEvent) -> tg_kit::InputResult {
            tg_kit::InputResult::Ignored
        }
        fn render(&mut self, _area: tg_kit::ratatui::layout::Rect, _buf: &mut Buffer) {}
        fn on_visible(&mut self, visible: bool) {
            self.0.lock().unwrap().push(visible);
        }
    }

    struct LifecycleTile {
        events: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        panic_on_shutdown: bool,
    }

    impl AppTile for LifecycleTile {
        fn id(&self) -> &str {
            "observe"
        }
        fn title(&self) -> String {
            "Observe".into()
        }
        fn pump(&mut self) -> bool {
            false
        }
        fn wants_redraw(&self) -> bool {
            false
        }
        fn handle_input(&mut self, _ev: tg_kit::InputEvent) -> tg_kit::InputResult {
            tg_kit::InputResult::Ignored
        }
        fn render(&mut self, _area: tg_kit::ratatui::layout::Rect, _buf: &mut Buffer) {}
        fn on_visible(&mut self, visible: bool) {
            self.events
                .lock()
                .unwrap()
                .push(format!("visible:{visible}"));
        }
        fn on_focus(&mut self, focused: bool) {
            self.events.lock().unwrap().push(format!("focus:{focused}"));
        }
        fn shutdown(&mut self) {
            self.events.lock().unwrap().push("shutdown".into());
            assert!(!self.panic_on_shutdown, "injected shutdown panic");
        }
    }

    fn lifecycle_slot(
        events: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        panic_on_shutdown: bool,
    ) -> AppSlot {
        let mut slot = AppSlot::new("observe", "Observe");
        slot.state = SlotState::Running(Box::new(LifecycleTile {
            events,
            panic_on_shutdown,
        }));
        slot
    }

    #[test]
    fn sync_visibility_orders_focus_and_visibility_transitions_once() {
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut host = AppHost::new(vec![lifecycle_slot(events.clone(), false)]);

        // First hidden sync reports visibility only; repeated syncs are quiet.
        host.sync_visibility();
        host.sync_visibility();
        host.active = ActiveApp::Tile(0);
        host.sync_visibility();
        host.sync_visibility();
        host.active = ActiveApp::Work;
        host.sync_visibility();
        host.sync_visibility();

        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "visible:false",
                "visible:true",
                "focus:true",
                "focus:false",
                "visible:false",
            ]
        );
    }

    #[test]
    fn hidden_change_hook_does_not_queue_a_host_wake() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let enabled = std::sync::Arc::new(AtomicBool::new(false));
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let hook: tg_kit::ChangeHook = std::sync::Arc::new(move || {
            observed.fetch_add(1, Ordering::SeqCst);
        });
        let hook = visibility_gated_change_hook(enabled.clone(), hook);

        hook();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        enabled.store(true, Ordering::Release);
        hook();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        enabled.store(false, Ordering::Release);
        hook();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    struct PumpCountTile(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    impl AppTile for PumpCountTile {
        fn id(&self) -> &str {
            "plugin:test:app"
        }
        fn title(&self) -> String {
            "test".into()
        }
        fn pump(&mut self) -> bool {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            true
        }
        fn wants_redraw(&self) -> bool {
            false
        }
        fn handle_input(&mut self, _ev: tg_kit::InputEvent) -> tg_kit::InputResult {
            tg_kit::InputResult::Ignored
        }
        fn render(&mut self, _area: tg_kit::ratatui::layout::Rect, _buf: &mut Buffer) {}
    }

    #[test]
    fn hidden_plugin_tile_is_not_pumped() {
        let pumps = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut slot = AppSlot::new("plugin:test:app", "test");
        slot.state = SlotState::Running(Box::new(PumpCountTile(pumps.clone())));
        let mut host = AppHost::new(vec![slot]);

        assert!(!host.pump_plugins());
        assert_eq!(pumps.load(std::sync::atomic::Ordering::SeqCst), 0);
        host.set_active(ActiveApp::Tile(0));
        assert!(host.pump_plugins());
        assert_eq!(pumps.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn hidden_observe_tile_is_not_pumped() {
        let pumps = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut slot = AppSlot::new("observe", "Observe");
        slot.state = SlotState::Running(Box::new(PumpCountTile(pumps.clone())));
        let mut host = AppHost::new(vec![slot]);

        assert!(!host.pump_observe());
        assert_eq!(pumps.load(std::sync::atomic::Ordering::SeqCst), 0);
        host.set_active(ActiveApp::Tile(0));
        assert!(host.pump_observe());
        assert_eq!(pumps.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn dropping_host_shuts_down_running_tile_once() {
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        drop(AppHost::new(vec![lifecycle_slot(events.clone(), false)]));
        assert_eq!(*events.lock().unwrap(), vec!["shutdown"]);
    }

    #[test]
    fn reconcile_shuts_down_removed_tile_but_retains_reordered_tile() {
        let mut cfg = thegn_core::config::Config::default();
        cfg.observe.enabled = true;
        cfg.apps.tab_order = vec!["observe".into(), "work".into()];
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut host = AppHost::from_config(&cfg);
        host.slots[0] = lifecycle_slot(events.clone(), false);

        cfg.apps.tab_order = vec!["work".into(), "observe".into()];
        host.reconcile(&cfg);
        assert!(events.lock().unwrap().is_empty());
        assert_eq!(host.slots[0].id, "observe");
        assert!(matches!(host.slots[0].state, SlotState::Running(_)));

        cfg.observe.enabled = false;
        host.reconcile(&cfg);
        assert!(host.slots.is_empty());
        assert_eq!(*events.lock().unwrap(), vec!["shutdown"]);
    }

    #[test]
    fn reconcile_reloads_running_observe_when_config_changes() {
        let mut cfg = thegn_core::config::Config::default();
        cfg.observe.enabled = true;
        let mut host = AppHost::from_config(&cfg);
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        host.slots[0] = lifecycle_slot(events.clone(), false);

        cfg.observe.dashboard_path = "dashboards/new.toml".into();
        host.reconcile(&cfg);

        assert_eq!(*events.lock().unwrap(), vec!["shutdown"]);
        assert!(matches!(host.slots[0].state, SlotState::Unloaded));
    }

    #[test]
    fn reconcile_retries_failed_observe_when_config_changes() {
        let mut cfg = thegn_core::config::Config::default();
        cfg.observe.enabled = true;
        let mut host = AppHost::from_config(&cfg);
        host.slots[0].state = SlotState::Failed("dashboard could not be loaded".into());

        cfg.observe.dashboard_path = "dashboards/fixed.toml".into();
        host.reconcile(&cfg);

        assert!(matches!(host.slots[0].state, SlotState::Unloaded));
    }

    #[test]
    fn failed_slot_does_not_shutdown_and_shutdown_panic_is_contained() {
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let mut failed = AppSlot::new("observe", "Observe");
        failed.state = SlotState::Failed("injected construction failure".into());
        drop(failed);
        assert!(events.lock().unwrap().is_empty());

        let panic_events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            drop(AppHost::new(vec![lifecycle_slot(
                panic_events.clone(),
                true,
            )]));
        }));
        assert!(result.is_ok(), "shutdown panic escaped AppSlot::drop");
        assert_eq!(*panic_events.lock().unwrap(), vec!["shutdown"]);
    }

    #[test]
    fn sync_visibility_tells_a_tile_only_on_change() {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut slot = AppSlot::new("observe", "Observe");
        slot.state = SlotState::Running(Box::new(VisTile(log.clone())));
        let mut host = AppHost::new(vec![slot]);

        // Built but the user is on Work: told hidden once, not repeatedly.
        host.sync_visibility();
        host.sync_visibility();
        host.active = ActiveApp::Tile(0);
        host.sync_visibility();
        host.sync_visibility();
        host.active = ActiveApp::Work;
        host.sync_visibility();
        assert_eq!(*log.lock().unwrap(), vec![false, true, false]);
    }

    #[test]
    fn app_construction_error_is_retained_as_a_visible_failed_slot() {
        let mut slot = AppSlot::new("observe", "Observe");
        assert!(record_build_result(
            &mut slot,
            Err("injected spawn failure".into())
        ));
        assert!(
            matches!(slot.state, SlotState::Failed(ref error) if error == "injected spawn failure")
        );
        assert_eq!(slot.chip_label(), "Observe (failed)");
    }

    struct ThemeTile {
        themes: std::sync::Arc<std::sync::Mutex<Vec<Theme>>>,
        renders: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl AppTile for ThemeTile {
        fn id(&self) -> &str {
            "observe"
        }
        fn title(&self) -> String {
            "Observe".into()
        }
        fn pump(&mut self) -> bool {
            false
        }
        fn wants_redraw(&self) -> bool {
            false
        }
        fn handle_input(&mut self, _ev: tg_kit::InputEvent) -> tg_kit::InputResult {
            tg_kit::InputResult::Ignored
        }
        fn render(&mut self, _area: tg_kit::ratatui::layout::Rect, _buf: &mut Buffer) {
            self.renders
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        fn on_theme(&mut self, theme: &Theme) {
            self.themes.lock().unwrap().push(theme.clone());
        }
    }

    fn theme_slot() -> (
        AppSlot,
        std::sync::Arc<std::sync::Mutex<Vec<Theme>>>,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let themes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let renders = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut slot = AppSlot::new("observe", "Observe");
        slot.state = SlotState::Running(Box::new(ThemeTile {
            themes: themes.clone(),
            renders: renders.clone(),
        }));
        (slot, themes, renders)
    }

    #[test]
    fn theme_change_is_delivered_once_per_generation_and_invalidates_cache() {
        let (mut slot, themes, renders) = theme_slot();
        slot.theme_told = Some(1);
        let mut host = AppHost::new(vec![slot]);
        host.set_active(ActiveApp::Tile(0));
        let area = tg_kit::ratatui::layout::Rect::new(0, 0, 4, 2);
        assert!(host.render_active(area).is_some());
        assert_eq!(renders.load(std::sync::atomic::Ordering::SeqCst), 1);

        let mut make_theme = || Theme::prism();
        notify_slot_theme(&mut host.slots[0], 2, &mut make_theme);
        assert_eq!(themes.lock().unwrap().len(), 1);
        assert!(host.slots[0].last_buf.is_none());
        assert!(host.render_active(area).is_some());
        assert_eq!(renders.load(std::sync::atomic::Ordering::SeqCst), 2);

        host.set_active(ActiveApp::Work);
        notify_slot_theme(&mut host.slots[0], 2, &mut make_theme);
        assert_eq!(themes.lock().unwrap().len(), 1);
        notify_slot_theme(&mut host.slots[0], 3, &mut make_theme);
        assert_eq!(themes.lock().unwrap().len(), 2);
    }

    #[test]
    fn sync_visibility_delivers_current_palette_theme_once() {
        let (mut slot, themes, _) = theme_slot();
        slot.theme_told = Some(u64::MAX);
        let mut host = AppHost::new(vec![slot]);
        let expected = kit_theme(&crate::chrome::palette_snapshot());

        host.sync_visibility();
        assert_eq!(themes.lock().unwrap().as_slice(), &[expected]);

        host.sync_visibility();
        assert_eq!(themes.lock().unwrap().len(), 1);
    }

    #[test]
    fn light_palette_conversion_differs_from_prism() {
        let light = thegn_core::theme::preset("light").expect("light preset exists");
        let expected = kit_theme(&light);
        assert_ne!(expected, Theme::prism());
    }

    #[test]
    fn configured_observe_order_and_default_are_honored() {
        let mut cfg = thegn_core::config::Config::default();
        cfg.observe.enabled = true;
        cfg.apps.default_tab = "observe".into();
        // Membership comes from `observe.enabled`; `[apps]` only orders the
        // enabled tab set, so an omitted app still follows `work` here.
        cfg.apps.tab_order = vec!["work".into()];
        let host = AppHost::from_config(&cfg);

        assert_eq!(host.tab_labels(), vec!["work", "Observe"]);
        assert_eq!(host.active_id(), Some("observe"));
        assert_eq!(host.active_tab_index(), 1);
    }

    #[test]
    fn tab_failure_status_names_the_failed_tile_reason_only() {
        let mut cfg = thegn_core::config::Config::default();
        cfg.observe.enabled = true;
        cfg.apps.tab_order = vec!["work".into(), "observe".into()];
        let mut host = AppHost::from_config(&cfg);
        let observe = host.tab_target(1).expect("observe tab");
        assert_eq!(host.tab_failure_status(ActiveApp::Work), None);
        assert_eq!(
            host.tab_failure_status(observe),
            None,
            "unloaded is not failed"
        );
        host.slots[0].state = SlotState::Failed("daemon unreachable".into());
        assert_eq!(
            host.tab_failure_status(observe).as_deref(),
            Some("Observe failed to load: daemon unreachable")
        );
        assert_eq!(host.tab_failure_status(ActiveApp::Tile(99)), None);
    }

    #[test]
    fn reload_reconciles_by_id_and_preserves_selection_until_default_changes() {
        let mut cfg = thegn_core::config::Config::default();
        cfg.observe.enabled = true;
        cfg.apps.default_tab = "observe".into();
        cfg.apps.tab_order = vec!["observe".into(), "work".into()];
        let mut host = AppHost::from_config(&cfg);
        host.slots[0].state = SlotState::Failed("retained".into());

        // Same default with a changed order retains both selection and slot
        // lifecycle state by id, instead of interpreting the old vector index.
        cfg.apps.tab_order = vec!["work".into(), "observe".into()];
        host.reconcile(&cfg);
        assert_eq!(host.active_id(), Some("observe"));
        // The retained Failed slot keeps its visible failure chip.
        assert_eq!(host.tab_labels(), vec!["work", "Observe (failed)"]);
        assert!(matches!(host.slots[0].state, SlotState::Failed(_)));
        let slot_address = &host.slots[0] as *const AppSlot;
        host.reconcile(&cfg);
        assert_eq!(
            &host.slots[0] as *const AppSlot, slot_address,
            "unchanged config should not rebuild the slot collection"
        );

        // A changed default is applied immediately; if the active app is later
        // disabled, the configured default remains the deterministic fallback.
        cfg.apps.default_tab = "work".into();
        host.reconcile(&cfg);
        assert_eq!(host.active_id(), Some("work"));
        host.active = ActiveApp::Tile(0);
        cfg.observe.enabled = false;
        host.reconcile(&cfg);
        assert_eq!(host.active_id(), Some("work"));
        assert!(host.slots.is_empty());
    }

    #[test]
    fn reconcile_that_changes_active_is_followed_by_a_visibility_sync() {
        let mut cfg = thegn_core::config::Config::default();
        cfg.observe.enabled = true;
        cfg.apps.default_tab = "work".into();
        let mut host = AppHost::from_config(&cfg);
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        host.slots[0].state = SlotState::Running(Box::new(VisTile(log.clone())));
        host.sync_visibility();
        assert_eq!(*log.lock().unwrap(), vec![false]);

        // A config reload moves the default to the (already running) tile.
        cfg.apps.default_tab = "observe".into();
        host.reconcile(&cfg);
        assert_eq!(host.active, ActiveApp::Tile(0));
        host.sync_visibility();
        assert_eq!(*log.lock().unwrap(), vec![false, true]);

        // And back: the tile is parked again.
        cfg.apps.default_tab = "work".into();
        host.reconcile(&cfg);
        host.sync_visibility();
        assert_eq!(*log.lock().unwrap(), vec![false, true, false]);
    }

    #[test]
    fn reload_can_enable_a_lazy_app_and_select_it_as_the_new_default() {
        let mut cfg = thegn_core::config::Config::default();
        let mut host = AppHost::from_config(&cfg);
        assert!(host.slots.is_empty());

        cfg.observe.enabled = true;
        host.reconcile(&cfg);
        assert_eq!(host.tab_labels(), vec!["work", "Observe"]);
        assert_eq!(host.active_id(), Some("work"));
        assert!(matches!(host.slots[0].state, SlotState::Unloaded));

        cfg.apps.default_tab = "observe".into();
        host.reconcile(&cfg);
        assert_eq!(host.active_id(), Some("observe"));
        assert_eq!(host.active_tab_index(), 1);
    }

    struct PasteTile {
        events: std::sync::Arc<std::sync::Mutex<Vec<tg_kit::InputEvent>>>,
        result: tg_kit::InputResult,
    }

    impl AppTile for PasteTile {
        fn id(&self) -> &str {
            "observe"
        }
        fn title(&self) -> String {
            "Observe".into()
        }
        fn pump(&mut self) -> bool {
            false
        }
        fn wants_redraw(&self) -> bool {
            false
        }
        fn handle_input(&mut self, event: tg_kit::InputEvent) -> tg_kit::InputResult {
            self.events.lock().unwrap().push(event);
            self.result
        }
        fn render(&mut self, _area: tg_kit::ratatui::layout::Rect, _buf: &mut Buffer) {}
    }

    fn paste_host(
        result: tg_kit::InputResult,
    ) -> (
        AppHost,
        std::sync::Arc<std::sync::Mutex<Vec<tg_kit::InputEvent>>>,
    ) {
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut slot = AppSlot::new("observe", "Observe");
        slot.state = SlotState::Running(Box::new(PasteTile {
            events: events.clone(),
            result,
        }));
        let mut host = AppHost::new(vec![slot]);
        host.active = ActiveApp::Tile(0);
        (host, events)
    }

    #[test]
    fn paste_routes_once_to_active_tile_and_never_falls_through_when_unavailable() {
        let (mut host, events) = paste_host(tg_kit::InputResult::Ignored);
        assert_eq!(host.route_paste("secret"), PasteRoute::Consumed);
        assert_eq!(
            *events.lock().unwrap(),
            vec![tg_kit::InputEvent::Paste("secret".into())]
        );

        host.active = ActiveApp::Work;
        assert_eq!(host.route_paste("work"), PasteRoute::NotHandled);
        assert_eq!(events.lock().unwrap().len(), 1);

        host.active = ActiveApp::Tile(0);
        host.slots[0].state = SlotState::Failed("unavailable".into());
        assert_eq!(host.route_paste("still secret"), PasteRoute::Consumed);
        assert_eq!(events.lock().unwrap().len(), 1);
    }

    #[test]
    fn paste_exit_returns_to_work_tab() {
        let (mut host, events) = paste_host(tg_kit::InputResult::Exit);
        assert_eq!(host.route_paste("done"), PasteRoute::Consumed);
        assert_eq!(host.active, ActiveApp::Work);
        assert_eq!(events.lock().unwrap().len(), 1);
    }

    struct CacheTile {
        events: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        redraw: std::sync::Arc<std::sync::atomic::AtomicBool>,
        pump_change: std::sync::Arc<std::sync::atomic::AtomicBool>,
        input_result: tg_kit::InputResult,
    }

    impl AppTile for CacheTile {
        fn id(&self) -> &str {
            "observe"
        }
        fn title(&self) -> String {
            "Observe".into()
        }
        fn pump(&mut self) -> bool {
            self.pump_change
                .swap(false, std::sync::atomic::Ordering::SeqCst)
        }
        fn wants_redraw(&self) -> bool {
            self.redraw.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn handle_input(&mut self, _event: tg_kit::InputEvent) -> tg_kit::InputResult {
            self.input_result
        }
        fn render(&mut self, area: tg_kit::ratatui::layout::Rect, buf: &mut Buffer) {
            let mut events = self.events.lock().unwrap();
            let count = events
                .iter()
                .filter(|event| event.starts_with("render:"))
                .count()
                + 1;
            events.push(format!("render:{count}"));
            if area.width > 0 && area.height > 0 {
                buf.cell_mut((0, 0))
                    .expect("test render area contains its origin")
                    .set_symbol(&count.to_string());
            }
        }
        fn on_resize(&mut self, cols: u16, rows: u16) {
            self.events
                .lock()
                .unwrap()
                .push(format!("resize:{cols}x{rows}"));
        }
    }

    type CacheHost = (
        AppHost,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
    );

    fn cache_host(input_result: tg_kit::InputResult) -> CacheHost {
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let redraw = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pump_change = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut slot = AppSlot::new("observe", "Observe");
        slot.state = SlotState::Running(Box::new(CacheTile {
            events: events.clone(),
            redraw: redraw.clone(),
            pump_change: pump_change.clone(),
            input_result,
        }));
        let mut host = AppHost::new(vec![slot]);
        host.set_active(ActiveApp::Tile(0));
        (host, events, redraw, pump_change)
    }

    #[test]
    fn render_active_reuses_unchanged_buffer_and_honors_redraw_signal() {
        let (mut host, events, redraw, _) = cache_host(tg_kit::InputResult::Ignored);
        let area = tg_kit::ratatui::layout::Rect::new(0, 0, 4, 2);
        let first = host.render_active(area).unwrap().clone();
        let second = host.render_active(area).unwrap();
        assert_eq!(*events.lock().unwrap(), vec!["resize:4x2", "render:1"]);
        assert_eq!(&first, second);

        redraw.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(host.render_active(area).is_some());
        assert_eq!(
            *events.lock().unwrap(),
            vec!["resize:4x2", "render:1", "render:2"]
        );
    }

    #[test]
    fn render_active_delivers_resize_once_and_renders_at_new_size() {
        let (mut host, events, _, _) = cache_host(tg_kit::InputResult::Ignored);
        let first = tg_kit::ratatui::layout::Rect::new(0, 0, 4, 2);
        let resized = tg_kit::ratatui::layout::Rect::new(0, 0, 5, 3);
        assert!(host.render_active(first).is_some());
        assert!(host.render_active(resized).is_some());
        assert!(host.render_active(resized).is_some());
        assert_eq!(
            *events.lock().unwrap(),
            vec!["resize:4x2", "render:1", "resize:5x3", "render:2"]
        );
    }

    #[test]
    fn changed_pump_invalidates_cached_buffer() {
        let (mut host, events, _, pump_change) = cache_host(tg_kit::InputResult::Ignored);
        let area = tg_kit::ratatui::layout::Rect::new(0, 0, 4, 2);
        assert!(host.render_active(area).is_some());
        pump_change.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(host.pump_all());
        assert!(host.render_active(area).is_some());
        assert_eq!(
            *events.lock().unwrap(),
            vec!["resize:4x2", "render:1", "render:2"]
        );
    }

    #[test]
    fn becoming_visible_invalidates_cached_buffer() {
        let (mut host, events, _, _) = cache_host(tg_kit::InputResult::Ignored);
        let area = tg_kit::ratatui::layout::Rect::new(0, 0, 4, 2);
        host.sync_visibility();
        assert!(host.render_active(area).is_some());
        host.set_active(ActiveApp::Work);
        host.sync_visibility();
        host.set_active(ActiveApp::Tile(0));
        host.sync_visibility();
        assert!(host.render_active(area).is_some());
        assert_eq!(
            *events.lock().unwrap(),
            vec!["resize:4x2", "render:1", "render:2"]
        );
    }

    #[test]
    fn active_exit_returns_to_work_and_failed_slot_clears_cache() {
        let (mut host, _, _, _) = cache_host(tg_kit::InputResult::Exit);
        let area = tg_kit::ratatui::layout::Rect::new(0, 0, 4, 2);
        assert!(host.render_active(area).is_some());
        assert!(host.handle_active_input(tg_kit::InputEvent::key(tg_kit::Key::Escape)));
        assert_eq!(host.active, ActiveApp::Work);
        assert!(host.render_active(area).is_none());

        host.set_active(ActiveApp::Tile(0));
        assert!(host.render_active(area).is_some());
        host.slots[0].state = SlotState::Failed("injected failure".into());
        assert!(host.render_active(area).is_none());
        assert!(host.slots[0].last_buf.is_none());
        assert_eq!(host.slots[0].last_size, None);
    }

    fn plugin_descriptor(
        id: &str,
        label: &str,
        shared: plugin::SharedApp,
    ) -> plugin::AppTabDescriptor {
        plugin::AppTabDescriptor {
            id: id.into(),
            label: label.into(),
            surface: "surface".into(),
            shared,
        }
    }

    fn plugin_shared() -> plugin::SharedApp {
        std::sync::Arc::new(std::sync::Mutex::new(plugin::AppState::new(false)))
    }

    #[test]
    fn app_host_preserves_draft_through_empty_reload_gap_until_loaded() {
        let cfg = thegn_core::config::Config::default();
        let shared = plugin_shared();
        {
            let mut app = shared.lock().unwrap_or_else(|error| error.into_inner());
            app.view = Some(thegn_core::plugin_app::AppView {
                state_scope: "account".into(),
                revision: 1,
                root: thegn_core::plugin_app::Widget::Text {
                    id: "draft".into(),
                    title: "Draft".into(),
                    text: "retained".into(),
                },
                status: String::new(),
            });
            app.requests
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .set_local_usage("surface".into(), (1, 32));
            app.ready = true;
        }
        let mut host = AppHost::from_config(&cfg);
        let descriptor = plugin_descriptor("plugin:demo:surface", "Demo", shared.clone());
        assert!(host.sync_plugins(false, vec![descriptor.clone()], None, &cfg));
        assert!(host.sync_plugins(true, Vec::new(), None, &cfg));
        {
            let app = shared.lock().unwrap_or_else(|error| error.into_inner());
            assert!(!app.ready);
            assert!(app.writer.is_none());
            assert_eq!(app.view.as_ref().unwrap().revision, 1);
            assert_eq!(
                app.requests
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .local_usage("surface"),
                Some((1, 32)),
                "draft recovery accounting survives the empty discovery gap"
            );
            assert_eq!(host.slots[0].id, "plugin:demo:surface");
        }
        assert!(!host.sync_plugins(false, vec![descriptor], None, &cfg));
        assert_eq!(
            shared
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .view
                .as_ref()
                .unwrap()
                .revision,
            1
        );
    }

    #[test]
    fn sync_plugins_is_idempotent_and_reports_no_change() {
        let cfg = thegn_core::config::Config::default();
        let mut host = AppHost::from_config(&cfg);
        let descriptor = plugin_descriptor("plugin:demo:surface", "Demo", plugin_shared());
        assert!(host.sync_plugins(false, vec![descriptor.clone()], None, &cfg));
        assert!(!host.sync_plugins(false, vec![descriptor], None, &cfg));
    }

    #[test]
    fn removing_active_plugin_tab_selects_work() {
        let cfg = thegn_core::config::Config::default();
        let mut host = AppHost::from_config(&cfg);
        let descriptor = plugin_descriptor("plugin:demo:surface", "Demo", plugin_shared());
        host.sync_plugins(false, vec![descriptor], None, &cfg);
        host.active = ActiveApp::Tile(0);
        assert!(host.sync_plugins(false, Vec::new(), None, &cfg));
        assert_eq!(host.active, ActiveApp::Work);
    }

    #[test]
    fn plugin_default_tab_is_selected_once_after_discovery() {
        let mut cfg = thegn_core::config::Config::default();
        cfg.apps.default_tab = "plugin:demo:surface".into();
        let mut host = AppHost::from_config(&cfg);
        host.reconcile(&cfg);
        let shared = plugin_shared();
        let descriptor = plugin_descriptor("plugin:demo:surface", "Demo", shared.clone());
        assert!(host.sync_plugins(false, vec![descriptor], None, &cfg));
        assert_eq!(host.active_id(), Some("plugin:demo:surface"));
        host.active = ActiveApp::Work;
        assert!(!host.sync_plugins(
            false,
            vec![plugin_descriptor("plugin:demo:surface", "Demo", shared)],
            None,
            &cfg,
        ));
        assert_eq!(
            host.active,
            ActiveApp::Work,
            "the configured plugin default is applied once after discovery"
        );
    }

    #[test]
    fn plugin_slot_receives_palette_generation_on_creation() {
        let cfg = thegn_core::config::Config::default();
        let mut host = AppHost::from_config(&cfg);
        host.sync_plugins(
            false,
            vec![plugin_descriptor(
                "plugin:demo:surface",
                "Demo",
                plugin_shared(),
            )],
            None,
            &cfg,
        );
        assert_eq!(
            host.slots[0].theme_told,
            Some(crate::chrome::palette_generation())
        );
    }

    struct CommandTile {
        id: &'static str,
        calls: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl AppTile for CommandTile {
        fn id(&self) -> &str {
            self.id
        }
        fn title(&self) -> String {
            self.id.into()
        }
        fn pump(&mut self) -> bool {
            false
        }
        fn wants_redraw(&self) -> bool {
            false
        }
        fn handle_input(&mut self, _event: tg_kit::InputEvent) -> tg_kit::InputResult {
            tg_kit::InputResult::Ignored
        }
        fn command(&mut self, command: &str) -> bool {
            self.calls
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(command.into());
            true
        }
        fn render(&mut self, _area: tg_kit::ratatui::layout::Rect, _buffer: &mut Buffer) {}
    }

    #[test]
    fn command_active_reaches_only_the_active_tile() {
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut first = AppSlot::new("observe", "Observe");
        first.state = SlotState::Running(Box::new(CommandTile {
            id: "observe",
            calls: calls.clone(),
        }));
        let mut second = AppSlot::new("plugin:demo:surface", "Demo");
        second.state = SlotState::Running(Box::new(CommandTile {
            id: "plugin:demo:surface",
            calls: calls.clone(),
        }));
        let mut host = AppHost::new(vec![first, second]);
        host.active = ActiveApp::Tile(1);
        assert!(host.command_active("plugin-app-requests"));
        assert_eq!(
            *calls.lock().unwrap_or_else(|error| error.into_inner()),
            vec!["plugin-app-requests"]
        );
    }
}
