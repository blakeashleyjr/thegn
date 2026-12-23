//! Glue between resident plugin app state, host tiles, and app input routing.

use crate::keymap::{Action, KeyMap, Mode};
use crate::sequence::{Key, MatchResult};

/// Visible host overlays that own input before a plugin app.
#[derive(Clone, Copy, Default)]
pub(crate) struct HostModals {
    pub(crate) active_menu: bool,
    pub(crate) palette: bool,
    pub(crate) host_input: bool,
    pub(crate) git_input: bool,
    pub(crate) rollback: bool,
    pub(crate) wizard_ui: bool,
    pub(crate) env_wizard_ui: bool,
    pub(crate) terminal_wizard_ui: bool,
    pub(crate) workspace_picker: bool,
    pub(crate) help_overlay: bool,
    pub(crate) theme_builder: bool,
    pub(crate) monitor: bool,
    pub(crate) diff_view: bool,
    pub(crate) board: bool,
    pub(crate) pr_view: bool,
    pub(crate) bar_detail: bool,
    pub(crate) replay: bool,
    pub(crate) search: bool,
    pub(crate) search_replace: bool,
    pub(crate) onboarding: bool,
    pub(crate) which_key: bool,
    pub(crate) which_key_filter: bool,
    pub(crate) hover_popup: bool,
}

impl HostModals {
    pub(crate) fn any(&self) -> bool {
        self.active_menu
            || self.palette
            || self.host_input
            || self.git_input
            || self.rollback
            || self.wizard_ui
            || self.env_wizard_ui
            || self.terminal_wizard_ui
            || self.workspace_picker
            || self.help_overlay
            || self.theme_builder
            || self.monitor
            || self.diff_view
            || self.board
            || self.pr_view
            || self.bar_detail
            || self.replay
            || self.search
            || self.search_replace
            || self.onboarding
            || self.which_key
            || self.which_key_filter
            || self.hover_popup
    }
}

/// Synchronize app context, descriptors, visibility and plugin tile pumps.
pub(crate) fn sync(
    app_host: &mut crate::apps::AppHost,
    plugins: &mut crate::handlers::plugins::PluginsState,
    keymap: &mut KeyMap,
    mode: Mode,
    modal: bool,
    cfg: &thegn_core::config::Config,
) -> bool {
    let active_id = app_host.active_id().unwrap_or("work");
    plugins.update_app_context(active_id, modal);
    keymap.sync_app_context(mode, active_id, modal);
    // A focus ticket's modal check happens here, after the host has applied
    // refresh results and knows which overlays own input this turn. The
    // request is consumed either way: a refused focus is never deferred.
    // Every pending request is consumed this turn, not just the first: a
    // leftover one would steal focus on a later turn, after the overlay that
    // refused it closed or after its navigation epoch went stale.
    let focus_request = plugins.take_focus_request();
    while plugins.take_focus_request().is_some() {}
    let focus_request = focus_request.filter(|_| !modal);
    let changed = app_host.sync_plugins(plugins.loading, plugins.app_tabs(), focus_request, cfg);
    let active_id = app_host.active_id().unwrap_or("work");
    plugins.update_app_context(active_id, modal);
    keymap.sync_app_context(mode, active_id, modal);
    app_host.pump_plugins() || changed
}

#[derive(PartialEq, Eq)]
pub(crate) enum KeyRoute {
    Action(Action),
    Pending,
    ToApp,
}

pub(crate) fn route_key(keymap: &mut KeyMap, mode: Mode, key: Key) -> KeyRoute {
    match keymap.dispatch_app(mode, key) {
        MatchResult::Matched(action) => KeyRoute::Action(action),
        MatchResult::Pending => KeyRoute::Pending,
        MatchResult::None => KeyRoute::ToApp,
    }
}

pub(crate) fn route_plugin_key(
    app_host: &mut crate::apps::AppHost,
    keymap: &mut KeyMap,
    mode: Mode,
    key: Key,
) -> KeyRoute {
    let route = route_key(keymap, mode, key.clone());
    if route == KeyRoute::ToApp
        && let Some(event) = crate::apps::input::to_kit(&key.code, key.mods)
    {
        app_host.handle_active_input(event);
    }
    route
}

pub(crate) fn command_active(app_host: &mut crate::apps::AppHost, action: &Action) -> bool {
    app_host.command_active(action.key())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn every_host_overlay_marks_plugin_input_modal() {
        let overlays = [
            HostModals {
                active_menu: true,
                ..HostModals::default()
            },
            HostModals {
                palette: true,
                ..HostModals::default()
            },
            HostModals {
                host_input: true,
                ..HostModals::default()
            },
            HostModals {
                git_input: true,
                ..HostModals::default()
            },
            HostModals {
                rollback: true,
                ..HostModals::default()
            },
            HostModals {
                wizard_ui: true,
                ..HostModals::default()
            },
            HostModals {
                env_wizard_ui: true,
                ..HostModals::default()
            },
            HostModals {
                terminal_wizard_ui: true,
                ..HostModals::default()
            },
            HostModals {
                workspace_picker: true,
                ..HostModals::default()
            },
            HostModals {
                help_overlay: true,
                ..HostModals::default()
            },
            HostModals {
                theme_builder: true,
                ..HostModals::default()
            },
            HostModals {
                monitor: true,
                ..HostModals::default()
            },
            HostModals {
                diff_view: true,
                ..HostModals::default()
            },
            HostModals {
                board: true,
                ..HostModals::default()
            },
            HostModals {
                pr_view: true,
                ..HostModals::default()
            },
            HostModals {
                bar_detail: true,
                ..HostModals::default()
            },
            HostModals {
                replay: true,
                ..HostModals::default()
            },
            HostModals {
                search: true,
                ..HostModals::default()
            },
            HostModals {
                search_replace: true,
                ..HostModals::default()
            },
            HostModals {
                onboarding: true,
                ..HostModals::default()
            },
            HostModals {
                which_key: true,
                ..HostModals::default()
            },
            HostModals {
                which_key_filter: true,
                ..HostModals::default()
            },
            HostModals {
                hover_popup: true,
                ..HostModals::default()
            },
        ];

        assert!(overlays.iter().all(HostModals::any));
        assert!(!HostModals::default().any());
    }

    // The fixture has one already-discovered resident AppTab, no outstanding
    // request, and no background-sync capability: steady sync must not arm a timer.
    #[test]
    fn hidden_plugin_app_matches_no_tile_idle_and_resumes_on_show() {
        let _channel_guard =
            crate::handlers::plugins::app_tests::channel_guard(thegn_core::channel::Channel::Dev);
        let cfg = thegn_core::config::Config::default();
        let mut plugins =
            crate::handlers::plugins::app_tests::test_state_with_app("idle", "app", "idle/app");
        plugins.loading = false;
        let shared = plugins.plugins["idle"].apps["app"].clone();
        shared
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .apply_view(thegn_core::plugin_app::AppView {
                state_scope: "default".into(),
                revision: 1,
                root: thegn_core::plugin_app::Widget::Text {
                    id: "root".into(),
                    title: "Ready".into(),
                    text: "idle".into(),
                },
                status: String::new(),
            })
            .expect("valid app view");
        let mut app_host = crate::apps::AppHost::from_config(&cfg);
        let mut keymap = crate::keymap::default_keymap();
        let mut settled = false;
        for _ in 0..4 {
            if !sync(
                &mut app_host,
                &mut plugins,
                &mut keymap,
                Mode::Normal,
                false,
                &cfg,
            ) {
                settled = true;
                break;
            }
        }
        assert!(settled, "plugin app sync must settle within four turns");
        app_host.set_active(crate::apps::ActiveApp::Tile(0));
        assert!(
            app_host.active_is_plugin(),
            "the resident app is the active tile"
        );
        let mut active_settled = false;
        for _ in 0..4 {
            if !sync(
                &mut app_host,
                &mut plugins,
                &mut keymap,
                Mode::Normal,
                false,
                &cfg,
            ) {
                active_settled = true;
                break;
            }
        }
        assert!(active_settled, "active plugin app context must settle");
        app_host.sync_visibility();
        for _ in 0..3 {
            assert!(!sync(
                &mut app_host,
                &mut plugins,
                &mut keymap,
                Mode::Normal,
                false,
                &cfg
            ));
            assert_eq!(plugins.next_app_deadline(), None);
            assert_eq!(
                crate::idle_poll::fold_deadline(
                    crate::idle_poll::poll_timeout(None, false, false, false),
                    plugins.next_app_deadline(),
                    Instant::now()
                ),
                None
            );
            assert_eq!(
                shared
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .test_pending_request_count(),
                0
            );
        }

        {
            let mut app = shared.lock().unwrap_or_else(|error| error.into_inner());
            app.session = Some(1);
            app.track_test_pending(thegn_core::plugin_app::AppEventParams {
                surface: "idle/app".into(),
                session: "test-session".into(),
                state_scope: "default".into(),
                revision: 1,
                focus_ticket: None,
                event: thegn_core::plugin_app::AppEvent::Invoke {
                    id: "refresh".into(),
                },
            });
        }
        let timeout = crate::idle_poll::fold_deadline(
            Some(Duration::from_secs(15)),
            plugins.next_app_deadline(),
            Instant::now(),
        );
        assert!(timeout.is_some_and(|remaining| remaining <= Duration::from_secs(15)));
        assert!(plugins.next_app_deadline().is_some());

        app_host.set_active(crate::apps::ActiveApp::Work);
        app_host.sync_visibility();
        assert!(!sync(
            &mut app_host,
            &mut plugins,
            &mut keymap,
            Mode::Normal,
            false,
            &cfg,
        ));
        let hidden_deadline = plugins.next_app_deadline();
        assert_eq!(hidden_deadline, None);
        assert_eq!(
            crate::idle_poll::fold_deadline(
                crate::idle_poll::poll_timeout(None, false, false, false),
                hidden_deadline,
                Instant::now(),
            ),
            None,
            "the hidden tile has the same poll deadline as no tile"
        );

        let inbox = crate::plugins::inbox::PluginInbox::default();
        inbox.set_active_app("work");
        let (outcome, hidden_wake) = inbox.push_with_wake(
            "idle".into(),
            1,
            thegn_svc::plugin::SessionEvent::Message(thegn_core::plugin_api::RpcMessage {
                id: None,
                method: "update".into(),
                params: serde_json::json!({
                    "surface":"idle/app",
                    "app":{"status":"hidden latest view"}
                }),
            }),
        );
        assert_eq!(outcome, crate::plugins::inbox::PushOutcome::Queued);
        let no_tile_wakes = 0usize;
        assert_eq!(usize::from(hidden_wake), no_tile_wakes);

        app_host.set_active(crate::apps::ActiveApp::Tile(0));
        app_host.sync_visibility();
        plugins.update_app_context("plugin:idle:app", false);
        inbox.set_active_app("plugin:idle:app");
        assert!(plugins.next_app_deadline().is_some());
        let (_, _, buffered) = inbox.pop().expect("hidden view remains queued until show");
        assert!(matches!(buffered,
            thegn_svc::plugin::SessionEvent::Message(message)
                if message.params["app"]["status"] == "hidden latest view"
        ));
        let (_, show_wake) = inbox.push_with_wake(
            "idle".into(),
            1,
            thegn_svc::plugin::SessionEvent::Message(thegn_core::plugin_api::RpcMessage {
                id: None,
                method: "update".into(),
                params: serde_json::json!({
                    "surface":"idle/app",
                    "app":{"status":"shown latest view"}
                }),
            }),
        );
        assert!(show_wake, "a shown app view resumes its terminal wake");
        let (_, _, latest) = inbox
            .pop()
            .expect("shown view is queued for the active app");
        assert!(matches!(latest,
            thegn_svc::plugin::SessionEvent::Message(message)
                if message.params["app"]["status"] == "shown latest view"
        ));
        drop(_channel_guard);
    }

    // A focus ticket is checked when the plugin's update is drained, against
    // the modal flag of the previous turn. A host overlay that opened since
    // (e.g. a menu raised by an async result) must still deny the focus, and
    // the refused request must not be deferred until the overlay closes.
    #[test]
    fn focus_request_is_refused_while_a_host_modal_owns_input() {
        let _channel_guard =
            crate::handlers::plugins::app_tests::channel_guard(thegn_core::channel::Channel::Dev);
        let cfg = thegn_core::config::Config::default();
        let mut plugins =
            crate::handlers::plugins::app_tests::test_state_with_app("focus", "app", "focus/app");
        plugins.loading = false;
        let shared = plugins.plugins["focus"].apps["app"].clone();
        let mut app_host = crate::apps::AppHost::from_config(&cfg);
        let mut keymap = crate::keymap::default_keymap();
        shared
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .focus_requested = true;

        sync(
            &mut app_host,
            &mut plugins,
            &mut keymap,
            Mode::Normal,
            true,
            &cfg,
        );
        assert_eq!(
            app_host.active_id(),
            Some("work"),
            "a host modal denies the plugin focus request"
        );
        assert!(
            !shared
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .focus_requested,
            "the refused request is consumed"
        );
        sync(
            &mut app_host,
            &mut plugins,
            &mut keymap,
            Mode::Normal,
            false,
            &cfg,
        );
        assert_eq!(
            app_host.active_id(),
            Some("work"),
            "a refused focus request is never deferred"
        );

        shared
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .focus_requested = true;
        sync(
            &mut app_host,
            &mut plugins,
            &mut keymap,
            Mode::Normal,
            false,
            &cfg,
        );
        assert_eq!(
            app_host.active_id(),
            Some("plugin:focus:app"),
            "without a modal the focus request is applied"
        );
        drop(_channel_guard);
    }

    // Two resident apps can each hold a valid focus request after one inbox
    // drain. A host modal refuses the turn's focus: every pending request is
    // consumed, so none survives to steal focus once the overlay closes.
    #[test]
    fn every_pending_focus_request_is_refused_while_a_host_modal_owns_input() {
        let _channel_guard =
            crate::handlers::plugins::app_tests::channel_guard(thegn_core::channel::Channel::Dev);
        let cfg = thegn_core::config::Config::default();
        let mut plugins =
            crate::handlers::plugins::app_tests::test_state_with_app("alpha", "app", "alpha/app");
        let beta =
            crate::handlers::plugins::app_tests::test_state_with_app("beta", "app", "beta/app");
        plugins.plugins.extend(beta.plugins);
        plugins.loading = false;
        let alpha = plugins.plugins["alpha"].apps["app"].clone();
        let beta = plugins.plugins["beta"].apps["app"].clone();
        let mut app_host = crate::apps::AppHost::from_config(&cfg);
        let mut keymap = crate::keymap::default_keymap();
        for shared in [&alpha, &beta] {
            shared
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .focus_requested = true;
        }

        sync(
            &mut app_host,
            &mut plugins,
            &mut keymap,
            Mode::Normal,
            true,
            &cfg,
        );
        assert_eq!(app_host.active_id(), Some("work"));
        for shared in [&alpha, &beta] {
            assert!(
                !shared
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .focus_requested,
                "every refused request is consumed"
            );
        }
        sync(
            &mut app_host,
            &mut plugins,
            &mut keymap,
            Mode::Normal,
            false,
            &cfg,
        );
        assert_eq!(
            app_host.active_id(),
            Some("work"),
            "no refused focus request is deferred until the modal closes"
        );
        drop(_channel_guard);
    }
}
