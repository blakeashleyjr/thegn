//! The configuration the view producers read, and how a live reload reaches it.
//!
//! A service is built with one `Config` snapshot (`DaemonService::config`) that
//! never changes. The producers behind the view topics that take their inputs
//! from configuration (`weather`'s location, `metrics`' targets, and the
//! topics that follow) must not read that snapshot: a user who edits the file
//! while thegn runs expects the widget to follow, as it did when the UI process
//! owned those producers. They read [`current`] instead: the snapshot until a
//! reload has been applied, the reloaded configuration after.
//!
//! # How the service learns of a change
//!
//! There is no `config.reload` verb in the catalog, and a daemon has no other
//! way to notice that a client's file changed. So the service watches the
//! configuration directory itself, exactly as the TUI's loop does for its own
//! widgets: a notify watcher on a named background thread
//! (`thegn-viewcfg`), a trailing-edge debounce, then a re-admission through
//! `config_startup::reload` (the one admission path, single-flight, so the TUI's
//! watcher and this one converge on the same generation when both run in one
//! process). The result goes to [`apply`], which stores it and pokes exactly the
//! topics whose inputs changed ([`changed_topics`]); each poked topic rebuilds
//! through its normal pacing and re-arms its refresh timer from the new values.
//!
//! The same mechanism serves both transports. With a daemon the watcher runs in
//! the daemon; with `[daemon] enabled = false` it runs in the UI process beside
//! the hosted service. A frontend therefore never needs to tell the service
//! about its reload, and a second client attached to the same service sees the
//! same re-pointing.
//!
//! # Gating
//!
//! For the in-process (UI-hosted) service nothing runs until a config-driven
//! topic is first built, which needs a subscriber ([`ensure_watching`] is called
//! from those builders only). With no subscriber there is no thread, no watcher
//! and no file read. The daemon body is the exception: it starts the watcher at
//! boot through [`follow_schedulers`] (THE-4109), so the maintenance sweep, the
//! `schedule_due` producer, the headless producers and the automation runtime
//! follow a reload; a reload also re-arms them. Once started the
//! thread blocks on its channel: no timer and no polling, so it costs nothing
//! while the file is quiet. It ends when the service is dropped (checked on the
//! next event). Limits: it reloads what the *service's process* captured at
//! start (`--config`, `--set`, profile), not a client's private overrides.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::mpsc;
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Duration;

use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher as _};
use thegn_core::config::{Config, PaletteConfig};
use thegn_core::theme_user::UserTheme;
use thegn_core::view::TopicId;

use super::service::DaemonService;

/// Quiet time after the last file event before the configuration is re-read, so
/// a truncate-then-write save is read once, complete.
const DEBOUNCE: Duration = Duration::from_millis(200);

/// The reloaded configuration of each service in this process, by daemon id.
/// Absent until a reload has been applied (the service's own snapshot is then
/// current). One entry per service ever reloaded; a process runs one.
static LIVE: LazyLock<Mutex<HashMap<String, Live>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// A service's reloaded configuration and its `config` projection generation.
struct Live {
    config: Arc<Config>,
    generation: u64,
}

/// The projection generation of a service that has applied no reload.
const FIRST_GENERATION: u64 = 1;

/// Services whose watcher has been started (at most once each).
static WATCHING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

/// Daemon ids whose daemon body armed the schedulers (THE-4109). The
/// UI-hosted in-process service is never in it, so its reload re-arms nothing
/// (the UI reinstalls its own automation runtime).
static SCHEDULERS: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

/// Mark `svc` as owning the daemon schedulers and start its config watcher, so
/// a file edit reaches them with no subscriber (THE-4109).
pub(crate) fn follow_schedulers(svc: &Arc<DaemonService>) {
    SCHEDULERS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(svc.daemon_id.clone());
    ensure_watching(svc);
}

fn follows_schedulers(svc: &DaemonService) -> bool {
    SCHEDULERS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .contains(&svc.daemon_id)
}

/// What a reload changes for the daemon schedulers.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct SchedulerChanges {
    /// Any configuration section differs.
    pub any: bool,
    /// The automation runtime's inputs differ (rules, Lead, notification routes).
    pub automations: bool,
}

/// Which scheduler inputs differ between two configurations. Pure.
pub(crate) fn scheduler_changes(old: &Config, new: &Config) -> SchedulerChanges {
    SchedulerChanges {
        // Deliberately broad: any edit re-reads the scheduler inputs. That is
        // cheap and cannot miss a section a scheduler starts to read.
        any: differs(old, new),
        automations: old.effective_automations() != new.effective_automations()
            || crate::lead::enabled(old) != crate::lead::enabled(new)
            || differs(&old.notifications, &new.notifications),
    }
}

/// Re-arm the daemon schedulers after a reload. `apply` has already stored
/// `next`, which the producers read through [`current`].
fn reconfigure_schedulers(previous: &Config, next: &Arc<Config>) {
    let changes = scheduler_changes(previous, next);
    if !changes.any {
        return;
    }
    if changes.automations {
        crate::automation_runtime::install(next);
    }
    crate::automation_schedule::reconfigure(Arc::clone(next));
    crate::daemon::producers::rearm();
    tracing::info!(
        target: "thegn::daemon",
        automations = changes.automations,
        "config reload re-armed the daemon schedulers"
    );
}

/// The configuration the view producers of `svc` read right now.
pub(crate) fn current(svc: &DaemonService) -> Arc<Config> {
    current_with_generation(svc).0
}

/// [`current`] and the projection generation it belongs to.
pub(crate) fn current_with_generation(svc: &DaemonService) -> (Arc<Config>, u64) {
    LIVE.lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&svc.daemon_id)
        .map_or_else(
            || (svc.config.clone(), FIRST_GENERATION),
            |live| (Arc::clone(&live.config), live.generation),
        )
}

/// Whether `a` and `b` differ, compared through their serialized form (the
/// producers' config sections are not all `PartialEq`).
fn differs<T: serde::Serialize>(a: &T, b: &T) -> bool {
    serde_json::to_value(a).ok() != serde_json::to_value(b).ok()
}

/// The non-parameterized topics whose inputs differ between two configurations. Pure.
///
/// Calendar months are invalidated separately by [`apply`] because each
/// connection may hold several parameterized month keys.
pub(crate) fn changed_topics(old: &Config, new: &Config) -> Vec<TopicId> {
    let mut changed = Vec::new();
    if keybind_projection(old, &[]) != keybind_projection(new, &[])
        || workspace_keybind_projection(old) != workspace_keybind_projection(new)
        || theme_section(old, &[]) != theme_section(new, &[])
        || ui_section(old) != ui_section(new)
    {
        changed.push(TopicId::Config);
    }
    if old.weather != new.weather {
        changed.push(TopicId::Weather);
    }
    if differs(&old.metrics, &new.metrics) {
        changed.push(TopicId::Metrics);
    }
    // The gather reads `[usage]`; the spend block and the budget alerts read
    // whether the proxy is on and its caps.
    if differs(&old.usage, &new.usage)
        || old.model_proxy.enabled != new.model_proxy.enabled
        || differs(&old.model_proxy.budget, &new.model_proxy.budget)
    {
        changed.push(TopicId::Usage);
    }
    changed
}

/// The whole body of the read-only `config` topic.
pub(crate) fn config_projection(
    config: &Config,
    worktrees: &[(String, std::path::PathBuf, String)],
    user_themes: &[UserTheme],
    generation: u64,
) -> thegn_proto::view::ConfigView {
    thegn_proto::view::ConfigView {
        generation,
        theme: theme_section(config, user_themes),
        ui: ui_section(config),
        ..keybind_projection(config, worktrees)
    }
}

/// `[theme]` resolved to the colors the terminal UI draws with. Pure.
fn theme_section(config: &Config, users: &[UserTheme]) -> thegn_proto::view::ConfigThemeView {
    use thegn_core::theme_identity::{ThemeCatalog, builtin_named};
    let selected = config.theme.preset.as_str();
    // A preset in its canonical spelling, so a client finds it among its own; a
    // user theme by its name, which the config may select by ID instead.
    let name = builtin_named(selected)
        .or_else(|| {
            ThemeCatalog::new(users)
                .resolve_user(selected)
                .ok()
                .flatten()
                .map(|theme| theme.meta.name.as_str())
        })
        .unwrap_or(selected);
    thegn_proto::view::ConfigThemeView::from_palette(
        name,
        &config.palette_with_user_themes(selected, users),
    )
}

/// The presentation settings a client may follow. Pure.
fn ui_section(config: &Config) -> thegn_proto::view::ConfigUiView {
    use thegn_proto::view as wire;
    let count = |n: usize| u64::try_from(n).unwrap_or(u64::MAX);
    // Destructured in full: a new `[palette]` key must be considered here.
    let PaletteConfig {
        content_max_results,
        file_max_results,
        symbol_max_results,
        content_search_hidden,
        atuin_history,
    } = &config.palette;
    wire::ConfigUiView {
        version: wire::CONFIG_SECTION_VERSION,
        input: wire::ConfigInputView {
            copy_on_select: config.clipboard.copy_on_select,
            allow_pane_writes: config.clipboard.allow_pane_writes,
            word_separators: config.clipboard.word_separators.clone(),
        },
        toast: wire::ConfigToastView {
            stats_alerts: config.stats.alerts.toast,
        },
        palette: wire::ConfigPaletteView {
            content_max_results: count(*content_max_results),
            file_max_results: count(*file_max_results),
            symbol_max_results: count(*symbol_max_results),
            content_search_hidden: *content_search_hidden,
            atuin_history: *atuin_history,
        },
        density: wire::ConfigDensityView {
            pane_padding: config.theme.pane_padding,
        },
        motion: wire::ConfigMotionView {
            mascot: config.theme.mascot_motion.to_string(),
        },
    }
}

/// The user themes `config` may select. Empty for a built-in preset, which
/// reads no file.
pub(crate) async fn user_themes(config: &Config) -> Vec<UserTheme> {
    let preset = config.theme.preset.clone();
    if thegn_core::theme_identity::is_builtin(&preset) {
        return Vec::new();
    }
    let scan = tokio::task::spawn_blocking(move || {
        let dir = thegn_core::util::thegn_config_dir().join("themes");
        // The scan creates a missing directory; building a view must not.
        if !dir.is_dir() {
            return (Vec::new(), Vec::new());
        }
        crate::theme_store::scan_dir(&dir, Some(&preset))
    })
    .await;
    match scan {
        Ok((themes, warnings)) => {
            for warning in warnings {
                tracing::debug!(target: "thegn::views", "{warning}");
            }
            themes
        }
        Err(error) => {
            tracing::warn!(target: "thegn::views", %error, "user theme scan failed");
            Vec::new()
        }
    }
}

/// The full normal keybinding projection used by the read-only config topic.
pub(crate) fn keybind_projection(
    config: &Config,
    worktrees: &[(String, std::path::PathBuf, String)],
) -> thegn_proto::view::ConfigView {
    let layers_for = |root: Option<&Path>, slug: Option<&str>| {
        config
            .effective_keybinds(root, slug)
            .into_iter()
            .map(|layer| {
                layer
                    .normal
                    .into_iter()
                    .collect::<std::collections::BTreeMap<_, _>>()
            })
            .collect::<Vec<_>>()
    };
    let keybind_layers = layers_for(None, None);
    let mut merged = std::collections::BTreeMap::new();
    let mut owners = std::collections::BTreeMap::<String, String>::new();
    for layer in &keybind_layers {
        for (action, chord) in layer {
            let action = action.clone();
            if let Some(previous) = merged.get(&action)
                && let Some(owner) = owners.get(previous)
                && owner == &action
            {
                owners.remove(previous);
            }
            let chord = chord.trim().to_owned();
            if chord.is_empty() || chord.eq_ignore_ascii_case("none") {
                merged.insert(action, "none".into());
                continue;
            }
            if let Some(displaced) = owners.insert(chord.clone(), action.clone())
                && displaced != action
            {
                merged.insert(displaced, "none".into());
            }
            merged.insert(action, chord);
        }
    }
    let worktree_keybind_layers = worktrees
        .iter()
        .map(|(id, root, slug)| (id.clone(), layers_for(Some(root), Some(slug))))
        .collect();
    thegn_proto::view::ConfigView {
        keybinds: merged,
        keybind_layers,
        worktree_keybind_layers,
        ..Default::default()
    }
}

fn workspace_keybind_projection(
    config: &Config,
) -> std::collections::BTreeMap<String, Vec<std::collections::BTreeMap<String, String>>> {
    config
        .workspace
        .keys()
        .map(|slug| {
            let layers = config
                .effective_keybinds(None, Some(slug))
                .into_iter()
                .map(|layer| layer.normal.into_iter().collect())
                .collect();
            (slug.clone(), layers)
        })
        .collect()
}

fn calendar_config_changed(old: &Config, new: &Config) -> bool {
    differs(&old.calendar, &new.calendar)
}

/// Make `next` the configuration `svc`'s producers read, and poke the topics
/// whose inputs it changes. Returns the topics poked (a topic nobody subscribes
/// to ignores the poke).
///
/// The store happens before the pokes: a rebuild started by one must read the
/// new values.
pub(crate) fn apply(svc: &DaemonService, next: Arc<Config>) -> Vec<TopicId> {
    let previous = current(svc);
    let calendar_changed = calendar_config_changed(&previous, &next);
    let changed = changed_topics(&previous, &next);
    {
        let mut live = LIVE.lock().unwrap_or_else(|p| p.into_inner());
        let generation = live
            .get(&svc.daemon_id)
            .map_or(FIRST_GENERATION, |entry| entry.generation)
            + u64::from(changed.contains(&TopicId::Config));
        live.insert(
            svc.daemon_id.clone(),
            Live {
                config: Arc::clone(&next),
                generation,
            },
        );
    }
    if follows_schedulers(svc) {
        reconfigure_schedulers(&previous, &next);
    }
    for topic in &changed {
        svc.views.poke(topic);
    }
    // Repository overlays are files outside the daemon config. A daemon
    // config reload is the synchronization point that re-reads them into the
    // worktree projection, even when the daemon's own keybind fields match.
    svc.views.poke(&TopicId::Config);
    if calendar_changed {
        svc.views.poke_calendar_months();
    }
    changed
}

/// Start `svc`'s configuration watcher if it is not running. Idempotent; cheap
/// after the first call. Call it from a config-driven topic's builder, never
/// from construction: with no subscriber nothing may exist.
pub(crate) fn ensure_watching(svc: &Arc<DaemonService>) {
    let id = svc.daemon_id.clone();
    if !WATCHING
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(id.clone())
    {
        return;
    }
    let path = crate::config_source::path().unwrap_or_else(Config::path);
    let weak = Arc::downgrade(svc);
    let spawned = thegn_core::thread_name::try_spawn_named("thegn-viewcfg", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
        watch_service(&weak, &path);
    });
    if let Err(error) = spawned {
        WATCHING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
        tracing::warn!(
            target: "thegn::views",
            %error,
            "config watcher thread not started; config edits take effect on restart"
        );
    }
}

/// Whether a watcher was started for `daemon_id` (tests).
#[cfg(test)]
pub(crate) fn is_watching(daemon_id: &str) -> bool {
    WATCHING
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .contains(daemon_id)
}

/// The watcher thread's body: catch up once, then reload on every settled burst
/// of file events until the service is gone.
fn watch_service(svc: &Weak<DaemonService>, path: &Path) {
    // The file may have changed between the service's start and this first
    // subscription; one reload up front closes that window.
    if !reload_into(svc, reload_admitted) {
        return;
    }
    let Some(dir) = path.parent().map(Path::to_path_buf) else {
        return;
    };
    watch_dir(&dir, || reload_into(svc, reload_admitted));
}

/// Re-read the configuration through `reload` and apply it. `false` when the
/// service no longer exists (the watcher should end).
fn reload_into(svc: &Weak<DaemonService>, reload: impl FnOnce() -> Option<Arc<Config>>) -> bool {
    let Some(svc) = svc.upgrade() else {
        return false;
    };
    if let Some(next) = reload() {
        let poked = apply(&svc, next);
        if !poked.is_empty() {
            tracing::debug!(target: "thegn::views", topics = ?poked, "config reload re-pointed view topics");
        }
    }
    true
}

/// This process's latest admitted configuration, re-admitted from disk. `None`
/// when this process performed no startup admission (a unit test) or the
/// reload was refused (the producers keep their last good configuration; the
/// TUI's own banner reports the refusal).
fn reload_admitted() -> Option<Arc<Config>> {
    let update = crate::config_startup::loop_update(
        crate::config_startup::reload(),
        crate::config_startup::display,
    )?;
    match update {
        Ok(admitted) => Some(Arc::new(crate::channel_state::runtime_config(
            admitted.config().clone(),
            crate::channel_state::current(),
        ))),
        Err(error) => {
            tracing::warn!(
                target: "thegn::views",
                %error,
                "config reload refused; view producers keep their last configuration"
            );
            None
        }
    }
}

/// Watch `dir` and call `on_settled` once after each burst of events (a
/// trailing-edge debounce of [`DEBOUNCE`]); the loop ends when it returns
/// `false` or the watcher dies. Blocks the calling thread.
fn watch_dir(dir: &Path, on_settled: impl FnMut() -> bool) {
    watch_dir_with(dir, false, on_settled);
}

/// [`watch_dir`], optionally calling `on_settled` once right after the watch is
/// registered ("catch up"): a change that landed between the caller's last read
/// and the registration raises no event, so a caller that read first needs
/// this to close that window.
pub(super) fn watch_dir_with(dir: &Path, catch_up: bool, mut on_settled: impl FnMut() -> bool) {
    let (events, settled) = mpsc::channel::<()>();
    let registered = RecommendedWatcher::new(
        move |res: notify::Result<Event>| {
            if let Ok(event) = res
                && matches!(
                    event.kind,
                    notify::EventKind::Modify(_)
                        | notify::EventKind::Create(_)
                        | notify::EventKind::Remove(_)
                )
                && events.send(()).is_err()
            {
                tracing::trace!(target: "thegn::views", "config watcher consumer gone");
            }
        },
        crate::diff_watch::watcher_config(),
    );
    let mut watcher = match registered {
        Ok(watcher) => watcher,
        Err(error) => {
            tracing::warn!(target: "thegn::views", %error, "config watcher unavailable");
            return;
        }
    };
    if let Err(error) = watcher.watch(dir, RecursiveMode::NonRecursive) {
        tracing::warn!(target: "thegn::views", %error, dir = %dir.display(), "config directory not watched");
        return;
    }
    if catch_up && !on_settled() {
        return;
    }
    while settled.recv().is_ok() {
        // Trailing edge: wait for the burst to stop, then act once.
        while settled.recv_timeout(DEBOUNCE).is_ok() {}
        if !on_settled() {
            return;
        }
    }
}

#[cfg(test)]
#[path = "view_config_tests.rs"]
mod tests;
