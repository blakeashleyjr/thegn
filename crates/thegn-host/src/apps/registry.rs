//! The app-tab registry: one entry per embeddable [`AppTile`], so adding a
//! tile is adding a row here — `AppHost::from_config` and `start_slot_tile`
//! iterate it instead of carrying per-app arms.
//!
//! A static slice rather than `inventory`/`linkme`: every tile is in-tree,
//! link-section collection is the one mechanism that behaves differently on
//! the not-yet-green macOS/Windows legs, and a slice is greppable. Out-of-tree
//! tiles (a plugin-supplied grid view) will be one dynamic entry appended at
//! load time, not a second registry.

use tg_kit::AppTile;
use thegn_core::config::Config;

/// Tile constructor; `Err` is a user-facing reason that becomes a `Failed` slot.
pub type BuildFn =
    fn(tg_kit::ChangeHook, &Config, tokio::runtime::Handle) -> Result<Box<dyn AppTile>, String>;

/// One registrable app tab.
pub struct AppBuilder {
    /// Stable tab id (`[apps] tab_order` / `default_tab` name it).
    pub id: &'static str,
    /// Chip label.
    pub label: &'static str,
    /// Whether this config opts the tab in. Off by default keeps the AI-free
    /// shell a single `work` tab.
    pub enabled: fn(&Config) -> bool,
    /// Construct the tile. Runs on the loop thread on first focus; anything
    /// slow must go off-thread and report back through the [`ChangeHook`].
    ///
    /// [`ChangeHook`]: tg_kit::ChangeHook
    pub build: BuildFn,
}

pub static APP_BUILDERS: &[AppBuilder] = &[AppBuilder {
    id: "observe",
    label: "Observe",
    enabled: |cfg| cfg.observe.enabled,
    build: |hook, cfg, rt| {
        super::build_observe_tile(
            hook,
            &cfg.observe,
            rt,
            super::kit_theme(&crate::chrome::palette_snapshot()),
            super::observe_host_feed().clone(),
        )
    },
}];

/// The registered builder for a tab id.
pub fn builder(id: &str) -> Option<&'static AppBuilder> {
    APP_BUILDERS.iter().find(|b| b.id == id)
}

/// Builders this config enables, in registry order.
pub fn enabled(cfg: &Config) -> impl Iterator<Item = &'static AppBuilder> {
    APP_BUILDERS.iter().filter(move |b| (b.enabled)(cfg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_ids_are_unique_and_not_the_work_tab() {
        let mut seen = std::collections::HashSet::new();
        for b in APP_BUILDERS {
            assert!(seen.insert(b.id), "duplicate app id {}", b.id);
            assert_ne!(b.id, "work", "`work` is the built-in IDE tab, not an app");
            assert!(!b.label.is_empty());
            assert_eq!(builder(b.id).map(|x| x.id), Some(b.id));
        }
        assert!(builder("nope").is_none());
        assert_eq!(
            thegn_core::config::AppsConfig::BUILTIN_TABS
                .into_iter()
                .filter(|id| *id != "work")
                .collect::<Vec<_>>(),
            APP_BUILDERS
                .iter()
                .map(|builder| builder.id)
                .collect::<Vec<_>>(),
            "every non-work built-in tab must have a host builder on this target"
        );
    }

    #[test]
    fn enabled_builders_appear_in_the_host_tab_order() {
        let mut cfg = Config::default();
        assert!(builder("observe").is_some(), "observe is a known candidate");
        assert_eq!(enabled(&cfg).count(), 0, "apps are opt-in");
        cfg.observe.enabled = true;
        let ids: Vec<&str> = enabled(&cfg).map(|b| b.id).collect();
        assert_eq!(ids, ["observe"]);
        let host = super::super::AppHost::from_config(&cfg);
        let labels = host.tab_labels();
        assert!(
            labels.iter().any(|l| l.contains("Observe")),
            "enabled app missing from tab order: {labels:?}"
        );
        let off = super::super::AppHost::from_config(&Config::default());
        assert!(!off.tab_labels().iter().any(|l| l.contains("Observe")));
    }

    #[test]
    fn stable_channel_hides_observe_palette_and_tab_navigation() {
        use thegn_core::channel::{Channel, Feature};
        use termwiz::input::{KeyCode, Modifiers};

        let _channel_guard = crate::handlers::plugins::app_tests::channel_guard(Channel::Stable);
        let mut cfg = Config::default();
        cfg.observe.enabled = true;

        assert_eq!(cfg.clamp_to_channel(Channel::Stable), [Feature::Observe]);
        assert!(!cfg.observe.enabled);

        let host = super::super::AppHost::from_config(&cfg);
        assert_eq!(host.tab_labels(), vec!["work".to_string()]);
        assert_eq!(host.tab_count(), 1);
        assert_eq!(
            super::super::tab_chord(Modifiers::ALT, &KeyCode::Char('2'), host.tab_count()),
            None,
            "Alt+2 must not claim a missing second app tab"
        );

        let session = crate::session::Session::default();
        let palette = crate::palette::build_palette_seed(&session, &cfg, &[]);
        assert!(
            palette.iter().all(|item| item.key != "observe"),
            "stable command palette must not expose an Observe action"
        );
        let config_help = palette
            .iter()
            .find(|item| item.key == "help:config-reference")
            .expect("config reference is included in the production palette seed");
        assert!(
            !config_help.search.to_lowercase().contains("observe"),
            "stable palette search must not expose Observe config instructions"
        );
        let (help, errors) = crate::help::pages::build_registry(&cfg);
        assert!(errors.is_empty(), "stable help registry errors: {errors:?}");
        let config_reference = help
            .page("config-reference")
            .expect("generated config reference is registered");
        assert!(
            !config_reference.body.to_lowercase().contains("observe"),
            "stable help config reference must not expose Observe instructions"
        );

        let mut dev_cfg = Config::default();
        dev_cfg.observe.enabled = true;
        assert!(dev_cfg.clamp_to_channel(Channel::Dev).is_empty());
        assert_eq!(
            super::super::AppHost::from_config(&dev_cfg).tab_labels(),
            vec!["work".to_string(), "Observe".to_string()]
        );
    }
}
