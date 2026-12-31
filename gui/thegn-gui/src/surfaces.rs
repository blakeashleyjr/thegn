//! The app-chrome surfaces: settings, help, the key-binding viewer, toasts and
//! the notification inbox, and the status bar's topic widgets.
//!
//! Everything here is state and pure decisions; the app glue is
//! `app::surfaces_app` and the painting is `view::surface` / `view::toasts`.
//! At most one **overlay** (help, settings, keymap or inbox) is open at a time;
//! it owns the keyboard and captures the pointer, like the palette. Toasts are
//! not overlays: they never take focus and never block what is under them.
//!
//! | module | what |
//! |---|---|
//! | [`geom`] | where every piece of every box is, for any window |
//! | [`help`], [`help_pages`], [`markdown`] | the TUI's help pages, rendered |
//! | [`keymap_view`] | every binding, conflicts flagged |
//! | [`settings`] | the settings rows, the theme picker, live preview |
//! | [`toast`], [`inbox`] | transient messages, and the history of them |
//! | [`pr`], [`checks`], [`queues`] | read-only review details and status |
//! | [`bindings`] | account, bundle and identity choices |
//! | [`widgets`] | the status bar's chips and which of them are shed |
//! | [`theme_builder`] | the theme builder's draft, contrast and fields |
//! | [`keys`] | what a key means to an open surface |

use thegn_gfx::LatencyMode;

use crate::net::facts::{MetricsFacts, PluginsFacts, UsageFacts, WeatherFacts};
use crate::shell::ClientConfig;
use crate::ui::hash::InputHasher;

pub mod bindings;
pub mod calendar;
pub mod checks;
pub mod diff;
pub mod diff_bar;
pub mod geom;
pub mod help;
pub mod help_pages;
pub mod inbox;
pub mod keymap_view;
pub mod keys;
pub mod launch;
pub mod markdown;
pub mod media;
pub mod monitor;
pub mod pane_search;
pub mod pipeline;
pub mod pr;
pub mod queues;
pub mod readout;
pub mod replay;
pub mod search;
pub mod search_rules;
pub mod settings;
pub mod setup;
pub mod shares;
pub mod stale;
pub mod theme_builder;
pub mod toast;
pub mod usage;
pub mod widgets;

/// What a pointer press or hover landed on inside a surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SurfaceHit {
    /// The box's own background (swallows the click).
    Panel,
    /// The close button.
    Close,
    /// Settings tab `n`.
    Tab(u16),
    /// A list row, by position in the visible list.
    Row(u16),
    /// A changed file (`n`) or a CI run (`100 + n`) in the right panel: its own
    /// hit, so an open surface's list rows never share one with it.
    PanelRow(u16),
    /// The stage chip of changed file `n` in the right panel.
    PanelStage(u16),
    /// The unstage chip of changed file `n` in the right panel.
    PanelUnstage(u16),
    /// A settings row's switch or value.
    Control(u16),
    /// A settings row's step-down button.
    StepDown(u16),
    /// A settings row's step-up button.
    StepUp(u16),
    /// The search or filter field.
    Search,
    /// A link of the help page, by reading order.
    Link(u16),
    /// The help page's body.
    Page,
    /// A header action (the inbox's "Mark all read", "Clear").
    Action(u8),
    /// Toast `n` of the stack.
    Toast(u16),
    /// Toast `n`'s close button.
    ToastClose(u16),
    /// The status bar's inbox chip.
    InboxBadge,
    /// The masthead's "app keys first" chip.
    AppKeys,
    /// One key in the web touch accessory row.
    TouchKey(TouchKey),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TouchKey {
    /// Escape.
    Escape,
    /// Toggle control modifier for the next key.
    Control,
    /// Tab.
    Tab,
    /// Left arrow.
    Left,
    /// Down arrow.
    Down,
    /// Up arrow.
    Up,
    /// Right arrow.
    Right,
    /// Paste the system clipboard.
    Paste,
    /// Open the command palette (shown while the masthead is hidden).
    More,
}

impl SurfaceHit {
    /// A click on it does something (the pointer becomes a hand).
    pub fn clickable(self) -> bool {
        !matches!(self, Self::Panel | Self::Page | Self::Search)
    }

    /// It is a text field (the pointer becomes an I-beam).
    pub fn is_text(self) -> bool {
        self == Self::Search
    }
}

/// The open overlay. Only one is open at a time and it owns keyboard input.
#[derive(Clone, Debug)]
pub enum Overlay {
    /// The help pages.
    Help(Box<help::HelpState>),
    /// The settings.
    Settings(Box<settings::SettingsState>),
    /// The key-binding viewer.
    Keymap(Box<keymap_view::KeymapState>),
    /// The notification inbox.
    Inbox(inbox::InboxState),
    /// The worktree diff and git actions.
    Diff(Box<diff::DiffState>),
    /// Pull request details.
    PullRequest(Box<pr::PrState>),
    /// Checks and log viewer.
    Checks(Box<checks::ChecksState>),
    /// Read-only queues and issues.
    Queues(Box<queues::QueuesState>),
    /// Read-only account usage.
    Usage(usage::UsageState),
    /// Read-only service and client monitor.
    Monitor(monitor::MonitorState),
    /// Read-only daemon pipeline roster.
    Pipeline(pipeline::PipelineState),
    /// Read-only active share endpoints.
    Shares(shares::SharesState),
    /// Read-only calendar month and world clocks.
    Calendar(calendar::CalendarState),
    /// Account, bundle or identity picker.
    Bindings(Box<bindings::BindingsState>),
    /// Daemon-backed global search and guarded replacement preview.
    Search(Box<search::SearchState>),
    /// Daemon-backed launch catalog picker.
    Launch(Box<launch::LaunchState>),
    /// The theme builder: a draft theme edited role by role.
    ThemeBuilder(Box<theme_builder::Builder>),
    /// Guided first-run setup. Progress is kept when the overlay is cancelled.
    SetupWizard(setup::SetupState),
    /// The seat-local native now-playing panel.
    Media(media::MediaPanelState),
    /// A recorded GUI session, replayed read-only.
    Replay(Box<replay::ReplayState>),
    /// The plugin app gallery: the widget fixture drawn by the app-view
    /// renderer, with its own keyboard and pointer handling.
    Gallery(Box<crate::view::app_view::gallery::GalleryState>),
}

impl Overlay {
    /// Which box it is.
    pub fn kind(&self) -> geom::Kind {
        match self {
            Self::Help(_) => geom::Kind::Help,
            Self::Settings(_) => geom::Kind::Settings,
            Self::Keymap(_) => geom::Kind::Keymap,
            Self::Inbox(_) => geom::Kind::Inbox,
            Self::Diff(_) => geom::Kind::Diff,
            Self::PullRequest(_) => geom::Kind::PullRequest,
            Self::Checks(_) => geom::Kind::Checks,
            Self::Queues(_) => geom::Kind::Queues,
            Self::Usage(_) => geom::Kind::Usage,
            Self::Monitor(_) => geom::Kind::Monitor,
            Self::Pipeline(_) => geom::Kind::Pipeline,
            Self::Shares(_) => geom::Kind::Shares,
            Self::Calendar(_) => geom::Kind::Calendar,
            Self::Bindings(_) => geom::Kind::Bindings,
            Self::Search(_) => geom::Kind::Search,
            Self::Launch(_) => geom::Kind::Launch,
            Self::ThemeBuilder(_) => geom::Kind::ThemeBuilder,
            Self::SetupWizard(_) => geom::Kind::SetupWizard,
            Self::Media(_) => geom::Kind::Media,
            Self::Replay(_) => geom::Kind::Replay,
            Self::Gallery(_) => geom::Kind::Gallery,
        }
    }

    /// Hash everything the box shows.
    pub fn hash_into(&self, h: &mut InputHasher) {
        match self {
            Self::Help(s) => s.hash_into(h),
            Self::Settings(s) => s.hash_into(h),
            Self::Keymap(s) => s.hash_into(h),
            Self::Inbox(s) => s.hash_into(h),
            Self::Diff(s) => {
                s.hash_into(h);
            }
            Self::PullRequest(s) => s.hash_into(h),
            Self::Checks(s) => s.hash_into(h),
            Self::Queues(s) => s.hash_into(h),
            Self::Usage(s) => {
                h.put(&s.refusal).put(&s.scroll);
            }
            Self::Monitor(s) => {
                h.put(&s.refusal).put(&s.scroll);
            }
            Self::Pipeline(s) => {
                h.put(&s.selected).put(&s.scroll);
            }
            Self::Shares(s) => {
                h.put(&s.selected).put(&s.scroll);
            }
            Self::Calendar(s) => {
                h.put(&s.year)
                    .put(&s.month)
                    .put(&s.selected_day)
                    .put(&s.available)
                    .put(&s.refusal);
            }
            Self::Bindings(s) => s.hash_into(h),
            Self::Search(s) => s.hash_into(h),
            Self::Launch(s) => s.hash_into(h),
            Self::ThemeBuilder(s) => s.hash_into(h),
            Self::SetupWizard(s) => s.hash_into(h),
            Self::Media(s) => {
                h.put(&s.loading)
                    .put(&s.error)
                    .put(&format!("{:?}", s.snapshot));
            }
            Self::Replay(s) => {
                h.put(&s.stamp());
            }
            Self::Gallery(s) => {
                h.put(&s.stamp());
            }
        }
    }
}

/// The bodies of the topics the status bar's widgets read. Absent until the
/// daemon publishes them (and forever on one that never does).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WidgetBodies {
    /// The weather reading; `None` while weather is off or not yet fetched.
    pub weather: Option<WeatherFacts>,
    /// The metrics scrape.
    pub metrics: Option<MetricsFacts>,
    /// AI usage.
    pub usage: Option<UsageFacts>,
    /// Plugin status-bar segments.
    pub plugins: Option<PluginsFacts>,
}

/// Everything the surfaces keep on the app.
#[derive(Debug)]
pub struct Surfaces {
    /// The open overlay.
    pub overlay: Option<Overlay>,
    /// The last setup wizard state, retained across cancel and reopen.
    pub setup_state: setup::SetupState,
    /// Return to the setup wizard after closing appearance settings.
    pub setup_return: bool,
    /// The toast stack.
    pub toasts: toast::Toasts,
    /// The inbox.
    pub inbox: inbox::Inbox,
    /// The client's settings as last applied (what is persisted).
    pub prefs: ClientConfig,
    /// The frame-latency mode in force (the shell owns the pacer).
    pub latency: LatencyMode,
    /// The topic bodies the widgets draw from.
    pub widgets: WidgetBodies,
    /// The last notice mirrored into a toast (so one is toasted once).
    pub last_notice: Option<String>,
    /// The part of a wheel or touchpad movement not yet worth a whole row.
    pub wheel_rem: f32,
    /// A git sync operation running from the Changes panel.
    pub git_busy: Option<String>,
    /// The latest git and review request of each kind (stale replies are dropped).
    pub reqs: crate::app::reqs::Reqs,
}

impl Default for Surfaces {
    fn default() -> Self {
        Self {
            overlay: None,
            setup_state: setup::SetupState::default(),
            setup_return: false,
            toasts: toast::Toasts::new(),
            inbox: inbox::Inbox::new(),
            prefs: ClientConfig::default(),
            latency: LatencyMode::Balanced,
            widgets: WidgetBodies::default(),
            last_notice: None,
            wheel_rem: 0.0,
            git_busy: None,
            reqs: Default::default(),
        }
    }
}

impl Surfaces {
    /// A hash of what the hit map depends on besides the layout: the open
    /// box and everything that moves its regions, and the toast stack.
    pub fn stamp(&self) -> u64 {
        let mut h = InputHasher::new();
        match &self.overlay {
            Some(o) => {
                h.put(&1u8);
                o.hash_into(&mut h);
            }
            None => {
                h.put(&0u8);
            }
        }
        h.put(
            &self
                .toasts
                .items()
                .iter()
                .map(|t| (t.id, t.count))
                .collect::<Vec<_>>(),
        );
        h.put(&self.inbox.unread());
        h.put(&self.git_busy);
        h.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stamp_changes_with_the_overlay_and_the_toasts() {
        let mut s = Surfaces::default();
        let empty = s.stamp();
        assert_eq!(empty, Surfaces::default().stamp(), "deterministic");
        s.toasts
            .push(thegn_gfx::pacing::Instant::now(), toast::Level::Info, "x");
        let one = s.stamp();
        assert_ne!(empty, one);
        s.overlay = Some(Overlay::Inbox(inbox::InboxState::open(
            thegn_gfx::pacing::Instant::now(),
        )));
        assert_ne!(one, s.stamp());
        assert_eq!(
            s.overlay.as_ref().map(Overlay::kind),
            Some(geom::Kind::Inbox)
        );
    }
}
