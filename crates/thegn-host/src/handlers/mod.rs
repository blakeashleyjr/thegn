//! Event-loop drain handlers extracted from `run.rs` (which is pinned by the
//! keep-god-files-flat guidance): each submodule owns the loop-side handling of one
//! off-thread producer's channel, taking the loop locals it mutates as a
//! context struct. The loop calls one `drain_*` per wake; everything here runs
//! ON the loop and must stay I/O-free.

pub(crate) mod adopt;
pub(crate) mod approvals;
pub(crate) mod attention;
pub(crate) mod calendar;
pub(crate) mod cast_export;
pub(crate) mod close;
pub(crate) mod config_reload;
pub(crate) mod crash;
pub(crate) mod creating;
pub(crate) mod daemon_lifecycle;
pub(crate) mod drawer;
pub(crate) mod focus_persist;
pub(crate) mod host;
pub(crate) mod host_heal;
pub(crate) mod launch;
pub(crate) mod materialize;
pub(crate) use crate::media_panel;
pub(crate) mod merge_queue;
pub(crate) mod onboarding;
pub(crate) mod overlay;
pub(crate) mod pane_geometry;
pub(crate) mod pane_zoom;
pub(crate) mod panel_changes;
pub(crate) mod paste_image;
pub(crate) mod plugin_apps;
pub(crate) mod plugins;
pub(crate) mod pr_queue;
pub(crate) mod prefetch_policy;
pub(crate) mod prewarm;
pub(crate) mod provision;
pub(crate) mod quit_confirm;
pub(crate) mod repo_trust;
pub(crate) mod ring;
pub(crate) mod sandbox_panel;
pub(crate) mod session_fork;
pub(crate) mod share_panel;
pub(crate) mod sidebar_actions;
pub(crate) mod sidebar_activate;
pub(crate) mod sidebar_collapse;
pub(crate) mod sidebar_folder;
pub(crate) mod sidebar_keys;
pub(crate) mod sidebar_mouse;
pub(crate) mod sidebar_persist;
pub(crate) mod sidebar_reorder;
pub(crate) mod sidebar_scroll;
pub(crate) mod startup;
pub(crate) mod startup_watchdog;
pub(crate) mod status;
pub(crate) mod status_line;
pub(crate) mod switch;
pub(crate) mod switch_cache;
pub(crate) mod tab_keys;
pub(crate) mod take_me_there;
pub(crate) mod task_output;
pub(crate) mod terminal;
pub(crate) mod theme_builder;
pub(crate) mod tracker;
pub(crate) mod usage_alert;
pub(crate) mod voice;
pub(crate) mod wizard;
pub(crate) mod workspace_remove;
pub(crate) mod worktree_attach;
pub(crate) mod worktree_delete;
pub(crate) mod worktree_launch;
pub(crate) mod worktree_rename;

/// Remember the first-launch keymap-preset choice (item 621) in the client
/// preferences, so the picker is not shown again. Choosing "default" is a
/// choice too: it records that the user was asked.
pub(crate) fn remember_keymap_preset(preset: &str) {
    crate::client_prefs::update(|prefs| prefs.keymap.preset = Some(preset.to_string()));
}

/// Persist a first-launch keymap-preset choice (item 621) and record it on
/// `cfg`, returning the status line to show. The caller rebuilds the live
/// keymap from `cfg` (that reassignment stays on the loop). Extracted from the
/// pinned `run.rs`.
pub(crate) fn apply_keymap_preset(preset: &str, cfg: &mut thegn_core::config::Config) -> String {
    remember_keymap_preset(preset);
    cfg.keymap_preset = preset.to_string();
    if preset == "default" {
        "Keymap: thegn defaults".into()
    } else {
        format!("Keymap preset: {preset}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choosing_a_preset_is_remembered_and_applied() {
        crate::client_prefs::reset_for_test();
        let mut cfg = thegn_core::config::Config::default();
        let status = apply_keymap_preset("vim", &mut cfg);
        assert_eq!(status, "Keymap preset: vim");
        assert_eq!(cfg.keymap_preset, "vim");
        assert_eq!(crate::client_prefs::keymap_preset().as_deref(), Some("vim"));
    }

    #[test]
    fn choosing_the_default_is_a_remembered_choice_too() {
        crate::client_prefs::reset_for_test();
        let mut cfg = thegn_core::config::Config::default();
        assert_eq!(
            apply_keymap_preset("default", &mut cfg),
            "Keymap: thegn defaults"
        );
        assert_eq!(
            crate::client_prefs::keymap_preset().as_deref(),
            Some("default")
        );
        remember_keymap_preset("vscode");
        assert_eq!(
            crate::client_prefs::keymap_preset().as_deref(),
            Some("vscode")
        );
    }
}
