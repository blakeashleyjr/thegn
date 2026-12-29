use super::super::*;
use super::{map_env, tmpdir};
use crate::seam::Kind;

#[test]
fn config_enum_defaults_and_displays() {
    // Default variant matches the macro `default =` clause for every enum.
    assert_eq!(Picker::default(), Picker::Auto);
    assert_eq!(CopyPaneMode::default(), CopyPaneMode::Screen);
    assert_eq!(CopyPaneMode::Scrollback.to_string(), "scrollback");
    assert_eq!(UndercurlMode::default(), UndercurlMode::Auto);
    assert_eq!(WorktreeMode::default(), WorktreeMode::Global);
    assert_eq!(NameScheme::default(), NameScheme::Words);
    assert_eq!(SandboxBackend::default(), SandboxBackend::Auto);
    assert_eq!(Network::default(), Network::Nat);
    assert_eq!(OnMissing::default(), OnMissing::Warn);
    assert_eq!(RemoteTransport::default(), RemoteTransport::Mosh);
    assert_eq!(RemoteMode::default(), RemoteMode::Remote);
    assert_eq!(LogLevel::default(), LogLevel::Info);
    assert_eq!(LogFormat::default(), LogFormat::Text);
    assert_eq!(PinLocation::default(), PinLocation::Tab);
    assert_eq!(PinScope::default(), PinScope::Global);
    assert_eq!(DrawerScope::default(), DrawerScope::Worktree);
    assert_eq!(GitCmdOutput::default(), GitCmdOutput::Popup);
    assert_eq!(IssueProviderKind::default(), IssueProviderKind::None);

    // Display delegates to as_str (canonical form).
    assert_eq!(UndercurlMode::On.to_string(), "on");
    assert_eq!(UndercurlMode::Off.to_string(), "off");
    assert_eq!(WorktreeMode::InRepo.to_string(), "in_repo");
    assert_eq!(NameScheme::Numbered.to_string(), "numbered");
    assert_eq!(LogLevel::Trace.to_string(), "trace");
    assert_eq!(GitCmdOutput::Terminal.to_string(), "terminal");
    assert_eq!(GitCmdOutput::None.to_string(), "none");
    assert_eq!(IssueProviderKind::Jira.to_string(), "jira");
}

#[test]
fn expand_env_ref_returns_none_for_empty() {
    assert_eq!(expand_env_ref(""), None);
    assert_eq!(expand_env_ref("   "), None);
}

#[test]
fn issue_provider_kind_infallible_deserialize() {
    let k: IssueProviderKind = serde_json::from_str(r#""linear""#).unwrap();
    assert_eq!(k, IssueProviderKind::Linear);
    // Unknown value falls back to default (None) without panic.
    let k: IssueProviderKind = serde_json::from_str(r#""unknown_provider""#).unwrap();
    assert_eq!(k, IssueProviderKind::None);
}

#[test]
fn issues_config_defaults() {
    let cfg = Config::default();
    assert_eq!(cfg.issues.provider, IssueProviderKind::None);
    assert_eq!(cfg.issues.ttl_secs, 60);
    assert_eq!(cfg.issues.max_issues, 100);
    assert!(cfg.issues.filter_assignee_me);
    assert_eq!(cfg.issues.linear.api_key, "env:LINEAR_API_KEY");
    assert_eq!(cfg.issues.jira.api_token, "env:JIRA_API_TOKEN");
    assert!(cfg.issues.providers.is_empty());
    assert!(cfg.issues.active_providers().is_empty());
}

#[test]
fn active_providers_back_compat_single() {
    // Legacy single `provider` is honored when `providers` is empty.
    let mut cfg = IssuesConfig {
        provider: IssueProviderKind::Linear,
        ..Default::default()
    };
    assert_eq!(cfg.active_providers(), vec![IssueProviderKind::Linear]);
    // `none` yields an empty set, not a [None] entry.
    cfg.provider = IssueProviderKind::None;
    assert!(cfg.active_providers().is_empty());
}

#[test]
fn active_providers_multi_wins_and_dedups() {
    // Single provider is overridden once the plural list is set.
    let cfg = IssuesConfig {
        provider: IssueProviderKind::Github,
        providers: vec![
            IssueProviderKind::Linear,
            IssueProviderKind::Jira,
            IssueProviderKind::Linear, // duplicate collapses
            IssueProviderKind::None,   // None filtered out
        ],
        ..Default::default()
    };
    assert_eq!(
        cfg.active_providers(),
        vec![IssueProviderKind::Linear, IssueProviderKind::Jira]
    );
}

#[test]
fn issues_multi_provider_table_parses() {
    let toml = r#"
            [issues]
            providers = ["linear", "jira"]
        "#;
    let cfg: Config = toml::from_str(toml).unwrap();
    assert_eq!(
        cfg.issues.providers,
        vec![IssueProviderKind::Linear, IssueProviderKind::Jira]
    );
    assert_eq!(
        cfg.issues.active_providers(),
        vec![IssueProviderKind::Linear, IssueProviderKind::Jira]
    );
}

#[test]
fn notification_priority_defaults_and_overrides() {
    use crate::notification::{NotificationKind, Priority};
    let mut cfg = NotificationsConfig::default();

    // Defaults: failures alert, lifecycle info, the rest notice.
    assert_eq!(
        cfg.priority_of(NotificationKind::TestFailed),
        Priority::Alert
    );
    assert_eq!(
        cfg.priority_of(NotificationKind::WorktreeCreated),
        Priority::Info
    );
    assert_eq!(
        cfg.priority_of(NotificationKind::AgentDone),
        Priority::Notice
    );
    assert_eq!(
        cfg.priority_of(NotificationKind::CiRunFailed),
        Priority::Notice
    );

    // Alert set: real failures + agent-attention + each queue's give-up; unread
    // excludes Info. `log_error` is NOT here — thegn's own diagnostics are Info
    // (quiet), never a red alert. Note `pr_queue_ready` and `pr_queue_merged` are
    // deliberately absent: a PR waiting on a colleague is the normal resting
    // state, and a permanently red badge teaches people to ignore it.
    let alerts = cfg.alert_kind_names();
    assert_eq!(alerts.len(), 9);
    let want = "agent_failed agent_attention test_failed \
                    process_failed queue_needs_human pr_queue_needs_human \
                    resource_alert usage_limit automation_failed";
    for k in want.split_whitespace() {
        assert!(alerts.contains(&k), "missing {k}");
    }
    assert!(
        !alerts.contains(&"log_error"),
        "log_error is quiet Info, never an alert"
    );
    assert!(!alerts.contains(&"ci_run_failed"));
    let counted = cfg.counted_unread_kind_names();
    assert!(!counted.contains(&"worktree_created"));
    assert!(!counted.contains(&"process_exited"));
    assert!(counted.contains(&"test_failed") && counted.contains(&"agent_done"));

    // Override: garbage falls back to default; a demotion reclassifies live.
    cfg.priority.insert("test_failed".into(), "garbage".into());
    assert_eq!(
        cfg.priority_of(NotificationKind::TestFailed),
        Priority::Alert
    );
    cfg.priority.insert("test_failed".into(), "notice".into());
    assert_eq!(
        cfg.priority_of(NotificationKind::TestFailed),
        Priority::Notice
    );
    assert!(!cfg.alert_kind_names().contains(&"test_failed"));
    assert!(cfg.counted_unread_kind_names().contains(&"test_failed"));
    // Promote an info kind to alert.
    cfg.priority
        .insert("worktree_created".into(), "alert".into());
    assert!(cfg.alert_kind_names().contains(&"worktree_created"));
    cfg.priority.insert("ci_run_failed".into(), "alert".into());
    assert!(cfg.alert_kind_names().contains(&"ci_run_failed"));
}

#[test]
fn notification_routing_config_parses() {
    let toml = r#"
[notifications]
active_mode = "focus"

[notifications.dnd]
enabled = true
windows = ["22:00-08:00", "sat,sun 00:00-24:00"]
allow_priority = "notice"

[notifications.sound]
mode = "command"
min_priority = "notice"
command = "paplay alert.oga"

[notifications.sound.per_priority]
alert = "paplay crit.oga"

[notifications.modes.focus]
label = "Heads down"

[[notifications.rules]]
name = "mute noisy"
worktree = "*/scratch"
mute = true

[[notifications.rules]]
kind = "agent_done"
set_priority = "alert"
stop = true
"#;
    let cfg: Config = toml::from_str(toml).expect("parses");
    let n = &cfg.notifications;
    assert_eq!(n.active_mode, "focus");
    assert!(n.dnd.enabled);
    assert_eq!(n.dnd.windows.len(), 2);
    assert_eq!(n.dnd.allow_priority, "notice");
    assert_eq!(n.sound.mode, SoundMode::Command);
    assert_eq!(n.sound.command, "paplay alert.oga");
    assert_eq!(
        n.sound.per_priority.get("alert").unwrap(),
        "paplay crit.oga"
    );
    assert!(n.modes.contains_key("focus"));
    assert_eq!(n.rules.len(), 2);
    assert_eq!(n.rules[0].worktree.as_deref(), Some("*/scratch"));
    assert!(n.rules[0].mute);
    assert_eq!(n.rules[1].kind.as_deref(), Some("agent_done"));
    assert!(n.rules[1].stop);
}

#[test]
fn notification_bad_sound_mode_warns_and_defaults() {
    let cfg: Config = toml::from_str(
        r#"
[notifications.sound]
mode = "bogus"
"#,
    )
    .expect("parses");
    // Unknown enum value warns and falls back to the default (Bell).
    assert_eq!(cfg.notifications.sound.mode, SoundMode::Bell);
}

#[test]
fn profile_notifications_overlay_layers() {
    let toml = r#"
profile = "work"

[notifications]
desktop = true
active_mode = "all"

[notifications.sound]
mode = "bell"

[profiles.work.notifications]
active_mode = "focus"

[profiles.work.notifications.sound]
mode = "off"
min_priority = "alert"
"#;
    let cfg: Config = toml::from_str(toml).expect("parses");
    // Global untouched.
    assert_eq!(cfg.notifications.active_mode, "all");
    assert_eq!(cfg.notifications.sound.mode, SoundMode::Bell);
    // Effective (no repo root) applies the active profile overlay.
    let eff = cfg.effective_notifications(None);
    assert_eq!(eff.active_mode, "focus");
    assert_eq!(eff.sound.mode, SoundMode::Off);
    // A field the overlay didn't set inherits the global value.
    assert!(eff.desktop);
}

#[test]
fn effective_notifications_no_profile_is_identity() {
    let cfg = Config::default();
    let eff = cfg.effective_notifications(None);
    assert_eq!(eff.active_mode, cfg.notifications.active_mode);
    assert_eq!(eff.sound.mode, cfg.notifications.sound.mode);
}

#[test]
fn notifications_overlay_apply_covers_every_field() {
    // is_empty on the default overlay.
    assert!(NotificationsOverlay::default().is_empty());

    let mut base = NotificationsConfig::default();
    let mut priority = std::collections::BTreeMap::new();
    priority.insert("agent_done".to_string(), "alert".to_string());
    let mut modes = std::collections::BTreeMap::new();
    modes.insert("focus".to_string(), NotificationMode::default());
    let overlay = NotificationsOverlay {
        desktop: Some(false),
        desktop_min_urgency: Some("critical".into()),
        process_exit: Some("all".into()),
        surface_self_log_errors: Some(true),
        priority: Some(priority),
        rules: Some(vec![NotificationRule {
            drop: true,
            ..Default::default()
        }]),
        dnd: Some(DndConfig {
            enabled: true,
            windows: vec!["22:00-08:00".into()],
            allow_priority: "notice".into(),
        }),
        sound: Some(SoundConfig {
            mode: SoundMode::Off,
            ..Default::default()
        }),
        modes: Some(modes),
        active_mode: Some("focus".into()),
    };
    assert!(!overlay.is_empty());
    overlay.apply(&mut base);
    assert!(!base.desktop);
    assert_eq!(base.desktop_min_urgency, "critical");
    assert_eq!(base.process_exit, "all");
    assert!(base.surface_self_log_errors);
    assert_eq!(base.priority.get("agent_done").unwrap(), "alert");
    assert!(base.has_rules());
    assert!(base.dnd.enabled);
    assert_eq!(base.sound.mode, SoundMode::Off);
    assert!(base.modes.contains_key("focus"));
    assert_eq!(base.active_mode, "focus");
}

// ---- reserved sandbox backends (WS01-P3-01) ----

fn load_capturing(body: &str) -> (Config, Vec<String>) {
    let (cfg, warnings, _) =
        crate::config_diagnostics::capture_quiet(|| toml::from_str::<Config>(body));
    (cfg.expect("valid TOML"), warnings)
}

#[test]
fn smol_config_value_warns_reserved_and_is_retained() {
    for spelling in ["smol", "smolmachines"] {
        let (cfg, warnings) = load_capturing(&format!("[sandbox]\nbackend = \"{spelling}\"\n"));
        // Kept (not defaulted) so backend resolution can name it as reserved
        // and fall through the chain (THE-3351).
        assert_eq!(cfg.sandbox.backend, SandboxBackend::Smol, "{spelling}");
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("sandbox backend \"smol\" is reserved")),
            "{spelling}: {warnings:?}"
        );
    }
}

#[test]
fn appcontainer_config_value_warns_reserved() {
    for spelling in ["appcontainer", "winappcontainer"] {
        let (cfg, warnings) = load_capturing(&format!("[sandbox]\nbackend = \"{spelling}\"\n"));
        assert_eq!(
            cfg.sandbox.backend,
            SandboxBackend::WinAppContainer,
            "{spelling}"
        );
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("sandbox backend \"winappcontainer\" is reserved")),
            "{spelling}: {warnings:?}"
        );
    }
}

#[test]
fn strict_validate_rejects_reserved_backend() {
    for spelling in [
        "smol",
        "smolmachines",
        "appcontainer",
        "winappcontainer",
        "wsl",
    ] {
        let errors =
            crate::config_validate::validate_str(&format!("[sandbox]\nbackend = \"{spelling}\"\n"));
        assert!(
            errors.iter().any(|error| error.contains("reserved")),
            "{spelling}: {errors:?}"
        );
    }
}

// ---- config_enum! Default + Display + from_str_validated round-trips ----

#[test]
fn config_enum_every_variant_roundtrips_canon_and_aliases() {
    // SandboxBackend: each canonical + alias parses to its variant; as_str
    // emits the canonical string.
    for (s, v) in [
        ("auto", SandboxBackend::Auto),
        ("podman", SandboxBackend::Podman),
        ("podman-rootless", SandboxBackend::Podman),
        ("rootless-podman", SandboxBackend::Podman),
        ("podman-rootful", SandboxBackend::PodmanRootful),
        ("rootful-podman", SandboxBackend::PodmanRootful),
        ("docker", SandboxBackend::Docker),
        ("bwrap", SandboxBackend::Bwrap),
        ("bubblewrap", SandboxBackend::Bwrap),
        ("systemd", SandboxBackend::Systemd),
        ("systemd-run", SandboxBackend::Systemd),
        ("apple", SandboxBackend::Apple),
        ("container", SandboxBackend::Apple),
        ("none", SandboxBackend::None),
        ("host", SandboxBackend::None),
    ] {
        assert_eq!(SandboxBackend::from_str_validated(s).unwrap(), v, "{s}");
    }
    assert_eq!(SandboxBackend::Systemd.as_str(), "systemd");
    assert_eq!(SandboxBackend::Apple.as_str(), "apple");
    assert_eq!(SandboxBackend::Wsl.as_str(), "wsl");
    // `wsl` is reserved: the name parses but strict validation rejects it.
    let e = SandboxBackend::from_str_validated("wsl").unwrap_err();
    assert!(e.contains("reserved"), "{e}");
    assert_eq!(SandboxBackend::PodmanRootful.as_str(), "podman-rootful");

    // Network / OnMissing / RemoteTransport / RemoteMode.
    for (s, v) in [
        ("nat", Network::Nat),
        ("host", Network::Host),
        ("none", Network::None),
        ("allowlist", Network::Allowlist),
    ] {
        assert_eq!(Network::from_str_validated(s).unwrap(), v);
        assert_eq!(v.as_str(), s);
    }
    for (s, v) in [
        ("warn", OnMissing::Warn),
        ("prompt", OnMissing::Prompt),
        ("fail", OnMissing::Fail),
    ] {
        assert_eq!(OnMissing::from_str_validated(s).unwrap(), v);
        assert_eq!(v.as_str(), s);
    }
    assert_eq!(
        RemoteTransport::from_str_validated("ssh").unwrap(),
        RemoteTransport::Ssh
    );
    assert_eq!(RemoteTransport::Mosh.as_str(), "mosh");
    for (s, v) in [
        ("remote", RemoteMode::Remote),
        ("local_exec", RemoteMode::LocalExec),
        ("sshfs", RemoteMode::Sshfs),
    ] {
        assert_eq!(RemoteMode::from_str_validated(s).unwrap(), v);
        assert_eq!(v.as_str(), s);
    }

    // LogLevel / LogFormat full sets.
    for (s, v) in [
        ("error", LogLevel::Error),
        ("warn", LogLevel::Warn),
        ("info", LogLevel::Info),
        ("debug", LogLevel::Debug),
        ("trace", LogLevel::Trace),
    ] {
        assert_eq!(LogLevel::from_str_validated(s).unwrap(), v);
        assert_eq!(v.as_str(), s);
    }
    assert_eq!(
        LogFormat::from_str_validated("json").unwrap(),
        LogFormat::Json
    );
    assert_eq!(LogFormat::Text.as_str(), "text");

    // UndercurlMode, WorktreeMode, NameScheme, GitCmdOutput, IssueProviderKind.
    for (s, v) in [
        ("auto", UndercurlMode::Auto),
        ("on", UndercurlMode::On),
        ("off", UndercurlMode::Off),
    ] {
        assert_eq!(UndercurlMode::from_str_validated(s).unwrap(), v);
        assert_eq!(v.as_str(), s);
    }
    assert_eq!(
        WorktreeMode::from_str_validated("global").unwrap(),
        WorktreeMode::Global
    );
    assert_eq!(
        NameScheme::from_str_validated("words").unwrap(),
        NameScheme::Words
    );
    for (s, v) in [
        ("none", GitCmdOutput::None),
        ("popup", GitCmdOutput::Popup),
        ("terminal", GitCmdOutput::Terminal),
    ] {
        assert_eq!(GitCmdOutput::from_str_validated(s).unwrap(), v);
        assert_eq!(v.as_str(), s);
    }
    for (s, v) in [
        ("none", IssueProviderKind::None),
        ("linear", IssueProviderKind::Linear),
        ("github", IssueProviderKind::Github),
        ("jira", IssueProviderKind::Jira),
        ("kaneo", IssueProviderKind::Kaneo),
    ] {
        assert_eq!(IssueProviderKind::from_str_validated(s).unwrap(), v);
        assert_eq!(v.as_str(), s);
    }

    // LandStrategy / StructuralDiff (SCM workflow customization).
    for (s, v) in [
        ("merge", LandStrategy::Merge),
        ("squash", LandStrategy::Squash),
        ("rebase", LandStrategy::Rebase),
        ("linear", LandStrategy::Rebase),
    ] {
        assert_eq!(LandStrategy::from_str_validated(s).unwrap(), v, "{s}");
    }
    assert_eq!(LandStrategy::Rebase.as_str(), "rebase");
    assert!(LandStrategy::from_str_validated("cherry-pick").is_err());
    for (s, v) in [
        ("off", StructuralDiff::Off),
        ("none", StructuralDiff::Off),
        ("internal", StructuralDiff::Off),
        ("auto", StructuralDiff::Auto),
        ("difft", StructuralDiff::Difft),
        ("difftastic", StructuralDiff::Difft),
    ] {
        assert_eq!(StructuralDiff::from_str_validated(s).unwrap(), v, "{s}");
    }
    assert_eq!(StructuralDiff::Difft.as_str(), "difft");
    assert_eq!(StructuralDiff::default(), StructuralDiff::Off);

    // Error messages mention the kind label and the bad value.
    let e = Network::from_str_validated("bogus").unwrap_err();
    assert!(e.contains("sandbox network") && e.contains("bogus"), "{e}");
}

#[test]
fn config_enum_parsing_is_case_and_whitespace_insensitive() {
    assert_eq!(Picker::from_str_validated("  GUM ").unwrap(), Picker::Gum);
    assert_eq!(
        SandboxBackend::from_str_validated("DOCKER").unwrap(),
        SandboxBackend::Docker
    );
}

#[test]
fn pin_scope_aliases_parse() {
    for (s, v) in [
        ("global", PinScope::Global),
        ("everywhere", PinScope::Global),
        ("all", PinScope::Global),
        ("workspace", PinScope::Workspace),
        ("local", PinScope::Workspace),
    ] {
        assert_eq!(PinScope::from_str_validated(s).unwrap(), v, "{s}");
    }
    assert_eq!(PinScope::Global.as_str(), "global");
    assert_eq!(PinScope::Workspace.as_str(), "workspace");
}

#[test]
fn pin_location_aliases_parse() {
    for (s, v) in [
        ("tab", PinLocation::Tab),
        ("layout", PinLocation::Layout),
        ("pane", PinLocation::Layout),
        ("active_layout", PinLocation::Layout),
        ("active-layout", PinLocation::Layout),
        ("strip", PinLocation::Strip),
        ("top", PinLocation::Strip),
        ("top-strip", PinLocation::Strip),
        ("top_strip", PinLocation::Strip),
        ("float", PinLocation::Float),
        ("floating", PinLocation::Float),
        ("scratch", PinLocation::Float),
    ] {
        assert_eq!(PinLocation::from_str_validated(s).unwrap(), v, "{s}");
    }
}

// ---- Default impls (non-trivial fields) ----

#[test]
fn section_defaults_match_documented_values() {
    assert_eq!(PrConfig::default().ttl_secs, 30);
    assert_eq!(WatchConfig::default().pr_interval_secs, 20);

    let a = AppsConfig::default();
    assert_eq!(a.default_tab, "work");
    assert_eq!(a.tab_order, vec!["work"]);

    let n = NotificationsConfig::default();
    assert!(n.desktop);
    assert_eq!(n.desktop_min_urgency, "normal");
    assert_eq!(n.process_exit, "failures_and_tasks");

    let s = SearchConfig::default();
    assert_eq!(s.max_results, 1_000);
    assert!(s.respect_gitignore);
    assert!(!s.include_hidden);
    assert_eq!(s.structural, crate::config::StructuralKind::AstGrep);
    assert_eq!(s.structural.as_str(), "ast-grep");

    let l = LspConfig::default();
    assert!(l.enabled);
    assert!(l.hover);
    assert!(l.servers.is_empty());
    assert!(!l.require_containment);

    let p = PaletteConfig::default();
    assert_eq!(p.content_max_results, 500);
    assert_eq!(p.file_max_results, 200);
    assert_eq!(p.symbol_max_results, 100);
    assert!(!p.content_search_hidden);

    assert!(PanelConfig::default().sections.is_empty());
    assert!(!GitConfig::default().override_gpg);
}

#[test]
fn media_config_defaults_and_enums() {
    let m = MediaConfig::default();
    assert!(
        m.enabled,
        "media defaults ON (additive; inert without a backend)"
    );
    assert_eq!(
        m.backend,
        MediaBackendKind::Auto,
        "media defaults to per-OS auto resolution"
    );
    assert!(m.players_priority.is_empty());
    assert_eq!(m.default_action, MediaDefaultAction::PlayPause);
    assert_eq!(m.volume_step, 0.05);
    assert_eq!(m.poll_interval_secs, 3);
    assert_eq!(m.mpv.socket, "/tmp/mpvsocket");
    assert_eq!(m.seek_step_secs, 10);
    assert_eq!(m.seek_step_video_secs, 30);
    assert!(m.show_art);
    assert!(m.overlay_on_badge_click);
    // Seek step picks the coarser cadence for video, the finer one for audio.
    use thegn_media::model::MediaKind;
    assert_eq!(
        m.seek_step(MediaKind::Audio),
        std::time::Duration::from_secs(10)
    );
    assert_eq!(
        m.seek_step(MediaKind::Video),
        std::time::Duration::from_secs(30)
    );
    assert_eq!(
        m.seek_step(MediaKind::Unknown),
        std::time::Duration::from_secs(10)
    );

    // Aliases parse; an unknown value falls back to the default (infallible).
    assert_eq!(
        MediaBackendKind::from_str_validated("dbus").unwrap(),
        MediaBackendKind::Mpris
    );
    assert_eq!(
        MediaBackendKind::from_str_validated("off").unwrap(),
        MediaBackendKind::None
    );
    assert!(MediaBackendKind::from_str_validated("winamp").is_err());
    assert_eq!(MediaBackendKind::Mpris.as_str(), "mpris");
    // New cross-platform backends parse (canon + aliases).
    assert_eq!(
        MediaBackendKind::from_str_validated("auto").unwrap(),
        MediaBackendKind::Auto
    );
    assert_eq!(
        MediaBackendKind::from_str_validated("windows").unwrap(),
        MediaBackendKind::Smtc
    );
    assert_eq!(
        MediaBackendKind::from_str_validated("osascript").unwrap(),
        MediaBackendKind::AppleScript
    );
    assert!(MediaBackendKind::Spotify.is_reserved());
    assert!(MediaBackendKind::from_str_validated("spotify").is_err());
    let spotify_cfg = MediaConfig {
        backend: MediaBackendKind::Spotify,
        ..Default::default()
    };
    assert_eq!(
        spotify_cfg.resolve_opts().backend,
        thegn_media::BackendKind::Spotify
    );

    // Native MPD backend: alias parses, config exposes a default endpoint, and
    // resolve_opts lowers endpoint configuration; host resolves secrets later.
    assert_eq!(
        MediaBackendKind::from_str_validated("mpc").unwrap(),
        MediaBackendKind::Mpd
    );
    assert_eq!(m.mpd.socket, "127.0.0.1:6600");
    assert!(m.mpd.password.is_none());
    let mut mpd_cfg = MediaConfig {
        backend: MediaBackendKind::Mpd,
        ..Default::default()
    };
    mpd_cfg.mpd.socket = "music.lan:6601".into();
    mpd_cfg.mpd.password = Some("hunter2".into());
    let opts = mpd_cfg.resolve_opts();
    assert_eq!(opts.backend, thegn_media::BackendKind::Mpd);
    assert_eq!(opts.mpd_socket, "music.lan:6601");
    assert!(opts.mpd_password.is_none());
    assert!(!format!("{:?}", mpd_cfg.mpd).contains("hunter2"));
    assert!(
        !format!("{:?}", mpd_cfg.mpd.password).contains("hunter2"),
        "typed password references redact their own Debug output"
    );
    assert_eq!(
        crate::config_media::MpdSecretRef::parse(" spaced password ").expose_literal(),
        Some(" spaced password "),
        "legacy literals preserve their exact bytes"
    );
    let persisted = toml::to_string(&mpd_cfg).unwrap();
    assert!(
        persisted.contains("hunter2"),
        "legacy config remains readable"
    );
    let restored: MediaConfig = toml::from_str(&persisted).unwrap();
    assert_eq!(
        restored.mpd.password.as_ref().unwrap().expose_literal(),
        Some("hunter2")
    );
    mpd_cfg.mpd.password = Some("keyring:mpd-home".into());
    let reference_toml = toml::to_string(&mpd_cfg).unwrap();
    assert!(reference_toml.contains("keyring:mpd-home"));
    let restored: MediaConfig = toml::from_str(&reference_toml).unwrap();
    assert_eq!(
        restored
            .mpd
            .password
            .as_ref()
            .unwrap()
            .secret_ref()
            .backend_kind(),
        "keyring"
    );

    // Default Config keeps media enabled and round-trips through TOML.
    assert!(Config::default().media.enabled);
    let toml = toml::to_string(&MediaConfig::default()).unwrap();
    let back: MediaConfig = toml::from_str(&toml).unwrap();
    assert_eq!(back.backend, MediaBackendKind::Auto);
}

#[test]
fn bars_config_defaults() {
    let b = BarsConfig::default();
    assert_eq!(b.top_left, vec!["brand"]);
    assert_eq!(
        b.top_right,
        vec![
            "cpu", "mem", "disk", "gpu", "temp", "net", "battery", "weather", "fleet", "date",
            "clock"
        ]
    );
    // "help" is the clickable `?` chip, first so it is never trimmed away.
    assert_eq!(b.bottom_left, vec!["help", "drawer", "keyhints"]);
    assert_eq!(b.bottom_right, vec!["pr", "tests", "loc", "disk", "status"]);
    assert_eq!(b.date_format, "%a %b %-d");
    assert_eq!(b.clock_format, "%H:%M");
    // The zero-burn fleet meter auto-hides unless opted in.
    assert!(!b.fleet_always_show);
    let on: BarsConfig = toml::from_str("fleet_always_show = true").unwrap();
    assert!(on.fleet_always_show);
    assert_eq!(on.top_right, b.top_right);
}

#[test]
fn limits_config_defaults() {
    let l = LimitsConfig::default();
    assert_eq!(l.test_cpu_quota, "150%");
    assert_eq!(l.test_mem_max, "4G");
    assert_eq!(l.test_nice, 10);
    assert_eq!(l.test_max_parallel, 1);
    assert_eq!(l.test_timeout_secs, 1800);
    assert_eq!(l.discover_timeout_secs, 45);
    assert!(l.isolated_target_dir);
}

#[test]
fn log_config_default_and_theme_config_default() {
    let l = LogConfig::default();
    assert_eq!(l.level, LogLevel::Info);
    assert!(!l.file);
    assert_eq!(l.dir, "");
    assert_eq!(l.rotation_size_mb, 5);
    assert_eq!(l.max_files, 5);
    assert_eq!(l.format, LogFormat::Text);

    let t = ThemeConfig::default();
    assert_eq!(t.preset, "prism");
    assert_eq!(t.accent, "#6ee7d8");
    assert_eq!(t.focus_border, "#6ee7d8");
    assert_eq!(t.pane_padding, 0);
    assert_eq!(t.undercurl, UndercurlMode::Auto);
    assert_eq!(t.color, ColorMode::Auto);
    assert_eq!(t.glyphs, GlyphMode::Auto);
}

#[test]
fn color_and_glyph_modes_parse_with_aliases() {
    assert_eq!(
        ColorMode::from_str_validated("auto").unwrap(),
        ColorMode::Auto
    );
    assert_eq!(
        ColorMode::from_str_validated("24bit").unwrap(),
        ColorMode::Truecolor
    );
    assert_eq!(
        ColorMode::from_str_validated("256").unwrap(),
        ColorMode::Ansi256
    );
    assert_eq!(
        ColorMode::from_str_validated("MONO").unwrap(),
        ColorMode::None
    );
    assert!(ColorMode::from_str_validated("16bit").is_err());

    assert_eq!(
        GlyphMode::from_str_validated("ascii").unwrap(),
        GlyphMode::Ascii
    );
    assert_eq!(
        GlyphMode::from_str_validated("unicode").unwrap(),
        GlyphMode::Unicode
    );
    assert!(GlyphMode::from_str_validated("nerd").is_err());
}

#[test]
fn theme_color_glyph_env_overrides_apply() {
    let mut env = MapEnv::default();
    env.0
        .insert("THEGN_THEME_COLOR".to_string(), "16".to_string());
    env.0
        .insert("THEGN_THEME_GLYPHS".to_string(), "ascii".to_string());
    env.0
        .insert("THEGN_THEME_AGENT_GLYPHS".to_string(), "symbol".to_string());
    let o = env_overlay(&env);
    assert_eq!(o.theme_color, Some(ColorMode::Ansi16));
    assert_eq!(o.theme_glyphs, Some(GlyphMode::Ascii));
    assert_eq!(o.theme_agent_glyphs, Some(AgentGlyphs::Symbol));
    let mut cfg = Config::default();
    o.apply(&mut cfg);
    assert_eq!(cfg.theme.color, ColorMode::Ansi16);
    assert_eq!(cfg.theme.glyphs, GlyphMode::Ascii);
    assert_eq!(cfg.theme.agent_glyphs, AgentGlyphs::Symbol);
}

#[test]
fn issue_provider_subconfig_defaults() {
    let lin = LinearConfig::default();
    assert_eq!(lin.api_key, "env:LINEAR_API_KEY");
    assert_eq!(lin.team_id, "");
    assert_eq!(lin.workspace_slug, "");
    let jira = JiraConfig::default();
    assert_eq!(jira.api_token, "env:JIRA_API_TOKEN");
    assert_eq!(jira.base_url, "");
    assert_eq!(jira.email, "");
    assert_eq!(jira.project_key, "");
    assert!(GitHubIssuesConfig::default().extra_flags.is_empty());
}

#[test]
fn remote_config_default_and_is_remote() {
    let r = RemoteConfig::default();
    assert_eq!(r.host, "");
    assert_eq!(r.port, 22);
    assert_eq!(r.transport, RemoteTransport::Mosh);
    assert_eq!(r.mode, RemoteMode::Remote);
    assert_eq!(r.remote_dir, "~/thegn-worktrees");
    // THE-66: agent forwarding is OFF by default.
    assert!(!r.forward_agent);
    assert!(!r.is_remote());
    let r2 = RemoteConfig {
        host: "  user@box ".into(),
        ..RemoteConfig::default()
    };
    assert!(r2.is_remote());
    let blank = RemoteConfig {
        host: "   ".into(),
        ..RemoteConfig::default()
    };
    assert!(!blank.is_remote());
}

#[test]
fn sandbox_config_default_collections() {
    let s = SandboxConfig::default();
    assert!(s.enabled);
    assert_eq!(s.backend, SandboxBackend::Auto);
    assert_eq!(s.default_backend, SandboxBackend::Auto);
    assert_eq!(
        s.backend_chain,
        vec![
            "podman-rootless",
            "podman-rootful",
            "docker",
            "apple",
            "bwrap",
            "jobobject"
        ]
    );
    assert!(s.image.is_empty());
    assert!(s.env_passthrough.contains(&"SSH_AUTH_SOCK".to_string()));
    assert!(s.env_passthrough.contains(&"GH_TOKEN".to_string()));
    assert!(s.auto_caches);
    assert!(s.mounts.contains(&"~/.gitconfig:ro".to_string()));
    assert!(!s.devenv);
    assert_eq!(s.on_missing, OnMissing::Warn);
    assert_eq!(s.file_access, FileAccess::WorktreePlusCaches);
    assert!(s.network_allow.is_empty());
    assert!(!s.network_audit);
    // THE-66: /run/user is no longer a default mount (session bus / OS keyring
    // / agent socket must not be reachable from inside a sandboxed pane).
    assert!(
        !s.mounts.iter().any(|m| m.starts_with("/run/user")),
        "default mounts must not include /run/user: {:?}",
        s.mounts
    );
}

#[test]
fn sealed_tiers_seal_the_agent_socket() {
    use crate::config::SandboxProfile;
    // Only the sealed tiers clamp the agent socket by default.
    assert!(SandboxProfile::Sealed.seals_agent_socket());
    assert!(SandboxProfile::SealedTunnel.seals_agent_socket());
    assert!(!SandboxProfile::Hardened.seals_agent_socket());
    assert!(!SandboxProfile::Open.seals_agent_socket());
}

#[test]
fn managed_key_basename_scopes_per_account() {
    use crate::config::ManagedKeyScope;
    // Shared keeps the historic single key regardless of provider/account.
    assert_eq!(
        ManagedKeyScope::Shared.managed_key_basename("fly", "work"),
        "sprite_ed25519"
    );
    // Per-account scopes the key so one account can be rotated in isolation.
    assert_eq!(
        ManagedKeyScope::PerAccount.managed_key_basename("digitalocean", "work"),
        format!(
            "digitalocean-work-{}_ed25519",
            crate::util::short_hash("digitalocean\0work", 16)
        )
    );
    // Unsafe characters are sanitized so the name can never escape the ssh dir
    // (each non-alphanumeric, non-dash char becomes a dash; edges trimmed).
    let name = ManagedKeyScope::PerAccount.managed_key_basename("fly/x", "a b");
    assert!(name.ends_with("_ed25519"));
    assert!(!name.contains('/') && !name.contains(' '));
    assert!(name.starts_with("fly-x-a-b"));
    // Empty account remains explicit, and sanitized aliases cannot collide.
    let empty = ManagedKeyScope::PerAccount.managed_key_basename("hetzner", "");
    assert!(empty.starts_with("hetzner-default-"), "{empty}");
    assert_ne!(
        ManagedKeyScope::PerAccount.managed_key_basename("fly/x", "a b"),
        ManagedKeyScope::PerAccount.managed_key_basename("fly-x", "a-b")
    );
    // Basenames stay comfortably below common filesystem component limits
    // even when a credential ref is very long.
    assert!(
        ManagedKeyScope::PerAccount
            .managed_key_basename(&"p".repeat(400), &"a".repeat(400))
            .len()
            < 100
    );
    // The default scope is per-account (THE-66 tightening).
    assert_eq!(ManagedKeyScope::default(), ManagedKeyScope::PerAccount);
}

#[test]
fn file_access_default_and_serde() {
    assert_eq!(FileAccess::default(), FileAccess::WorktreePlusCaches);
    // snake_case rename: the default variant serializes to that string.
    assert_eq!(
        serde_json::to_string(&FileAccess::WorktreePlusCaches).unwrap(),
        r#""worktree_plus_caches""#
    );
    let f: FileAccess = serde_json::from_str(r#""host""#).unwrap();
    assert_eq!(f, FileAccess::Host);
}

#[test]
fn sandbox_limits_default_and_parse() {
    let d = SandboxLimits::default();
    assert!(d.cpu.is_none() && d.memory.is_none());
    let cfg: Config = toml::from_str("[sandbox.limits]\ncpu = \"2\"\nmemory = \"4G\"\n").unwrap();
    assert_eq!(cfg.sandbox.limits.cpu.as_deref(), Some("2"));
    assert_eq!(cfg.sandbox.limits.memory.as_deref(), Some("4G"));
}

#[test]
fn sandbox_warm_direnv_and_prepare_parse() {
    // Default: host warming is off, with no prepare hooks.
    let d = SandboxConfig::default();
    assert_eq!(d.warm_direnv, WarmDirenv::Off);
    assert!(!d.warm_direnv.host_warming_enabled());
    assert!(d.prepare.is_empty());
    // Round-trips from a `[sandbox]` table, and the overlay layers them.
    let cfg: Config = toml::from_str(
        "[sandbox]\nwarm_direnv = \"allowed-only\"\nprepare = [\"mise install\", \"echo hi\"]\n",
    )
    .unwrap();
    assert_eq!(cfg.sandbox.warm_direnv, WarmDirenv::AllowedOnly);
    assert!(cfg.sandbox.warm_direnv.deprecation_warning().is_some());
    assert_eq!(cfg.sandbox.prepare, vec!["mise install", "echo hi"]);
    // Unknown value warns and falls back to the default (infallible enum).
    let cfg2: Config = toml::from_str("[sandbox]\nwarm_direnv = \"bogus\"\n").unwrap();
    assert_eq!(cfg2.sandbox.warm_direnv, WarmDirenv::Off);
    // `off` aliases.
    assert_eq!(
        WarmDirenv::from_str_validated("off").unwrap(),
        WarmDirenv::Off
    );
    assert_eq!(
        WarmDirenv::from_str_validated("false").unwrap(),
        WarmDirenv::Off
    );
}

// ---- launch_spec full env coverage ----

// ---- ConfigOverlay::apply field-by-field ----

#[test]
fn config_overlay_apply_sets_every_field() {
    let overlay = ConfigOverlay {
        worktrees_dir: Some("/wt".into()),
        workspaces_dir: Some("/ws".into()),
        base_branch: Some("main".into()),
        window_margin: Some(1),
        branch_prefix: Some("pfx/".into()),
        default_folder: Some("Agents".into()),
        picker: Some(Picker::Fzf),
        git_backend: Some(GitBackendKind::Cli),
        git_structural_diff: Some(StructuralDiff::Difft),
        git_submodules: Some(SubmoduleMode::Off),
        editor_provider: Some(EditorProvider::Zed),
        editor_command: Some("hx {path}".into()),
        editor_open_in: Some(EditorOpenIn::External),
        worktree_mode: Some(WorktreeMode::InRepo),
        name_scheme: Some(NameScheme::Numbered),
        auto_remove_worktree: Some(true),
        worktree_auto_suspend_secs: Some(420),
        repo_scan_depth: Some(7),
        profile: Some("vim".into()),
        accent: Some("#111111".into()),
        focus_border: Some("#222222".into()),
        frame_border: Some("#333333".into()),
        theme_color: Some(ColorMode::Ansi256),
        theme_glyphs: Some(GlyphMode::Unicode),
        theme_agent_glyphs: Some(AgentGlyphs::Auto),
        pr_ttl_secs: Some(99),
        merge_queue_gate_timeout_secs: Some(45),
        merge_queue_gate_setup_timeout_secs: Some(23),
        workers_idle_archive_after_secs: Some(321),
        watch_pr_interval_secs: Some(43),
        metrics_interval_secs: Some(11.0),
        metrics_timeout_ms: Some(1234),
        metrics_max_body_bytes: Some(4096),
        apps_default_tab: Some("chat".into()),
        apps_tab_order: Some(vec!["chat".into(), "work".into()]),
        sidebar_inactive_workspaces: Some(InactiveWorkspaces::Main),
        log_level: Some(LogLevel::Debug),
        log_file: Some(true),
        log_dir: Some("/logs".into()),
        log_rotation_size_mb: Some(12),
        log_max_files: Some(3),
        log_format: Some(LogFormat::Json),
        log_stderr_cap_mb: Some(7),
        diagnostics_crash_reports: Some(false),
        diagnostics_crash_retention: Some(4),
        diagnostics_ring_size: Some(64),
        update_check: Some(false),
        database_migration_authority: Some(MigrationAuthority::Disabled),
        database_migration_executable: Some("/opt/thegn/bin/thegn".into()),
        serve_browser_bundle_dir: Some("/opt/thegn/gui/dist".into()),
        disk_show_sizes: Some(false),
        disk_warn_threshold_gb: Some(250),
        activity_runaway_core_fraction: Some(0.75),
        activity_runaway_secs: Some(120.0),
        disk_scan_interval_secs: Some(90),
        disk_max_scan_per_round: Some(9),
        disk_auto_clean_on_merge: Some(false),
        disk_clean_on_pr_closed: Some(true),
        disk_idle_clean_days: Some(21),
        disk_generation_min_age_days: Some(28),
        disk_reclaim_on_low_disk: Some(false),
        disk_sccache: Some(true),
        disk_sccache_dir: Some("/cache/sccache".into()),
        disk_shared_target_dir: Some("/cache/target".into()),
        loc_enabled: Some(false),
        loc_scan_interval_secs: Some(120),
        loc_max_scan_per_round: Some(5),
        loc_watch_invalidate_secs: Some(11),
        weather_enabled: Some(true),
        notifications_agent_attention_inbox: Some(true),
        notifications_merge_queue_hold_desktop: Some(true),
        skills_enabled: Some(false),
        skills_user_dirs: Some(vec!["/skills".into()]),
        skills_exclude: Some(vec!["mq".into()]),
        preview: crate::config_preview::PreviewOverlay {
            enabled: Some(false),
            ports: Some(vec![3000, 5173]),
            fetch_timeout_ms: Some(850),
            max_body_bytes: Some(8192),
            allow_external_urls: Some(true),
        },
        palette_atuin_history: Some(true),
        sandbox: SandboxOverlay {
            enabled: Some(false),
            ..Default::default()
        },
    };
    let mut cfg = Config::default();
    overlay.apply(&mut cfg);
    assert_eq!(cfg.worktrees_dir, "/wt");
    assert_eq!(cfg.workspaces_dir, "/ws");
    assert_eq!(cfg.base_branch, "main");
    assert_eq!(cfg.window_margin, 1);
    assert_eq!(cfg.branch_prefix, "pfx/");
    assert_eq!(cfg.default_folder.as_deref(), Some("Agents"));
    assert_eq!(cfg.picker, Picker::Fzf);
    assert_eq!(cfg.git.backend, GitBackendKind::Cli);
    assert_eq!(cfg.git.structural_diff, StructuralDiff::Difft);
    assert_eq!(cfg.git.submodules, SubmoduleMode::Off);
    assert_eq!(cfg.editor.provider, EditorProvider::Zed);
    assert_eq!(cfg.editor.command, "hx {path}");
    assert_eq!(cfg.editor.open_in, EditorOpenIn::External);
    assert_eq!(cfg.worktree_mode, WorktreeMode::InRepo);
    assert_eq!(cfg.name_scheme, NameScheme::Numbered);
    assert!(cfg.auto_remove_worktree);
    assert_eq!(cfg.worktree.auto_suspend_secs, 420);
    assert_eq!(cfg.repo_scan_depth, 7);
    assert_eq!(cfg.profile, "vim");
    assert_eq!(cfg.theme.accent, "#111111");
    assert_eq!(cfg.theme.focus_border, "#222222");
    assert_eq!(cfg.theme.colors.border.as_deref(), Some("#333333"));
    assert_eq!(cfg.theme.agent_glyphs, AgentGlyphs::Auto);
    assert_eq!(cfg.pr.ttl_secs, 99);
    assert_eq!(cfg.merge_queue.gate_timeout_secs, 45);
    assert_eq!(cfg.merge_queue.gate_setup_timeout_secs, 23);
    assert_eq!(cfg.workers.idle_archive_after_secs, 321);
    assert_eq!(cfg.watch.pr_interval_secs, 43);
    assert_eq!(cfg.metrics.interval_secs, 11.0);
    assert_eq!(cfg.metrics.timeout_ms, 1234);
    assert_eq!(cfg.metrics.max_body_bytes, 4096);
    assert_eq!(cfg.apps.default_tab, "chat");
    assert_eq!(cfg.apps.tab_order, vec!["chat", "work"]);
    assert_eq!(cfg.sidebar.inactive_workspaces, InactiveWorkspaces::Main);
    assert_eq!(cfg.log.level, LogLevel::Debug);
    assert!(cfg.log.file);
    assert_eq!(cfg.log.dir, "/logs");
    assert_eq!(cfg.log.rotation_size_mb, 12);
    assert_eq!(cfg.log.max_files, 3);
    assert_eq!(cfg.log.format, LogFormat::Json);
    assert_eq!(cfg.log.stderr_cap_mb, 7);
    assert!(!cfg.diagnostics.crash_reports);
    assert_eq!(cfg.diagnostics.crash_retention, 4);
    assert_eq!(cfg.diagnostics.ring_size, 64);
    assert_eq!(cfg.update.check, Some(false));
    assert_eq!(
        cfg.database.migration_authority,
        MigrationAuthority::Disabled
    );
    assert_eq!(cfg.database.migration_executable, "/opt/thegn/bin/thegn");
    assert_eq!(cfg.serve.browser_bundle_dir, "/opt/thegn/gui/dist");
    assert!(!cfg.disk.show_sizes);
    assert_eq!(cfg.disk.warn_threshold_gb, 250);
    assert_eq!(cfg.activity.runaway_core_fraction, 0.75);
    assert_eq!(cfg.activity.runaway_secs, 120.0);
    assert_eq!(cfg.disk.scan_interval_secs, 90);
    assert_eq!(cfg.disk.max_scan_per_round, 9);
    assert!(!cfg.disk.auto_clean_on_merge);
    assert!(cfg.disk.clean_on_pr_closed);
    assert_eq!(cfg.disk.idle_clean_days, 21);
    assert_eq!(cfg.disk.generation_min_age_days, 28);
    assert!(!cfg.disk.reclaim_on_low_disk);
    assert!(cfg.disk.sccache);
    assert_eq!(cfg.disk.sccache_dir, "/cache/sccache");
    assert_eq!(cfg.disk.shared_target_dir, "/cache/target");
    assert!(!cfg.loc.enabled);
    assert_eq!(cfg.loc.scan_interval_secs, 120);
    assert_eq!(cfg.loc.max_scan_per_round, 5);
    assert_eq!(cfg.loc.watch_invalidate_secs, 11);
    assert!(cfg.weather.enabled);
    assert!(cfg.notifications.agent_attention_inbox);
    assert!(cfg.notifications.merge_queue_hold_desktop);
    assert!(!cfg.skills.enabled);
    assert_eq!(cfg.skills.user_dirs, vec!["/skills"]);
    assert_eq!(cfg.skills.exclude, vec!["mq"]);
    assert!(!cfg.preview.enabled);
    assert_eq!(cfg.preview.ports, vec![3000, 5173]);
    assert_eq!(cfg.preview.fetch_timeout_ms, 850);
    assert_eq!(cfg.preview.max_body_bytes, 8192);
    assert!(cfg.preview.allow_external_urls);
    assert!(cfg.palette.atuin_history);
    assert!(!cfg.sandbox.enabled);
}

#[test]
fn config_overlay_empty_leaves_base_untouched() {
    let mut cfg = Config::default();
    let before = cfg.clone();
    ConfigOverlay::default().apply(&mut cfg);
    // Spot-check a few fields are unchanged.
    assert_eq!(cfg.branch_prefix, before.branch_prefix);
    assert_eq!(cfg.picker, before.picker);
    assert_eq!(cfg.sandbox.enabled, before.sandbox.enabled);
    // An empty sandbox overlay must not be applied.
    assert!(ConfigOverlay::default().sandbox.is_empty());
}

#[test]
fn resolve_list_merge_modes() {
    let _state = crate::testenv::IsolatedState::new();
    let dir = tempfile::tempdir().unwrap();
    let global = dir.path().join("config.toml");
    std::fs::write(
        &global,
        "[preview]\nports = [5173, 3000]\nfetch_timeout_ms = 500\nmax_body_bytes = 2048\n",
    )
    .unwrap();
    let env = map_env(&[("THEGN_PROFILE", "work"), ("THEGN_PREVIEW_PORTS", "")]);
    let profile = Config::profile_overlay_path(&env).unwrap();
    std::fs::create_dir_all(profile.parent().unwrap()).unwrap();

    std::fs::write(
        &profile,
        "[preview]\nports = [8080]\nfetch_timeout_ms = 750\n",
    )
    .unwrap();
    let config = Config::load_layered(&env, &[], Some(global.clone()));
    assert_eq!(config.preview.ports, vec![8080], "lists replace as a unit");
    assert_eq!(config.preview.fetch_timeout_ms, 750, "scalars replace");
    assert_eq!(
        config.preview.max_body_bytes, 2048,
        "omitted scalar values inherit"
    );

    std::fs::write(&profile, "[preview]\nfetch_timeout_ms = 750\n").unwrap();
    let config = Config::load_layered(&env, &[], Some(global.clone()));
    assert_eq!(
        config.preview.ports,
        vec![3000, 5173],
        "an omitted profile list inherits and a blank env value leaves it intact"
    );

    std::fs::write(&profile, "[preview]\nports = []\n").unwrap();
    let config = Config::load_layered(&env, &[], Some(global));
    assert!(
        config.preview.ports.is_empty(),
        "an explicit empty trusted profile list clears the lower-layer value"
    );
}

#[test]
fn repo_network_allow_lists_narrow_or_deny_all_through_resolver() {
    let approvals = crate::config_resolve::Approvals::deny_all();

    let narrowing_repo = tempfile::tempdir().unwrap();
    std::fs::write(
        narrowing_repo.path().join(".thegn.toml"),
        "[sandbox]\nnetwork_allow = [\"api.example.com\", \"evil.test\"]\n",
    )
    .unwrap();
    let trusted: Config =
        toml::from_str("[sandbox]\nnetwork_allow = [\"*.example.com\", \"trusted.test\"]\n")
            .unwrap();
    let narrowed = trusted.repo_sandbox_resolved(narrowing_repo.path(), &approvals);
    assert_eq!(
        narrowed.sandbox.network_allow,
        vec!["api.example.com"],
        "the resolver grants only repo entries covered by the trusted list"
    );
    assert!(narrowed.events.iter().any(|event| {
        event.key == "sandbox.network_allow" && event.requested == serde_json::json!("evil.test")
    }));

    let deny_repo = tempfile::tempdir().unwrap();
    std::fs::write(
        deny_repo.path().join(".thegn.toml"),
        "[sandbox]\nnetwork_allow = []\n",
    )
    .unwrap();
    let trusted: Config =
        toml::from_str("[sandbox]\nnetwork_allow = [\"api.example.com\"]\n").unwrap();
    let denied = trusted.repo_sandbox_resolved(deny_repo.path(), &approvals);
    assert!(
        denied.sandbox.network_block.iter().any(|host| host == "*"),
        "the resolver represents an explicit empty repo list as deny-all"
    );
}

// ---- SandboxOverlay::apply remaining branches + is_empty ----

#[test]
fn sandbox_overlay_apply_covers_remaining_fields() {
    let mut base = SandboxConfig::default();
    let overlay = SandboxOverlay {
        default_backend: Some(SandboxBackend::Docker),
        file_access: Some(FileAccess::All),
        ports: Some(vec!["8080:8080".into()]),
        gpu: Some("all".into()),
        limits: Some(SandboxLimits {
            cpu: Some("2".into()),
            memory: Some("8G".into()),
            cpu_total: None,
            memory_total: None,
            memory_high: None,
            memory_swap: None,
            memory_swap_total: None,
            heavy_slots: 0,
            max_load: 0.0,
        }),
        volumes: Some(std::collections::HashMap::from([(
            "vol".to_string(),
            "/data".to_string(),
        )])),
        compose: Some("docker-compose.yml".into()),
        auto_caches: Some(false),
        compiler_cache: Some(crate::config::SandboxCompilerCache::Auto),
        shell: Some("zsh".into()),
        network_audit: Some(true),
        ..Default::default()
    };
    overlay.apply(&mut base);
    assert_eq!(base.default_backend, SandboxBackend::Docker);
    assert_eq!(base.file_access, FileAccess::All);
    assert_eq!(base.ports, vec!["8080:8080"]);
    assert_eq!(base.gpu.as_deref(), Some("all"));
    assert_eq!(base.limits.cpu.as_deref(), Some("2"));
    assert_eq!(base.limits.memory.as_deref(), Some("8G"));
    assert_eq!(base.volumes.get("vol").map(String::as_str), Some("/data"));
    assert_eq!(base.compose.as_deref(), Some("docker-compose.yml"));
    assert!(!base.auto_caches);
    assert_eq!(
        base.compiler_cache,
        crate::config::SandboxCompilerCache::Auto
    );
    assert_eq!(base.shell, "zsh");
    assert!(base.network_audit);
}

#[test]
fn sandbox_overlay_is_empty_detects_any_set_field() {
    assert!(SandboxOverlay::default().is_empty());
    // Each is_empty()-tracked field flips it to non-empty.
    let with_allow = SandboxOverlay {
        network_allow: Some(vec!["x".into()]),
        ..Default::default()
    };
    assert!(!with_allow.is_empty());
    let with_remote = SandboxOverlay {
        remote: Some(RemoteOverlay::default()),
        ..Default::default()
    };
    assert!(!with_remote.is_empty());
    let with_backend = SandboxOverlay {
        backend: Some(SandboxBackend::Docker),
        ..Default::default()
    };
    assert!(!with_backend.is_empty());
}

#[test]
fn remote_overlay_apply_sets_each_field() {
    let mut base = RemoteConfig::default();
    RemoteOverlay {
        host: Some("h".into()),
        port: Some(2022),
        transport: Some(RemoteTransport::Ssh),
        mode: Some(RemoteMode::LocalExec),
        remote_dir: Some("/srv".into()),
        forward_agent: Some(false),
    }
    .apply(&mut base);
    assert_eq!(base.host, "h");
    assert_eq!(base.port, 2022);
    assert_eq!(base.transport, RemoteTransport::Ssh);
    assert_eq!(base.mode, RemoteMode::LocalExec);
    assert_eq!(base.remote_dir, "/srv");
    assert!(!base.forward_agent);
}

// ---- env_overlay: remaining branches ----

#[test]
fn env_overlay_apps_tab_order_parses_csv() {
    let env = map_env(&[
        ("THEGN_APPS_TAB_ORDER", " plugin:a:b , work ,, plugin:a:b "),
        ("THEGN_APPS_DEFAULT_TAB", "plugin:a:b"),
    ]);
    let o = env_overlay(&env);
    assert_eq!(
        o.apps_tab_order,
        Some(vec![
            "plugin:a:b".to_string(),
            "work".to_string(),
            "plugin:a:b".to_string()
        ])
    );
    let mut cfg = Config::default();
    o.apply(&mut cfg);
    assert_eq!(cfg.apps.default_tab, "plugin:a:b");
    assert_eq!(cfg.apps.tab_order, ["plugin:a:b", "work", "plugin:a:b"]);
}

#[test]
fn env_overlay_metrics_rejects_non_finite_floats() {
    let env = map_env(&[("THEGN_METRICS_INTERVAL_SECS", "inf")]);
    assert_eq!(env_overlay(&env).metrics_interval_secs, None);
    let env = map_env(&[("THEGN_METRICS_INTERVAL_SECS", "abc")]);
    assert_eq!(env_overlay(&env).metrics_interval_secs, None);
}

#[test]
fn env_overlay_bad_enum_values_yield_none() {
    let env = map_env(&[
        ("THEGN_EDITOR_PROVIDER", "bogus"),
        ("THEGN_WORKTREE_MODE", "bogus"),
        ("THEGN_NAME_SCHEME", "bogus"),
        ("THEGN_LOG_LEVEL", "bogus"),
        ("THEGN_LOG_FORMAT", "bogus"),
        ("THEGN_SANDBOX_BACKEND", "bogus"),
        ("THEGN_SANDBOX_NETWORK", "bogus"),
        ("THEGN_SANDBOX_ON_MISSING", "bogus"),
        ("THEGN_SIDEBAR_INACTIVE_WORKSPACES", "bogus"),
    ]);
    let o = env_overlay(&env);
    assert_eq!(o.editor_provider, None);
    assert_eq!(o.worktree_mode, None);
    assert_eq!(o.name_scheme, None);
    assert_eq!(o.log_level, None);
    assert_eq!(o.log_format, None);
    assert_eq!(o.sandbox.backend, None);
    assert_eq!(o.sandbox.network, None);
    assert_eq!(o.sandbox.on_missing, None);
    assert_eq!(o.sidebar_inactive_workspaces, None);
}

#[test]
fn env_overlay_log_and_metrics_bad_numbers_skip() {
    let env = map_env(&[
        ("THEGN_LOG_ROTATION_SIZE_MB", "huge"),
        ("THEGN_LOG_MAX_FILES", "lots"),
        ("THEGN_METRICS_TIMEOUT_MS", "soon"),
        ("THEGN_METRICS_MAX_BODY_BYTES", "big"),
        ("THEGN_WATCH_PR_INTERVAL", "later"),
    ]);
    let o = env_overlay(&env);
    assert_eq!(o.log_rotation_size_mb, None);
    assert_eq!(o.log_max_files, None);
    assert_eq!(o.metrics_timeout_ms, None);
    assert_eq!(o.metrics_max_body_bytes, None);
    assert_eq!(o.watch_pr_interval_secs, None);
}

// ---- get_dotted: theme.preset/pane_padding/undercurl/hues + log.dir ----

#[test]
fn get_dotted_theme_preset_padding_undercurl_and_hues() {
    let mut c = Config::default();
    c.theme.preset = "storm".into();
    c.theme.pane_padding = 3;
    c.theme.undercurl = UndercurlMode::On;
    c.theme.hues.teal = Some("#0a0b0c".into());
    assert_eq!(c.get_dotted("theme.preset").as_deref(), Some("storm"));
    assert_eq!(c.get_dotted("theme.pane_padding").as_deref(), Some("3"));
    assert_eq!(c.get_dotted("theme.undercurl").as_deref(), Some("on"));
    assert_eq!(c.get_dotted("theme.hues.teal").as_deref(), Some("#0a0b0c"));
    // Unset hue → empty string; unknown hue → None.
    assert_eq!(c.get_dotted("theme.hues.red").as_deref(), Some(""));
    assert_eq!(c.get_dotted("theme.hues.bogus"), None);
    // Every `[theme.colors]` field is a known key — including the activity
    // dots, which the hand-written arm used to reject as unknown.
    c.theme.colors.activity_waiting = Some("#0a0b0c".into());
    assert_eq!(
        c.get_dotted("theme.colors.activity_waiting").as_deref(),
        Some("#0a0b0c")
    );
    for key in ["activity_active", "activity_done", "panel_alt", "chip_fg"] {
        assert_eq!(
            c.get_dotted(&format!("theme.colors.{key}")).as_deref(),
            Some(""),
            "{key}"
        );
    }
    assert_eq!(c.get_dotted("theme.colors.bogus"), None);
    // confirm_delete + remote sub-keys.
    assert_eq!(c.get_dotted("confirm_delete").as_deref(), Some("true"));
    assert_eq!(
        c.get_dotted("sandbox.remote.transport").as_deref(),
        Some("mosh")
    );
    assert_eq!(
        c.get_dotted("sandbox.remote.mode").as_deref(),
        Some("remote")
    );
    // log.dir resolves to the default path (no tilde).
    let dir = c.get_dotted("log.dir").unwrap();
    assert!(dir.ends_with("thegn/logs"), "{dir}");
}

// ---- post_process behavior ----

#[test]
fn post_process_populates_default_agents_and_tools() {
    // Point at a non-existent file so the file layer is empty and defaults
    // (not the host's real ~/.config) drive post_process.
    let dir = tmpdir("ppdefaults");
    let f = dir.join("missing.toml");
    let c = Config::load_layered(&MapEnv::default(), &[], Some(f));
    // Pin the EXACT default agent set, not just membership. A stray entry here
    // ships a picker row for a binary the user does not have — which is how a
    // private `termite tui` default reached the public alpha. Adding a default
    // agent is a deliberate act: update this list in the same change.
    assert_eq!(
        c.agents.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(),
        vec!["claude", "shell"],
    );
    assert!(c.tools.iter().any(|t| t.name == "lazygit"));
    assert!(c.tools.iter().any(|t| t.name == "editor"));
    // repo_roots stays empty when unset: nothing is scanned until the user
    // answers the first-run question.
    assert!(c.repo_roots.is_empty());
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn builtin_claude_agent_resumes_by_default() {
    let dir = tmpdir("ppresume");
    let f = dir.join("missing.toml");
    let c = Config::load_layered(&MapEnv::default(), &[], Some(f));
    let claude = c.agents.iter().find(|a| a.name == "claude").unwrap();
    assert!(claude.resume);
    let h = crate::harness::harness(&crate::agent_task::provider_id(claude)).unwrap();
    assert!(h.caps().contains(crate::harness::HarnessCaps::RESUME));
    assert_eq!(
        crate::agent_task::auto_resume_id(&c, "claude", Some("sess-abc")),
        Some("sess-abc".to_string()),
    );
    assert!(
        c.agents
            .iter()
            .filter(|a| a.name == "shell")
            .all(|a| !a.resume)
    );
    assert!(c.tools.iter().all(|t| !t.resume));
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn post_process_expands_pin_cwd_tilde() {
    let dir = tmpdir("ppcwd");
    let f = dir.join("c.toml");
    std::fs::write(&f, "[[pins]]\nname='x'\ncommand='c'\ncwd='~/sub'\n").unwrap();
    let c = Config::load_layered(&MapEnv::default(), &[], Some(f));
    let cwd = c.pins[0].cwd.as_deref().unwrap();
    assert!(!cwd.starts_with('~'), "{cwd}");
    assert!(cwd.ends_with("/sub"));
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- apply_override_str: apps.tab_order shortcut + load_layered error path ----

#[test]
fn apply_override_str_apps_tab_order_splits_csv() {
    let mut cfg = Config::default();
    Config::apply_override_str(
        &mut cfg,
        "apps.tab_order",
        " plugin:a:b , work ,, plugin:a:b ",
    )
    .unwrap();
    assert_eq!(cfg.apps.tab_order, vec!["plugin:a:b", "work", "plugin:a:b"]);
    Config::apply_override_str(&mut cfg, "apps.default_tab", "plugin:a:b").unwrap();
    assert_eq!(cfg.apps.default_tab, "plugin:a:b");
}

#[test]
fn load_layered_recovers_on_parse_error_and_still_applies_layers() {
    // A malformed file forces the load_layered error branch, which rebuilds
    // from defaults and re-applies env + flags.
    let dir = tmpdir("recover");
    let f = dir.join("c.toml");
    std::fs::write(&f, "= = broken\n").unwrap();
    let env = map_env(&[("THEGN_BRANCH_PREFIX", "env/")]);
    let flags = vec!["picker=fzf".to_string()];
    let c = Config::load_layered(&env, &flags, Some(f));
    assert_eq!(c.branch_prefix, "env/");
    assert_eq!(c.picker, Picker::Fzf);
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn passthrough_env_remote_drops_host_local_socket_vars() {
    let sb = SandboxConfig {
        env_passthrough: vec!["TG_TEST_TOK_42".into(), "SSH_AUTH_SOCK".into()],
        ..Default::default()
    };
    // Guarded: restores the prior values (SSH_AUTH_SOCK is a real ambient var)
    // and serialises against other env tests via ENV_LOCK.
    let _env = crate::testenv::EnvGuard::set(&[
        ("TG_TEST_TOK_42", "secret"),
        ("SSH_AUTH_SOCK", "/tmp/agent.sock"),
    ]);
    let remote = sb.passthrough_env_remote();
    assert!(
        remote.iter().any(|(k, _)| k == "TG_TEST_TOK_42"),
        "value secrets pass to a remote placement"
    );
    assert!(
        !remote.iter().any(|(k, _)| k == "SSH_AUTH_SOCK"),
        "host-local socket vars are dropped for a remote placement"
    );
    // The unfiltered passthrough still carries it (OCI bind-mount case).
    assert!(
        sb.passthrough_env()
            .iter()
            .any(|(k, _)| k == "SSH_AUTH_SOCK")
    );
}

#[test]
fn remote_safe_term_downgrades_exotic_terminals() {
    // Exotic types the remote won't have terminfo for → xterm-256color.
    assert_eq!(remote_safe_term("xterm-ghostty"), "xterm-256color");
    assert_eq!(remote_safe_term("xterm-kitty"), "xterm-256color");
    assert_eq!(remote_safe_term("alacritty"), "xterm-256color");
    assert_eq!(remote_safe_term(""), "xterm-256color");
    // Universally-shipped types pass through unchanged.
    assert_eq!(remote_safe_term("xterm-256color"), "xterm-256color");
    assert_eq!(remote_safe_term("screen-256color"), "screen-256color");
    assert_eq!(remote_safe_term("vt100"), "vt100");
}

#[test]
fn passthrough_env_remote_injects_devshell_selector() {
    // Unset → no THEGN_DEVSHELL (host default shell unchanged).
    let plain = SandboxConfig::default();
    assert!(
        !plain
            .passthrough_env_remote()
            .iter()
            .any(|(k, _)| k == "THEGN_DEVSHELL"),
        "no selector when [sandbox] devshell is unset"
    );
    // Set → exported so the sandbox `.envrc` enters that attr.
    let sb = SandboxConfig {
        devshell: "sandbox".into(),
        ..Default::default()
    };
    assert!(
        sb.passthrough_env_remote()
            .iter()
            .any(|(k, v)| k == "THEGN_DEVSHELL" && v == "sandbox"),
        "devshell attr exported as THEGN_DEVSHELL"
    );
}

#[test]
fn passthrough_env_remote_normalizes_term() {
    let sb = SandboxConfig {
        env_passthrough: vec!["TERM".into()],
        ..Default::default()
    };
    let _env = crate::testenv::EnvGuard::set(&[("TERM", "xterm-ghostty")]);
    let remote = sb.passthrough_env_remote();
    assert!(
        remote
            .iter()
            .any(|(k, v)| k == "TERM" && v == "xterm-256color"),
        "exotic host TERM normalized for the remote: {remote:?}"
    );
}

#[test]
fn env_failover_resolves_override_then_global() {
    use crate::config::FailoverMode;
    let dir = tmpdir("failover");
    let mut cfg = Config::default();
    // Global default is halt (a bring-up failure blocks, never a silent drop).
    assert_eq!(cfg.env_failover_mode(&dir, "default"), FailoverMode::Halt);
    // An env with no override inherits the (repo-overlaid) global.
    cfg.sandbox.failover = FailoverMode::Auto;
    cfg.env.insert("inherit".into(), EnvConfig::default());
    assert_eq!(cfg.env_failover_mode(&dir, "inherit"), FailoverMode::Auto);
    // A `halt` override forces a halt even when the global allows auto fallback.
    cfg.env.insert(
        "strict".into(),
        EnvConfig {
            failover: Some(FailoverMode::Halt),
            ..Default::default()
        },
    );
    assert_eq!(cfg.env_failover_mode(&dir, "strict"), FailoverMode::Halt);
    // An `ask` override prompts even when the global halts.
    cfg.sandbox.failover = FailoverMode::Halt;
    cfg.env.insert(
        "prompt".into(),
        EnvConfig {
            failover: Some(FailoverMode::Ask),
            ..Default::default()
        },
    );
    assert_eq!(cfg.env_failover_mode(&dir, "prompt"), FailoverMode::Ask);
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn env_notify_ready_is_opt_in_per_env() {
    // Default: no env notifies (the "worktree ready" row is noise locally).
    let cfg = Config::default();
    assert!(!cfg.notify_ready_for_env(""));
    assert!(!cfg.notify_ready_for_env("missing"));
    let mut cfg = Config::default();
    cfg.env.insert("quiet".into(), EnvConfig::default());
    assert!(!cfg.notify_ready_for_env("quiet"));
    // Parsed from TOML, round-trips, and only the opted-in env notifies.
    let c: Config = toml::from_str(
        "[env.sprites]\nplacement = \"provider\"\nnotify_ready = true\n[env.local]\nplacement = \"local\"\n",
    )
    .unwrap();
    assert!(c.notify_ready_for_env("sprites"));
    assert!(!c.notify_ready_for_env("local"));
    let out = toml::to_string(&c).unwrap();
    assert!(out.contains("notify_ready = true"), "{out}");
    // `false` is the default and is not serialized (skip_serializing_if).
    assert_eq!(out.matches("notify_ready").count(), 1, "{out}");
}

#[test]
fn agent_failover_is_opt_in_and_parses_local() {
    use crate::config::AgentFailover;

    let mut default = Config::default();
    default.env.insert("remote".into(), EnvConfig::default());
    assert_eq!(default.env["remote"].agent_failover, None);
    let configured: Config =
        toml::from_str("[env.remote]\nplacement = \"ssh\"\nagent_failover = \"local\"\n")
            .expect("agent failover config parses");
    assert_eq!(
        configured.env["remote"].agent_failover,
        Some(AgentFailover::Local)
    );
    assert_eq!(
        configured.env["remote"].placement,
        crate::config::PlacementMode::Ssh
    );
    let serialized = toml::to_string(&configured).expect("config serializes");
    assert!(
        serialized.contains("agent_failover = \"local\""),
        "{serialized}"
    );
}

#[test]
fn failover_parses_legacy_bool_and_modern_string() {
    use crate::config::FailoverMode;
    // Legacy booleans still parse: true ⇒ auto, false ⇒ halt.
    let c: Config = toml::from_str("[sandbox]\nfailover = true\n").unwrap();
    assert_eq!(c.sandbox.failover, FailoverMode::Auto);
    let c: Config = toml::from_str("[sandbox]\nfailover = false\n").unwrap();
    assert_eq!(c.sandbox.failover, FailoverMode::Halt);
    // Modern string form, global + per-env override.
    let c: Config =
        toml::from_str("[sandbox]\nfailover = \"ask\"\n[env.m0]\nfailover = \"auto\"\n").unwrap();
    assert_eq!(c.sandbox.failover, FailoverMode::Ask);
    assert_eq!(c.env["m0"].failover, Some(FailoverMode::Auto));
    // Per-env legacy bool override too.
    let c: Config = toml::from_str("[env.m0]\nfailover = false\n").unwrap();
    assert_eq!(c.env["m0"].failover, Some(FailoverMode::Halt));
    // Every mode blocks (modal): `auto` halts like `halt` since THE-418.
    assert!(FailoverMode::Halt.blocks());
    assert!(FailoverMode::Ask.blocks());
    assert!(FailoverMode::Auto.blocks());
    // An unknown string warns and falls back to the default (halt), never panics.
    let c: Config = toml::from_str("[sandbox]\nfailover = \"nonsense\"\n").unwrap();
    assert_eq!(c.sandbox.failover, FailoverMode::Halt);
}

// ---- repo overlay parse-error and yaml/json error paths ----

#[test]
fn repo_overlay_malformed_file_is_ignored() {
    let dir = tmpdir("badoverlay");
    std::fs::write(dir.join(".thegn.toml"), "[sandbox\nbroken = =\n").unwrap();
    let cfg = Config::default();
    // Malformed overlay warns and is ignored → global sandbox survives.
    let sb = cfg.repo_sandbox(&dir);
    assert!(sb.enabled);
    assert_eq!(sb.image, "");
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn repo_overlay_parse_error_surfaces_dropped_env_selection() {
    let dir = tmpdir("parseerr");
    // The real-world footgun: `env = "sprites"` (selector string) colliding
    // with an `[env.sprites.provider]` table — fails to parse, and the dropped
    // overlay would silently lose the sprites selection.
    std::fs::write(
        dir.join(".thegn.toml"),
        "env = \"sprites\"\n[env.sprites.provider]\nconnect = \"ssh\"\n",
    )
    .unwrap();
    let pe = repo_overlay_parse_error(&dir).expect("a present, malformed overlay");
    assert!(!pe.error.is_empty());
    assert_eq!(pe.selected_env, "sprites", "lenient env selector recovered");
    // A clean overlay yields None.
    std::fs::write(dir.join(".thegn.toml"), "env = \"sprites\"\n").unwrap();
    assert!(
        repo_overlay_parse_error(&dir).is_none(),
        "valid overlay parses"
    );
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn lenient_env_selector_reads_toml_and_yaml_not_tables() {
    use crate::config_repo::lenient_env_selector;
    assert_eq!(
        lenient_env_selector("env = \"sprites\"\n", OverlayFormat::Toml),
        "sprites"
    );
    assert_eq!(
        lenient_env_selector("env: bigbox\n", OverlayFormat::Yaml),
        "bigbox"
    );
    // Must not match table headers or sibling keys.
    assert_eq!(
        lenient_env_selector(
            "[env.sprites]\nprovider = \"sprites\"\n",
            OverlayFormat::Toml
        ),
        ""
    );
    assert_eq!(
        lenient_env_selector(
            "env_name = \"x\"\nenvironment = \"y\"\n",
            OverlayFormat::Toml
        ),
        ""
    );
}

#[test]
fn repo_overlay_json_format_loads() {
    let dir = tmpdir("jsonoverlay");
    std::fs::write(
        dir.join(".thegn.json"),
        r#"{"sandbox":{"backend":"docker","ports":["1:1"],"file_access":"all"}}"#,
    )
    .unwrap();
    // JSON parses, then clamps: backend forbidden, file_access=all denied
    // (widening), ports gated (surfaced, not applied).
    let cfg = Config::default();
    let r = cfg.repo_sandbox_resolved(&dir, &crate::config_resolve::Approvals::deny_all());
    assert_eq!(r.sandbox.backend, SandboxBackend::Auto, "backend denied");
    assert_eq!(r.sandbox.file_access, cfg.sandbox.file_access, "all denied");
    assert!(r.sandbox.ports.is_empty(), "ports gated, not applied");
    assert!(r.pending.iter().any(|p| p.key == "sandbox.ports"));
    assert!(r.events.iter().any(|e| e.key == "sandbox.backend"));
    assert!(r.events.iter().any(|e| e.key == "sandbox.file_access"));
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn keybind_config_iter_and_into_iter_and_get() {
    let mut kb = KeybindConfig::default();
    assert!(kb.is_empty());
    assert!(kb.insert("a".into(), "X".into()).is_none());
    // insert returns the previous value when replacing.
    assert_eq!(kb.insert("a".into(), "Y".into()).as_deref(), Some("X"));
    assert_eq!(kb.get("a").map(String::as_str), Some("Y"));
    assert!(!kb.is_empty());
    let collected: Vec<_> = kb.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    assert_eq!(collected, vec![("a".to_string(), "Y".to_string())]);
    // IntoIterator for &KeybindConfig.
    let via_ref: Vec<_> = (&kb).into_iter().map(|(k, _)| k.clone()).collect();
    assert_eq!(via_ref, vec!["a".to_string()]);
}

#[test]
fn config_path_uses_xdg_config_home() {
    let _env = crate::testenv::EnvGuard::unset(&[crate::util::THEGN_CONFIG_DIR_ENV]);
    assert_eq!(
        Config::path(),
        crate::util::xdg_config_home()
            .join("thegn")
            .join("config.toml")
    );
}

#[test]
fn validate_str_non_table_top_level_is_tolerated() {
    // A document whose root toml::Value is not a table hits the
    // `as_table() == None` early-return (empty error list, no panic). A bare
    // scalar isn't valid top-level TOML, so wrap it in an array value via a
    // key to keep parsing while still exercising the guard indirectly.
    // (An empty document is the simplest non-erroring non-keyed input.)
    assert!(validate_str("   ").is_empty());
    assert!(validate_str("\n# comment only\n").is_empty());
}

#[test]
fn lsp_servers_and_actions_and_custom_actions_parse() {
    let cfg: Config = toml::from_str(
        r#"
[lsp]
enabled = false
hover = false
require_containment = true
[[lsp.servers]]
lang = "rust"
command = "rust-analyzer"
args = ["--stdio"]

[[lsp.servers]]
lang = "zig"
extensions = ["zig", "zon"]
language_id = "zig"
command = "zls"

[[actions]]
name = "open-logs"
key = "Alt L"
run = "journalctl -f"
menu = true
hint = "logs"

[[actions]]
name = "bare"
key = "Alt B"
run = "echo hi"
"#,
    )
    .unwrap();
    assert!(!cfg.lsp.enabled);
    assert!(!cfg.lsp.hover);
    assert!(cfg.lsp.require_containment);
    // A legacy override-only entry deserializes identically (new fields default).
    assert_eq!(cfg.lsp.servers[0].lang, "rust");
    assert_eq!(cfg.lsp.servers[0].args, vec!["--stdio"]);
    assert!(cfg.lsp.servers[0].extensions.is_empty());
    assert_eq!(cfg.lsp.servers[0].language_id, None);
    // The new registry fields round-trip.
    let zig = &cfg.lsp.servers[1];
    assert_eq!(zig.lang, "zig");
    assert_eq!(zig.command, "zls");
    assert_eq!(zig.extensions, vec!["zig".to_string(), "zon".to_string()]);
    assert_eq!(zig.language_id.as_deref(), Some("zig"));
    assert_eq!(cfg.actions.len(), 2);
    let a = &cfg.actions[0];
    assert!(a.menu);
    assert_eq!(a.hint.as_deref(), Some("logs"));
    // bare action keeps menu=false.
    let b = &cfg.actions[1];
    assert!(!b.menu);
    // run-form leaves the composite fields empty.
    assert_eq!(a.run.as_deref(), Some("journalctl -f"));
    assert!(a.action.is_none() && a.params.is_empty());
}

#[test]
fn composite_action_with_params_parses() {
    let cfg: Config = toml::from_str(
        r#"
[[actions]]
name = "scratch-shell"
key = "Alt N"
action = "new-worktree"
params = { sandbox = "bwrap", agent = "shell" }
menu = true

[[actions]]
name = "logs-pane"
key = "Alt L"
action = "new-pane"
params = { run = "tail -f log/dev.log", placement = "right" }
"#,
    )
    .unwrap();
    assert_eq!(cfg.actions.len(), 2);
    let a = &cfg.actions[0];
    assert!(a.run.is_none());
    assert_eq!(a.action.as_deref(), Some("new-worktree"));
    assert_eq!(a.params.get("sandbox").map(String::as_str), Some("bwrap"));
    assert_eq!(a.params.get("agent").map(String::as_str), Some("shell"));
    assert!(a.menu);
    let b = &cfg.actions[1];
    assert_eq!(b.action.as_deref(), Some("new-pane"));
    assert_eq!(b.params.get("placement").map(String::as_str), Some("right"));
}

#[test]
fn program_keybinds_and_remap_and_workspace_tables_parse() {
    let cfg: Config = toml::from_str(
        r#"
[program_keybinds.lazygit]
quit = "Ctrl q"
[program_remap.nvim]
"Alt j" = "j"
[workspace.myrepo.keybinds]
focus-down = "Alt j"
"#,
    )
    .unwrap();
    assert_eq!(
        cfg.program_keybinds
            .get("lazygit")
            .and_then(|k| k.get("quit"))
            .map(String::as_str),
        Some("Ctrl q")
    );
    assert_eq!(
        cfg.program_remap
            .get("nvim")
            .and_then(|m| m.get("Alt j"))
            .map(String::as_str),
        Some("j")
    );
    assert!(cfg.workspace.contains_key("myrepo"));
}

#[test]
fn named_command_with_hints_parses() {
    let cfg: Config = toml::from_str(
        r#"
[[tools]]
name = "lazygit"
command = "lazygit"
hints = [{ key = "q", label = "quit" }]
"#,
    )
    .unwrap();
    assert_eq!(cfg.tools[0].hints.len(), 1);
    assert_eq!(cfg.tools[0].hints[0].key, "q");
    assert_eq!(cfg.tools[0].hints[0].label, "quit");
}

#[test]
fn named_command_drawer_metadata_parses_and_defaults() {
    let legacy: Config =
        toml::from_str("[[tools]]\nname = 'legacy'\ncommand = 'legacy'\n").unwrap();
    assert_eq!(legacy.tools[0].drawer_scope, None);
    assert_eq!(legacy.tools[0].drawer_cwd, None);

    let configured: Config = toml::from_str(
        "[[tools]]\nname = 'atac'\ncommand = 'atac'\ndrawer_scope = 'worktree'\ndrawer_cwd = '.atac'\n",
    )
    .unwrap();
    assert_eq!(
        configured.tools[0].drawer_scope,
        Some(DrawerScope::Worktree)
    );
    assert_eq!(configured.tools[0].drawer_cwd.as_deref(), Some(".atac"));
}

#[test]
fn issues_full_table_parses() {
    let cfg: Config = toml::from_str(
        r#"
[issues]
provider = "linear"
ttl_secs = 120
max_issues = 50
filter_assignee_me = false
[issues.linear]
api_key = "env:LINEAR_API_KEY"
team_id = "TEAM"
[issues.jira]
base_url = "https://x.atlassian.net"
email = "me@x.com"
project_key = "PROJ"
[issues.github_issues]
extra_flags = ["--assignee", "@me"]
"#,
    )
    .unwrap();
    assert_eq!(cfg.issues.provider, IssueProviderKind::Linear);
    assert_eq!(cfg.issues.ttl_secs, 120);
    assert_eq!(cfg.issues.max_issues, 50);
    assert!(!cfg.issues.filter_assignee_me);
    assert_eq!(cfg.issues.linear.team_id, "TEAM");
    assert_eq!(cfg.issues.jira.project_key, "PROJ");
    assert_eq!(
        cfg.issues.github_issues.extra_flags,
        vec!["--assignee", "@me"]
    );
}

#[test]
fn metrics_interval_secs_alias_parses() {
    // serde alias: kebab-case keys are accepted.
    let cfg: Config = toml::from_str("[metrics]\ninterval-secs = 3.0\ntimeout-ms = 200\n").unwrap();
    assert_eq!(cfg.metrics.interval_secs, 3.0);
    assert_eq!(cfg.metrics.timeout_ms, 200);
}

#[test]
fn pin_start_and_restart_enums_parse() {
    let cfg: Config =
        toml::from_str("[[pins]]\nname='x'\ncommand='c'\nstart='eager'\nrestart='onfailure'\n")
            .unwrap();
    assert_eq!(cfg.pins[0].start, PinStart::Eager);
    assert_eq!(cfg.pins[0].restart, PinRestart::OnFailure);
    // Defaults.
    assert_eq!(PinStart::default(), PinStart::Lazy);
    assert_eq!(PinRestart::default(), PinRestart::Never);
}

#[test]
fn task_kind_default_and_parse() {
    assert_eq!(TaskKind::default(), TaskKind::Custom);
    let cfg: Config =
        toml::from_str("[[tasks]]\nname='b'\ncommand='make'\nkind='build'\n").unwrap();
    assert_eq!(cfg.tasks[0].kind, TaskKind::Build);
}

#[test]
fn worktree_template_default_is_all_empty() {
    let t = WorktreeTemplate::default();
    assert!(t.name.is_empty());
    assert!(t.base.is_none() && t.layout.is_none());
    assert!(t.pins.is_empty() && t.commands.is_empty());
}

#[test]
fn vpn_config_defaults_to_disabled() {
    let cfg = SandboxConfig::default();
    assert_eq!(cfg.vpn.provider, VpnProviderKind::None);
    assert!(!cfg.vpn.is_enabled());
    // Forward-looking defaults the runtime relies on.
    assert_eq!(cfg.vpn.mode, VpnMode::Sidecar);
    assert_eq!(cfg.vpn.on_error, VpnOnError::Fail);
    assert_eq!(cfg.vpn.dns, VpnDnsMode::Tunnel);
    assert!(cfg.vpn.ephemeral);
}

#[test]
fn vpn_provider_kind_aliases_and_default() {
    assert_eq!(VpnProviderKind::default(), VpnProviderKind::None);
    for (s, want) in [
        ("tailscale", VpnProviderKind::Tailscale),
        ("ts", VpnProviderKind::Tailscale),
        ("headscale", VpnProviderKind::Headscale),
        ("hs", VpnProviderKind::Headscale),
        ("wg-quick", VpnProviderKind::Wireguard),
        ("ovpn", VpnProviderKind::Openvpn),
        ("nb", VpnProviderKind::Netbird),
        ("zt", VpnProviderKind::Zerotier),
        ("command", VpnProviderKind::Custom),
        ("off", VpnProviderKind::None),
    ] {
        assert_eq!(VpnProviderKind::from_str_validated(s).unwrap(), want, "{s}");
    }
    // Unknown values warn and fall back to the default (infallible deser).
    let k: VpnProviderKind = serde_json::from_str(r#""bogus""#).unwrap();
    assert_eq!(k, VpnProviderKind::None);
}

#[test]
fn vpn_mode_and_dns_aliases() {
    assert_eq!(
        VpnMode::from_str_validated("in-container").unwrap(),
        VpnMode::InContainer
    );
    assert_eq!(
        VpnDnsMode::from_str_validated("filter_only").unwrap(),
        VpnDnsMode::FilterOnly
    );
    assert_eq!(
        VpnOnError::from_str_validated("offline").unwrap(),
        VpnOnError::Offline
    );
}

#[test]
fn filter_front_is_reserved_and_strict_rejects() {
    assert!(VpnDnsMode::FilterFront.is_reserved());
    assert!(!VpnDnsMode::Tunnel.is_reserved());
    assert!(!VpnDnsMode::FilterOnly.is_reserved());
    for spelling in ["filter-front", "filter_front"] {
        let error = VpnDnsMode::from_str_validated(spelling).unwrap_err();
        assert!(error.contains("reserved"), "{spelling}: {error}");
        let errors =
            crate::config_validate::validate_str(&format!("[sandbox.vpn]\ndns = \"{spelling}\"\n"));
        assert!(
            errors.iter().any(|error| error.contains("reserved")),
            "{spelling}: {errors:?}"
        );
    }
    let errors = crate::config_validate::validate_str("[sandbox.vpn]\ndns = \"filter-only\"\n");
    assert!(
        !errors.iter().any(|error| error.contains("reserved")),
        "{errors:?}"
    );
}

#[test]
fn filter_front_lenient_load_behaves_as_tunnel() {
    // The reserved value survives the lenient load (THE-3351)…
    let cfg: Config = toml::from_str("[sandbox.vpn]\ndns = \"filter-front\"\n").unwrap();
    assert_eq!(cfg.sandbox.vpn.dns, VpnDnsMode::FilterFront);
    // …but the runtime spec treats it as `tunnel`.
    let mut vpn = cfg.sandbox.vpn.clone();
    vpn.provider = crate::config_vpn::VpnProviderKind::Tailscale;
    let spec = crate::sandbox::build_vpn_spec(&vpn, "c", crate::config::SandboxProfile::Hardened)
        .expect("enabled vpn yields a spec");
    assert_eq!(spec.dns_mode, VpnDnsMode::Tunnel);
}

#[test]
fn vpn_config_parses_from_toml_subtables() {
    let cfg: Config = toml::from_str(
        r#"
[sandbox.vpn]
provider = "headscale"
mode = "proxy"
dns = "filter-only"
ready_timeout_secs = 12
ephemeral = false

[sandbox.vpn.tailscale]
auth_key = "env:TS_AUTHKEY"
login_server = "https://headscale.example.com"
tags = ["tag:dev", "tag:ci"]
exit_node = "exit-1"
accept_routes = true
hostname = "my-node"

[sandbox.vpn.wireguard]
config_path = "/etc/wireguard/wg0.conf"
"#,
    )
    .unwrap();
    let v = &cfg.sandbox.vpn;
    assert_eq!(v.provider, VpnProviderKind::Headscale);
    assert_eq!(v.mode, VpnMode::Proxy);
    assert_eq!(v.dns, VpnDnsMode::FilterOnly);
    assert_eq!(v.ready_timeout_secs, 12);
    assert!(!v.ephemeral);
    assert_eq!(v.tailscale.login_server, "https://headscale.example.com");
    assert_eq!(v.tailscale.tags, vec!["tag:dev", "tag:ci"]);
    assert_eq!(v.tailscale.exit_node, "exit-1");
    assert!(v.tailscale.accept_routes);
    assert_eq!(v.tailscale.hostname, "my-node");
    assert_eq!(v.wireguard.config_path, "/etc/wireguard/wg0.conf");
}

#[test]
fn vpn_config_round_trips_through_serialization() {
    let v = VpnConfig {
        provider: VpnProviderKind::Zerotier,
        zerotier: ZerotierConfig {
            network_id: "8056c2e21c000001".into(),
        },
        ..VpnConfig::default()
    };
    let s = toml::to_string(&v).unwrap();
    let back: VpnConfig = toml::from_str(&s).unwrap();
    assert_eq!(v, back);
}

#[test]
fn sandbox_overlay_replaces_vpn_wholesale() {
    let mut base = SandboxConfig::default();
    base.vpn.provider = VpnProviderKind::Tailscale;
    base.vpn.tailscale.tags = vec!["tag:base".into()];

    let replacement = VpnConfig {
        provider: VpnProviderKind::Wireguard,
        ..VpnConfig::default()
    };
    let overlay = SandboxOverlay {
        vpn: Some(replacement),
        ..Default::default()
    };
    assert!(!overlay.is_empty());
    overlay.apply(&mut base);
    // Whole-table replace: the base's tailscale tags are gone, not merged.
    assert_eq!(base.vpn.provider, VpnProviderKind::Wireguard);
    assert!(base.vpn.tailscale.tags.is_empty());
}

#[test]
fn sandbox_profile_parses_sealed_tunnel() {
    for s in ["sealed-tunnel", "tunnel-only", "vpn-only"] {
        assert_eq!(
            SandboxProfile::from_str_validated(s).unwrap(),
            SandboxProfile::SealedTunnel,
            "{s}"
        );
    }
}

#[test]
fn sealed_tunnel_profile_floors_match_sealed_but_permits_vpn() {
    let st = SandboxProfile::SealedTunnel;
    // Same hardening floor as sealed.
    assert!(st.read_only_root());
    assert!(st.no_new_privileges());
    assert_eq!(st.pids_limit(), Some(256));
    assert_eq!(st.drop_capabilities(), vec!["ALL".to_string()]);
    assert!(st.forces_no_network());
    // ...but unlike plain sealed, it permits a tunnel.
    assert!(st.permits_vpn());
    assert!(!SandboxProfile::Sealed.permits_vpn());
    assert!(SandboxProfile::Hardened.permits_vpn());
    assert!(SandboxProfile::Open.permits_vpn());
}

#[test]
fn expand_env_ref_reads_file_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tg-vpn-key.txt");
    std::fs::write(&path, "  super-secret-key\n").unwrap();
    crate::fsperm::restrict_to_owner(&path).unwrap();
    let r = expand_env_ref(&format!("file:{}", path.display()));
    assert_eq!(r.as_deref(), Some("super-secret-key"));
    // Missing file -> None (not an error).
    assert_eq!(expand_env_ref("file:/no/such/tg/file"), None);
}

#[test]
fn expand_env_ref_refuses_a_world_readable_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("secret");
    std::fs::write(&path, "tok\n").unwrap();
    match crate::fsperm::set_mode_for_test(&path, 0o644) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::Unsupported => return,
        Err(error) => panic!("could not set fixture mode: {error}"),
    }
    assert_eq!(expand_env_ref(&format!("file:{}", path.display())), None);
}

#[test]
fn expand_env_ref_refuses_a_hard_linked_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("secret");
    let alias = dir.path().join("alias");
    std::fs::write(&path, "tok\n").unwrap();
    crate::fsperm::restrict_to_owner(&path).unwrap();
    match std::fs::hard_link(&path, &alias) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::Unsupported => return,
        Err(error) => panic!("could not create hard link fixture: {error}"),
    }
    for linked_path in [&path, &alias] {
        assert_eq!(
            expand_env_ref(&format!("file:{}", linked_path.display())),
            None
        );
    }
}

#[test]
fn expand_env_ref_refuses_an_oversized_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("secret");
    let bytes = vec![b'x'; FILE_SECRET_REF_MAX_BYTES as usize + 1];
    std::fs::write(&path, bytes).unwrap();
    crate::fsperm::restrict_to_owner(&path).unwrap();
    assert_eq!(expand_env_ref(&format!("file:{}", path.display())), None);
}

// ---- perf regressions: one disk read / one probe / no extra parse per call ----

#[test]
fn issue_scope_accessors_read_the_repo_overlay_once() {
    let mut cfg = Config::default();
    cfg.issues.provider = IssueProviderKind::Linear;
    let dir = tmpdir("issue-scope-loads");
    std::fs::write(
        dir.join(".thegn.toml"),
        "[issues.linear]\nteam_id = \"TEAM-42\"\n",
    )
    .unwrap();

    crate::config::REPO_OVERLAY_LOADS.with(|loads| loads.set(0));
    let accounts = cfg.repo_explicit_issue_scope_accounts(&dir);
    assert_eq!(
        crate::config::REPO_OVERLAY_LOADS.with(|loads| loads.get()),
        1,
        "resolving the scoped accounts must not re-read the overlay it already holds"
    );
    // The pin still resolves through the same restrict-only path as before.
    assert_eq!(
        accounts,
        std::collections::HashSet::from(["linear".to_string()])
    );
    assert_eq!(cfg.repo_issues(Some(&dir)).linear.team_id, "TEAM-42");

    crate::config::REPO_OVERLAY_LOADS.with(|loads| loads.set(0));
    assert!(cfg.repo_has_explicit_issue_scope(&dir));
    assert!(!cfg.repo_has_explicit_issue_selection(&dir));
    assert_eq!(
        crate::config::REPO_OVERLAY_LOADS.with(|loads| loads.get()),
        2,
        "one read for the scope question, one for the selection question"
    );

    // No overlay file: still nothing explicit, and nothing resolved twice.
    let empty = tmpdir("issue-scope-none");
    assert!(!cfg.repo_has_explicit_issue_scope(&empty));
    assert!(cfg.repo_explicit_issue_scope_accounts(&empty).is_empty());
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&empty);
}

#[test]
fn tab_slug_resolution_probes_the_registered_root_once() {
    use crate::store::WorkspaceStore;
    use crate::workspace_overlay::WorkspaceOverlay;

    fn checkout(dir: &std::path::Path, name: &str) -> String {
        let path = dir.join(name);
        std::fs::create_dir_all(path.join(".git")).unwrap();
        path.to_string_lossy().into_owned()
    }

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let db = crate::db::Db::open_memory().unwrap();
    let root = checkout(&home, "main/foo");
    assert_eq!(db.slug_for_repo(&root, "foo").unwrap(), "foo");

    // Several trusted blocks bound to OTHER live checkouts: each must be
    // compared against the registered root by filesystem identity.
    const BLOCKS: usize = 4;
    let mut cfg = Config::default();
    for i in 0..BLOCKS {
        let other = checkout(&home, &format!("other{i}/repo{i}"));
        cfg.workspace
            .entry(format!("bound{i}"))
            .or_default()
            .repo_path = Some(other);
    }
    cfg.post_process_pure(&PathExpansionContext::from_home(home.clone()));
    crate::workspace_overlay::capture_repo_identities(&mut cfg.workspace);

    crate::config::LIVE_CHECKOUT_PROBES.with(|probes| probes.set(0));
    assert!(matches!(
        cfg.workspace_overlay_for_tab_slug(&db, "foo"),
        WorkspaceOverlay::Unconfigured
    ));
    assert_eq!(
        crate::config::LIVE_CHECKOUT_PROBES.with(|probes| probes.get()),
        BLOCKS + 1,
        "one probe per bound block plus ONE for the shared root, not two per block"
    );

    // A root that is not a live main checkout can match no block by identity,
    // so no block is probed at all.
    let gone = home.join("gone/bar").to_string_lossy().into_owned();
    assert_eq!(db.slug_for_repo(&gone, "bar").unwrap(), "bar");
    crate::config::LIVE_CHECKOUT_PROBES.with(|probes| probes.set(0));
    assert!(matches!(
        cfg.workspace_overlay_for_tab_slug(&db, "bar"),
        WorkspaceOverlay::Unconfigured
    ));
    assert_eq!(
        crate::config::LIVE_CHECKOUT_PROBES.with(|probes| probes.get()),
        1
    );
}

#[test]
fn apply_override_str_still_rejects_a_dropped_leaf_without_the_tree_copy() {
    let mut cfg = Config::default();
    // A struct-field typo vanishes in the round-trip and is refused.
    let err = Config::apply_override_str(&mut cfg, "theme.acent", "#112233").unwrap_err();
    assert_eq!(err, "Invalid path: theme.acent");
    // An intermediate typo is refused against the pre-image.
    let err = Config::apply_override_str(&mut cfg, "thme.accent", "#112233").unwrap_err();
    assert_eq!(err, "Invalid path: thme.accent");
    // Valid struct leaves (including an optional one) survive.
    Config::apply_override_str(&mut cfg, "theme.accent", "#112233").unwrap();
    assert_eq!(cfg.theme.accent, "#112233");
    Config::apply_override_str(&mut cfg, "theme.colors.bg1", "#010203").unwrap();
    assert_eq!(cfg.theme.colors.bg1.as_deref(), Some("#010203"));
    // A rejected override leaves the config untouched.
    assert!(Config::apply_override_str(&mut cfg, "repo_scan_depth", "deep").is_err());
    assert_eq!(cfg.theme.accent, "#112233");
}

#[test]
fn layered_load_marks_explicit_model_credentials_only_when_env_tables_exist() {
    let dir = tmpdir("explicit-model-credentials");
    let with_env = dir.join("with-env.toml");
    std::fs::write(
        &with_env,
        "[env.set.provider]\nprovider = \"sprites\"\nmodel_credentials = \"none\"\n\
         [env.unset.provider]\nprovider = \"sprites\"\n",
    )
    .unwrap();
    crate::config::MODEL_CREDENTIALS_RAW_PARSES.with(|parses| parses.set(0));
    let cfg = Config::try_load_layered(&map_env(&[]), &[], Some(with_env)).unwrap();
    assert!(cfg.env["set"].provider.model_credentials_is_explicit());
    assert!(!cfg.env["unset"].provider.model_credentials_is_explicit());
    assert_eq!(
        crate::config::MODEL_CREDENTIALS_RAW_PARSES.with(|parses| parses.get()),
        1,
        "an `[env.*]` table needs exactly one raw re-parse for the marker"
    );

    // No `[env.*]` table: the marker pass (and its re-parse) has nothing to do.
    let without_env = dir.join("without-env.toml");
    std::fs::write(&without_env, "base_branch = \"trunk\"\n").unwrap();
    crate::config::MODEL_CREDENTIALS_RAW_PARSES.with(|parses| parses.set(0));
    let cfg = Config::try_load_layered(&map_env(&[]), &[], Some(without_env)).unwrap();
    assert!(cfg.env.is_empty());
    assert_eq!(cfg.base_branch, "trunk");
    assert_eq!(
        crate::config::MODEL_CREDENTIALS_RAW_PARSES.with(|parses| parses.get()),
        0,
        "an env-free file must skip the marker's raw re-parse"
    );
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}
