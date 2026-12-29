use super::*;

#[test]
fn mcp_terminal_search_is_opt_in_and_round_trips() {
    let defaults = Config::default();
    assert!(!defaults.mcp.terminal_search);

    let enabled: Config = toml::from_str("[mcp]\nterminal_search = true\n").unwrap();
    assert!(enabled.mcp.terminal_search);

    let encoded = toml::to_string(&enabled).unwrap();
    assert!(encoded.contains("terminal_search = true"));
}

#[test]
fn agent_backends_parse_in_order_without_changing_single_backend_defaults() {
    let legacy: Config = toml::from_str("[[agents]]\nname='legacy'\ncommand='claude'\n").unwrap();
    assert!(legacy.agents[0].backends.is_empty());

    let cfg: Config = toml::from_str(
        "[[agents]]\nname='coder'\ncommand='claude'\n\
         [[agents.backends]]\nname='pi'\nharness='pi'\nmodel='local/model'\n\
         [agents.backends.env]\nPI_CODING_AGENT_DIR='~/.pi'\n\
         [[agents.backends]]\nname='codex'\nharness='codex'\n",
    )
    .unwrap();
    assert_eq!(
        cfg.agents[0]
            .backends
            .iter()
            .map(|backend| backend.name.as_str())
            .collect::<Vec<_>>(),
        vec!["pi", "codex"]
    );
    assert_eq!(
        cfg.agents[0].backends[0].env["PI_CODING_AGENT_DIR"],
        "~/.pi"
    );
}

#[test]
fn backend_params_and_role_failover_default_and_round_trip() {
    let plain: Config = toml::from_str("[[agents]]\nname='legacy'\ncommand='claude'\n").unwrap();
    let role = &plain.agents[0];
    assert!(role.backends.is_empty());
    assert!(!role.failover.enabled);
    assert_eq!(role.failover.max_switches, 1);
    assert_eq!(role.failover.cooldown, AgentFailoverCooldown::ProviderReset);
    assert_eq!(role.failover.cooldown_secs, 300);
    assert_eq!(role.failover.recover, AgentFailoverRecover::AfterCooldown);
    assert!(!role.failover.carry_context);
    assert!(role.failover.signatures);
    assert_eq!(
        role.failover.triggers,
        vec![
            AgentFailoverTrigger::Quota,
            AgentFailoverTrigger::RateLimit,
            AgentFailoverTrigger::AuthExpired,
            AgentFailoverTrigger::ModelUnavailable,
        ]
    );

    let pi_legacy: Config = toml::from_str(
        "[[agents]]\nname='pi-role'\ncommand='pi'\n\
         [[agents.backends]]\nname='pi-defaults'\nharness='pi'\n",
    )
    .unwrap();
    let pi_backend = &pi_legacy.agents[0].backends[0];
    assert_eq!(pi_backend.headroom, BackendHeadroomPolicy::UnknownOk);
    assert!(!pi_backend.allow_metered);
    assert_eq!(pi_backend.cost_class, BackendCostClass::Subscription);
    assert_eq!(pi_backend.params.effort, None);
    assert_eq!(pi_backend.timeout_secs, None);

    let configured: Config = toml::from_str(
        "[[agents]]\nname='coder'\ncommand='codex'\n\
         [agents.failover]\nenabled=true\ntriggers=['quota','timeout']\n\
         max_switches=4\ncooldown='fixed'\ncooldown_secs=90\n\
         recover='manual'\ncarry_context=true\nsignatures=false\n\
         [[agents.backends]]\nname='codex'\nharness='codex'\n\
         headroom='ignore'\ntimeout_secs=600\ncost_class='metered'\nallow_metered=true\n\
         [agents.backends.params]\neffort='xhigh'\n",
    )
    .unwrap();
    let backend = &configured.agents[0].backends[0];
    assert_eq!(backend.params.effort, Some(AgentEffort::Xhigh));
    assert_eq!(backend.headroom, BackendHeadroomPolicy::Ignore);
    assert_eq!(backend.timeout_secs, Some(600));
    assert_eq!(backend.cost_class, BackendCostClass::Metered);
    assert!(backend.allow_metered);
    assert_eq!(
        configured.agents[0].failover.triggers,
        vec![AgentFailoverTrigger::Quota, AgentFailoverTrigger::Timeout]
    );
    let encoded = toml::to_string(&configured).unwrap();
    let round_trip: Config = toml::from_str(&encoded).unwrap();
    assert_eq!(toml::to_string(&round_trip).unwrap(), encoded);
}

#[test]
fn backend_and_failover_enum_typos_are_rejected_by_config_validation() {
    let errors = crate::config_validate::validate_str(
        "[[agents]]\nname='coder'\ncommand='codex'\n\
         [agents.failover]\ntriggers=['quota','expired']\n\
         [[agents.backends]]\nname='codex'\nharness='codex'\nheadroom='always'\n",
    );
    assert!(
        errors.iter().any(|error| error.contains("expired")),
        "{errors:?}"
    );
    assert!(
        errors.iter().any(|error| error.contains("always")),
        "{errors:?}"
    );
}

#[test]
fn failover_stage_trigger_override_replaces_role_triggers_and_timeout_is_opt_in() {
    use crate::config_pipeline::resolve_failover_triggers;

    let mut role = AgentFailoverConfig::default();
    role.triggers.push(AgentFailoverTrigger::Timeout);
    assert_eq!(
        resolve_failover_triggers(&role.triggers, None),
        role.triggers
    );
    assert!(resolve_failover_triggers(&role.triggers, Some(&[])).is_empty());
    assert_eq!(
        resolve_failover_triggers(&role.triggers, Some(&[AgentFailoverTrigger::Timeout])),
        vec![AgentFailoverTrigger::Timeout]
    );
    assert_eq!(
        resolve_failover_triggers(&role.triggers, Some(&[AgentFailoverTrigger::Quota])),
        vec![AgentFailoverTrigger::Quota]
    );

    let cfg: Config = toml::from_str(
        "[[pipeline.stages]]\nname='slow'\nagent='coder'\nprompt='work'\n\
         failover_triggers=['quota']\n",
    )
    .unwrap();
    let stage = cfg.pipeline.stages[0].clone();
    assert_eq!(
        stage.effective_failover_triggers(&role),
        vec![AgentFailoverTrigger::Quota]
    );

    let mut stage = crate::config_pipeline::PipelineStage::default();
    assert_eq!(stage.effective_failover_triggers(&role), role.triggers);
    stage.failover_triggers = Some(Vec::new());
    assert!(stage.effective_failover_triggers(&role).is_empty());
}

#[test]
fn forward_reverse_tunnel_caps_default_to_shipped_limits_and_parse() {
    let defaults = ForwardConfig::default();
    assert_eq!(defaults.reverse_max_connections, 256);
    assert_eq!(defaults.reverse_max_connections_total, 1024);

    let cfg: Config = toml::from_str(
        "[forward]\nreverse_max_connections = 17\nreverse_max_connections_total = 29\n",
    )
    .unwrap();
    assert_eq!(cfg.forward.reverse_max_connections, 17);
    assert_eq!(cfg.forward.reverse_max_connections_total, 29);
}

#[test]
fn forward_allow_external_bind_defaults_off_and_parses() {
    assert!(!ForwardConfig::default().allow_external_bind);

    let config: Config = toml::from_str("[forward]\nallow_external_bind = true\n").unwrap();
    assert!(config.forward.allow_external_bind);
}

#[test]
fn remote_passthrough_drops_configured_provider_homes_and_keeps_api_keys() {
    let _env = crate::testenv::EnvGuard::set(&[
        ("CODEX_HOME", "/home/example/.codex"),
        ("ANTHROPIC_API_KEY", "confidential-test-value"),
    ]);
    let sandbox = SandboxConfig {
        env_passthrough: vec!["CODEX_HOME".into(), "ANTHROPIC_API_KEY".into()],
        ..SandboxConfig::default()
    };

    assert_eq!(
        sandbox.passthrough_env_remote(),
        vec![("ANTHROPIC_API_KEY".into(), "confidential-test-value".into())]
    );
}

#[test]
fn forward_reverse_tunnel_deadlines_default_parse_and_zero_rules() {
    let defaults = ForwardConfig::default();
    assert_eq!(defaults.reverse_write_stall_secs, 60);
    assert_eq!(defaults.reverse_idle_secs, 7200);
    assert_eq!(defaults.reverse_lifetime_secs, 86400);
    assert_eq!(
        defaults.tunnel_deadlines(),
        TunnelDeadlineSecs {
            write_stall: 60,
            idle: Some(7200),
            lifetime: Some(86400),
        }
    );

    let cfg: Config = toml::from_str(
        "[forward]\nreverse_write_stall_secs = 5\nreverse_idle_secs = 0\nreverse_lifetime_secs = 9\n",
    )
    .unwrap();
    assert_eq!(
        cfg.forward.tunnel_deadlines(),
        TunnelDeadlineSecs {
            write_stall: 5,
            idle: None,
            lifetime: Some(9),
        }
    );

    let zero_stall: Config = toml::from_str("[forward]\nreverse_write_stall_secs = 0\n").unwrap();
    assert_eq!(zero_stall.forward.tunnel_deadlines().write_stall, 60);
}

#[test]
fn semantic_defaults_and_round_trip() {
    let s = SemanticConfig::default();
    assert!(s.worktree_index, "index on by default");
    assert_eq!(s.index_max_files, 5_000);
    assert_eq!(s.map_budget_lines, 200);
    assert_eq!(s.file_cap(), 5_000);
    assert_eq!(s.budget(), 200);

    // Round-trip through TOML under the real `[semantic]` key.
    let cfg: Config = toml::from_str(
        "[semantic]\nworktree_index = false\nindex_max_files = 42\nmap_budget_lines = 9\n",
    )
    .unwrap();
    assert!(!cfg.semantic.worktree_index);
    assert_eq!(cfg.semantic.index_max_files, 42);
    assert_eq!(cfg.semantic.map_budget_lines, 9);

    // Floors: a 0 in config never means "index/render nothing".
    let zeroed = SemanticConfig {
        worktree_index: true,
        index_max_files: 0,
        map_budget_lines: 0,
    };
    assert_eq!(zeroed.file_cap(), 1);
    assert_eq!(zeroed.budget(), 1);
}

#[test]
fn semantic_unknown_key_is_a_validation_error() {
    // The schema walk catches a typo'd `[semantic]` key with a nearest-key hint.
    let errs = crate::config_validate::validate_str("[semantic]\nworktree_indx = true\n");
    assert_eq!(errs.len(), 1, "{errs:?}");
    assert!(
        errs[0].starts_with("semantic.worktree_indx: unknown key"),
        "{errs:?}"
    );
}

#[test]
fn lifecycle_defaults_are_budget_safe() {
    let l = LifecycleConfig::default();
    assert!(
        l.enabled,
        "policy on by default (defaults only reduce cost)"
    );
    assert_eq!(l.max_warm, 2);
    assert_eq!(l.idle_ttl_secs, 300);
    assert_eq!(l.eager, EagerScope::ActiveWorktreePlusNew);
    assert!(l.keep_active_warm && l.keep_busy_warm && l.serve_cached_glyphs);
    assert_eq!(l.cost_ceiling_per_hour, 0.0, "no ceiling by default");
    assert_eq!(l.pool.size, 0, "pool disabled by default");
}

#[test]
fn nix_parallel_clamps_and_gates_on_zero() {
    let mut pc = EnvProviderConfig::default();
    assert_eq!(pc.nix_parallel(), None, "0 ⇒ leave nix defaults");
    assert!(pc.is_default(), "speedup fields default to inert");
    pc.nix_parallel_downloads = 100;
    assert_eq!(pc.nix_parallel(), Some(100));
    pc.nix_parallel_downloads = 9999;
    assert_eq!(pc.nix_parallel(), Some(256), "clamped to 256");
    assert!(!pc.is_default());
}

#[test]
fn eager_scope_and_nix_installer_parse() {
    assert_eq!(
        EagerScope::from_str_validated("focus"),
        Ok(EagerScope::ActiveWorktreePlusNew)
    );
    assert_eq!(
        EagerScope::from_str_validated("workspace"),
        Ok(EagerScope::ActiveWorkspace)
    );
    assert_eq!(EagerScope::from_str_validated("off"), Ok(EagerScope::Off));
    assert!(EagerScope::from_str_validated("bogus").is_err());
    assert_eq!(
        NixInstaller::from_str_validated("ds"),
        Ok(NixInstaller::Determinate)
    );
    assert_eq!(NixInstaller::default(), NixInstaller::Official);
}

#[test]
fn short_hash_is_stable_and_distinct() {
    // Stable across calls (the property the sandbox name lifecycle relies on).
    assert_eq!(util::short_hash("/a/b/c", 6), util::short_hash("/a/b/c", 6));
    assert_eq!(util::short_hash("/a/b/c", 6).len(), 6);
    assert_ne!(util::short_hash("/a/b/c", 6), util::short_hash("/a/b/d", 6));
    // base36 charset only.
    assert!(
        util::short_hash("/x/y/z", 6)
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
    );
}

#[test]
fn provider_exec_mode_parses_and_defaults_to_auto() {
    assert_eq!(ProviderExecMode::default(), ProviderExecMode::Auto);
    assert_eq!(
        ProviderExecMode::from_str_validated("api"),
        Ok(ProviderExecMode::Api)
    );
    assert_eq!(
        ProviderExecMode::from_str_validated("CLI"),
        Ok(ProviderExecMode::Cli)
    );
    assert_eq!(ProviderExecMode::Auto.as_str(), "auto");
    assert!(ProviderExecMode::from_str_validated("nope").is_err());
    // A fresh provider block is "default" (so it round-trips as absent) and
    // its exec mode is Auto.
    let pc = EnvProviderConfig::default();
    assert!(pc.is_default());
    assert_eq!(pc.exec, ProviderExecMode::Auto);
}

#[test]
fn app_tab_config_defaults_to_work_first_and_default() {
    let cfg = Config::default();
    assert_eq!(cfg.apps.default_tab, "work");
    assert_eq!(cfg.apps.tab_order, vec!["work"]);
    assert_eq!(AppsConfig::BUILTIN_TABS, ["work"]);
}

#[test]
fn log_config_from_env_applies_the_rotation_knobs() {
    // The compositor installs logging before it loads the config file, so this
    // env-only resolution is the ONLY thing standing between a trace-level
    // session and an unbounded disk ceiling. It used to be hardcoded defaults,
    // which made the documented knobs inert for the one sink that grows.
    let mut env = MapEnv::default();
    env.0
        .insert("THEGN_LOG_ROTATION_SIZE_MB".into(), "20".into());
    env.0.insert("THEGN_LOG_MAX_FILES".into(), "3".into());
    env.0.insert("THEGN_LOG_DIR".into(), "/tmp/tg-logs".into());
    let log = log_config_from_env(&env);
    assert_eq!(log.rotation_size_mb, 20);
    assert_eq!(log.max_files, 3);
    assert_eq!(log.dir, "/tmp/tg-logs");

    // No env ⇒ the documented defaults, unchanged.
    let bare = log_config_from_env(&MapEnv::default());
    assert_eq!(bare.rotation_size_mb, LogConfig::default().rotation_size_mb);
    assert_eq!(bare.max_files, LogConfig::default().max_files);
}

#[test]
fn app_tab_config_honors_file_env_and_cli_order() {
    let mut env = MapEnv::default();
    env.0.insert(
        "THEGN_APPS_TAB_ORDER".into(),
        "plugin:todoist:workspace,work".into(),
    );
    env.0.insert("THEGN_APPS_DEFAULT_TAB".into(), "work".into());
    let flags = vec!["apps.default_tab=plugin:todoist:workspace".to_string()];
    let cfg = Config::load_layered(&env, &flags, None);

    assert!(cfg.apps.validate().is_empty());
    assert_eq!(cfg.apps.default_tab, "plugin:todoist:workspace");
    assert_eq!(cfg.apps.tab_order, vec!["plugin:todoist:workspace", "work"]);
}

#[test]
fn disk_config_defaults_and_env_override() {
    let cfg = Config::default();
    assert!(cfg.disk.show_sizes);
    assert_eq!(cfg.disk.warn_threshold_gb, 100);
    assert_eq!(cfg.disk.scan_interval_secs, 45);
    assert!(cfg.disk.auto_clean_on_merge);
    assert!(!cfg.disk.clean_on_pr_closed);
    assert!(!cfg.disk.sccache);
    assert!(cfg.disk.sccache_dir.is_empty());
    assert!(cfg.disk.shared_target_dir.is_empty());

    let mut env = MapEnv::default();
    env.0.insert("THEGN_DISK_SCCACHE".into(), "true".into());
    env.0
        .insert("THEGN_DISK_WARN_THRESHOLD_GB".into(), "250".into());
    env.0
        .insert("THEGN_DISK_SHARED_TARGET_DIR".into(), "/tmp/shared".into());
    let cfg = Config::load_layered(&env, &[], None);
    assert!(cfg.disk.sccache);
    assert_eq!(cfg.disk.warn_threshold_gb, 250);
    assert_eq!(cfg.disk.shared_target_dir, "/tmp/shared");
}

#[test]
fn try_load_layered_handles_overrides_and_invalid_overrides() {
    let env = MapEnv::default();
    let cli_overrides = vec![
        "theme.accent=#abcdef".to_string(),
        "invalid.path=123".to_string(),
        "sandbox.enabled=false".to_string(),
        "sandbox.remote.host=user@box".to_string(),
    ];

    let cfg = Config::try_load_layered(&env, &cli_overrides, None).unwrap();
    assert_eq!(cfg.theme.accent, "#abcdef");
    assert!(!cfg.sandbox.enabled);
    assert_eq!(cfg.sandbox.remote.host, "user@box");
}

#[test]
fn layered_loaders_warn_for_set_override_without_equals() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.toml");
    std::fs::write(&file, "").unwrap();
    let opaque = "credential-without-assignment-123";
    let overrides = vec!["sandbox.enabled".to_string(), opaque.to_string()];
    let (result, warnings, _) = crate::config_diagnostics::capture_quiet(|| {
        Config::try_load_layered(&MapEnv::default(), &overrides, Some(file.clone()))
    });
    result.unwrap();
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("--set sandbox.enabled: expected key=value")),
        "missing '=' must be reported: {warnings:?}"
    );
    assert!(
        warnings.iter().all(|warning| !warning.contains(opaque)),
        "opaque malformed arguments must not appear in diagnostics: {warnings:?}"
    );

    // The parse-error fallback path applies overrides itself; it must report too.
    std::fs::write(&file, "[unterminated\n").unwrap();
    let (_, warnings, _) = crate::config_diagnostics::capture_quiet(|| {
        Config::load_layered(&MapEnv::default(), &overrides, Some(file.clone()))
    });
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("--set sandbox.enabled: expected key=value")),
        "fallback path must report missing '=': {warnings:?}"
    );
    assert!(
        warnings.iter().all(|warning| !warning.contains(opaque)),
        "fallback diagnostics must omit opaque malformed arguments: {warnings:?}"
    );
}

#[test]
fn override_str_parses_types_correctly_and_handles_bad_paths() {
    let mut cfg = Config::default();
    // Number
    assert!(Config::apply_override_str(&mut cfg, "repo_scan_depth", "99").is_ok());
    assert_eq!(cfg.repo_scan_depth, 99);
    // Bool
    assert!(Config::apply_override_str(&mut cfg, "sandbox.enabled", "false").is_ok());
    assert!(!cfg.sandbox.enabled);
    // String
    assert!(Config::apply_override_str(&mut cfg, "theme.accent", "#123456").is_ok());
    assert_eq!(cfg.theme.accent, "#123456");
    // Deep error: parent is not an object
    assert!(Config::apply_override_str(&mut cfg, "repo_scan_depth.invalid", "value").is_err());
    // Deep error: parent is missing/null
    assert!(Config::apply_override_str(&mut cfg, "does.not.exist", "value").is_err());
    // Type error: setting a number field to a string that doesn't parse to a number
    assert!(Config::apply_override_str(&mut cfg, "repo_scan_depth", "not_a_number").is_err());

    // Edge cases
    assert!(Config::apply_override_str(&mut cfg, "theme", "value").is_err());
    assert!(Config::apply_override_str(&mut cfg, "drawer.height", "\"30%\"").is_ok());

    // Null test
    assert!(Config::apply_override_str(&mut cfg, "sandbox.remote", "value").is_err());
}

#[test]
fn plugin_manifest_config_projection_parses() {
    let cfg: Config = toml::from_str(
        r#"
[[plugins]]
id = "todoist"
name = "Todoist"
version = "1.0.0"
api = "0.1.0"
command = ["todoist-plugin"]
capabilities = ["surface:statusbar"]

[[plugins.contributions]]
id = "todoist.count"
extension_point = "StatusBarSegment"
label = "Todoist"
surface = "todoist.status"
"#,
    )
    .unwrap();

    assert_eq!(cfg.plugins.len(), 1);
    assert_eq!(cfg.plugins[0].manifest.id.as_str(), "todoist");
    assert_eq!(cfg.plugins[0].command, ["todoist-plugin"]);
    assert_eq!(
        cfg.plugins[0].manifest.contributions[0].extension_point,
        crate::plugin_api::ExtensionPoint::StatusBarSegment
    );
}

#[test]
fn worktree_templates_parse_with_defaults() {
    let cfg: Config = toml::from_str(
        r#"
[[worktree_templates]]
name = "rust-feature"
base = "main"
branch_prefix = "feat/"
sandbox = "podman"
agent = "claude"
pins = ["logs", "test-watch"]
commands = ["nvim", "", "cargo watch -x test"]

[[worktree_templates]]
name = "minimal"
"#,
    )
    .unwrap();
    assert_eq!(cfg.worktree_templates.len(), 2);
    let t = &cfg.worktree_templates[0];
    assert_eq!(t.name, "rust-feature");
    assert_eq!(t.base.as_deref(), Some("main"));
    assert_eq!(t.branch_prefix.as_deref(), Some("feat/"));
    assert_eq!(t.sandbox.as_deref(), Some("podman"));
    assert_eq!(t.agent.as_deref(), Some("claude"));
    assert_eq!(t.pins, vec!["logs", "test-watch"]);
    assert_eq!(t.commands.len(), 3);
    // A bare template defaults every optional field.
    let m = &cfg.worktree_templates[1];
    assert_eq!(m.name, "minimal");
    assert!(m.base.is_none() && m.agent.is_none() && m.layout.is_none());
    assert!(m.pins.is_empty() && m.commands.is_empty());
    // Default config has no templates.
    assert!(Config::default().worktree_templates.is_empty());
}

#[test]
fn default_folder_config_and_env_precedence() {
    assert_eq!(Config::default().default_folder, None);
    let parsed: Config = toml::from_str("default_folder = 'From file'\n").unwrap();
    assert_eq!(parsed.default_folder.as_deref(), Some("From file"));

    let dir = tmpdir("default-folder-precedence");
    let file = dir.join("config.toml");
    std::fs::write(&file, "default_folder = 'From file'\n").unwrap();
    let env = map_env(&[("THEGN_DEFAULT_FOLDER", "From env")]);
    let cfg = Config::load_layered(&env, &[], Some(file));
    assert_eq!(cfg.default_folder.as_deref(), Some("From env"));
    let cli = Config::load_layered(
        &env,
        &["default_folder='From CLI'".into()],
        Some(dir.join("config.toml")),
    );
    assert_eq!(cli.default_folder.as_deref(), Some("From CLI"));
    assert_eq!(
        Config::default().get_dotted("default_folder").as_deref(),
        Some("")
    );
    let _ = std::fs::remove_dir_all(dir); // best-effort: test tmp cleanup
}

#[test]
fn default_folder_env_blank_means_unset_like_every_env_key() {
    // Env layer semantics: a blank value is "unset" for every THEGN_* key, so
    // it falls through to the file/default rather than reaching validation.
    let env = map_env(&[("THEGN_DEFAULT_FOLDER", "  ")]);
    let mut cfg = Config {
        default_folder: Some("From file".into()),
        ..Config::default()
    };
    env_overlay(&env).apply(&mut cfg);
    assert_eq!(cfg.default_folder.as_deref(), Some("From file"));
}

#[test]
fn strict_validation_rejects_empty_default_folder_but_allows_none() {
    assert!(crate::config_validate::validate_str("").is_empty());
    for value in ["\"\"", "\"  \""] {
        let errors = crate::config_validate::validate_str(&format!("default_folder = {value}\n"));
        assert!(
            errors.iter().any(|error| error.contains("default_folder")),
            "{value}: {errors:?}"
        );
    }
    assert!(crate::config_validate::validate_str("default_folder = \" Agents \"\n").is_empty());
}

#[test]
fn monitor_defaults() {
    let m = MonitorConfig::default();
    assert_eq!(m.system, "btm");
    assert_eq!(m.gpu, "nvtop");
    // The shipped ladder reaches 24h and its default window is one of its own
    // rungs — a default between two rungs would snap on the first `[`/`]`.
    let ladder = crate::series_window::WindowLadder::parse(&m.window_ladder);
    assert!(ladder.contains(crate::series_window::Window::from_secs(86_400)));
    assert!(!ladder.contains(crate::series_window::Window::EVERYTHING));
    let default = crate::series_window::Window::parse(&m.default_window)
        .expect("the shipped default_window must parse");
    assert!(
        ladder.contains(default),
        "default_window {} is off the shipped ladder",
        m.default_window
    );
}

#[test]
fn an_unparseable_ladder_entry_does_not_fail_config_load() {
    // A typo in one rung must cost that rung, not the whole list, and never the
    // launch.
    let ladder = crate::series_window::WindowLadder::parse(&[
        "30s".to_string(),
        "17 fortnights".to_string(),
        "12h".to_string(),
    ]);
    assert_eq!(ladder.windows().len(), 2);
    assert!(ladder.contains(crate::series_window::Window::from_secs(43_200)));
}

#[test]
fn stats_defaults() {
    let s = StatsConfig::default();
    assert_eq!(s.refresh_secs, 2.0);
    // Nerd Font glyphs by default; overridable to plain text. All must be
    // single-width PUA glyphs (U+E000–U+F8FF) so the icon sits flush with
    // its value — plane-15 MDI glyphs (U+F0000+) double-advance and leave a
    // gap. See StatsConfig::default.
    for (name, icon) in [
        ("cpu", &s.cpu_icon),
        ("mem", &s.mem_icon),
        ("net", &s.net_icon),
        ("gpu", &s.gpu_icon),
        ("temp", &s.temp_icon),
        ("swap", &s.swap_icon),
        ("freq", &s.freq_icon),
        ("load", &s.load_icon),
        ("uptime", &s.uptime_icon),
        ("disk", &s.disk_icon),
        ("battery", &s.battery_icon),
        ("battery_charging", &s.battery_charging_icon),
    ] {
        let cp = icon.chars().next().unwrap() as u32;
        assert!(
            (0xE000..=0xF8FF).contains(&cp),
            "{name} icon U+{cp:04X} must be single-width PUA (U+E000–U+F8FF)"
        );
    }
    assert_eq!(s.cpu_icon, "\u{f4bc}");
    assert_eq!(s.mem_icon, "\u{efc5}");
    assert_eq!(s.net_icon, "\u{f1eb}"); // nf-fa-wifi
    assert_eq!(s.gpu_icon, "\u{f2db}"); // nf-fa-microchip
    assert_eq!(s.battery_icon, "\u{f240}"); // nf-fa-battery_full
    // nf-fa-bolt — lightning bolt shown while charging.
    assert_eq!(s.battery_charging_icon, "\u{f0e7}");
    assert_eq!(s.battery_warn, 25);
    assert_eq!(s.refresh_rates, vec![1.0, 2.0, 5.0, 10.0]);
}

#[test]
fn effective_alerts_inherits_the_widget_thresholds_when_unset() {
    use crate::resource_alert::AlertMetric as M;
    let cfg = Config::default();
    let a = cfg.stats.effective_alerts();
    // `[stats.alerts] disk_free`/`battery` default to zero, so the resolved set
    // must pick up the widget-coloring keys — one source of truth, so the alert
    // and the bar color can never disagree.
    assert_eq!(
        a.rule(M::DiskFree).warn,
        f32::from(cfg.stats.disk_free_warn)
    );
    assert_eq!(
        a.rule(M::DiskFree).critical,
        f32::from(cfg.stats.disk_free_critical)
    );
    assert_eq!(a.rule(M::Battery).warn, f32::from(cfg.stats.battery_warn));
    // The metrics with their own defaults are passed through untouched.
    assert_eq!(a.rule(M::Cpu).warn, 90.0);
    assert_eq!(a.rule(M::Temp).critical, 95.0);
    // Off-by-default metrics stay off.
    assert_eq!(a.rule(M::Gpu).warn, 0.0);
    // Load is ON by default, per core: it is the only metric that models
    // oversubscription, and it was the one disabled when a box at 3.25x per core
    // stalled with cpu% and swap% both under their thresholds.
    assert_eq!(a.rule(M::Load).warn, 1.5);
    assert_eq!(a.rule(M::Load).critical, 3.0);
}

#[test]
fn effective_alerts_lets_an_explicit_rule_win_over_inheritance() {
    use crate::resource_alert::{AlertMetric as M, AlertRule};
    let mut cfg = Config::default();
    cfg.stats.disk_free_warn = 15;
    cfg.stats.alerts.disk_free = AlertRule {
        warn: 40.0,
        critical: 20.0,
    };
    let a = cfg.stats.effective_alerts();
    assert_eq!(a.rule(M::DiskFree).warn, 40.0);
    assert_eq!(a.rule(M::DiskFree).critical, 20.0);
    // Timing and flags carry through verbatim.
    cfg.stats.alerts.notify = true;
    cfg.stats.alerts.sustain_secs = 3;
    let a = cfg.stats.effective_alerts();
    assert!(a.notify && a.enabled);
    assert_eq!(a.sustain_secs, 3);
}

#[test]
fn stats_alerts_parses_from_a_nested_table() {
    // The `[stats.alerts]` sub-table must round-trip through the real TOML
    // loader, including the inline `{ warn, critical }` rule form.
    let cfg: Config = toml::from_str(
        r#"
        [stats]
        refresh_secs = 3.0
        [stats.alerts]
        notify = true
        sustain_secs = 30
        cpu = { warn = 70, critical = 88 }
        "#,
    )
    .expect("parses");
    assert_eq!(cfg.stats.refresh_secs, 3.0);
    assert!(cfg.stats.alerts.notify);
    assert_eq!(cfg.stats.alerts.sustain_secs, 30);
    assert_eq!(cfg.stats.alerts.cpu.warn, 70.0);
    assert_eq!(cfg.stats.alerts.cpu.critical, 88.0);
    // Unmentioned keys keep their defaults rather than zeroing out.
    assert_eq!(cfg.stats.alerts.mem.warn, 85.0);
    assert!(cfg.stats.alerts.enabled);
    // An absent [stats.alerts] is simply the default.
    let bare: Config = toml::from_str("[stats]\nrefresh_secs = 1.0\n").expect("parses");
    assert_eq!(
        bare.stats.alerts,
        crate::config::StatsAlertsConfig::default()
    );
}

#[test]
fn monitor_command_maps_kinds() {
    let cfg = Config::default();
    assert_eq!(cfg.monitor_command("cpu"), Some("btm"));
    assert_eq!(cfg.monitor_command("mem"), Some("btm"));
    assert_eq!(cfg.monitor_command("gpu"), Some("nvtop"));
    assert_eq!(cfg.monitor_command("disk"), None);
    assert_eq!(cfg.monitor_command(""), None);
}

#[test]
fn monitor_command_honors_overrides() {
    let cfg = Config {
        monitor: MonitorConfig {
            system: "htop".into(),
            gpu: "nvitop".into(),
            ..Default::default()
        },
        ..Config::default()
    };
    assert_eq!(cfg.monitor_command("cpu"), Some("htop"));
    assert_eq!(cfg.monitor_command("gpu"), Some("nvitop"));
}

#[test]
fn missing_monitor_table_uses_defaults() {
    // A config.toml without a [monitor] table parses with serde defaults.
    let cfg: Config = toml::from_str("base_branch = \"main\"").unwrap();
    assert_eq!(cfg.monitor.system, "btm");
    assert_eq!(cfg.monitor.gpu, "nvtop");
}

#[test]
fn clipboard_defaults_are_on_with_a_10mib_cap() {
    let c = ClipboardConfig::default();
    assert_eq!(c.copy_pane, CopyPaneMode::Screen);
    assert!(
        c.image_paste,
        "image paste on by default (explicit-action only)"
    );
    assert_eq!(c.max_image_bytes, 10 * 1024 * 1024);
    assert_eq!(c.remote_dir, "~/.cache/thegn/paste");
    assert_eq!(c.keep_hours, 24);
    assert!(
        !c.persist_registers,
        "copied text stays out of the DB by default"
    );
    assert!(!c.allow_pane_writes, "pane clipboard writes are opt-in");
    assert!(c.copy_on_select, "a mouse selection copies by default");
    assert!(c.word_separators.contains(' '));
}

#[test]
fn parses_clipboard_table() {
    let cfg: Config = toml::from_str(
        "[clipboard]\nimage_paste = false\nmax_image_bytes = 2048\nremote_dir = \"/srv/drop\"\nkeep_hours = 6\nallow_pane_writes = true\n",
    )
    .unwrap();
    assert!(!cfg.clipboard.image_paste);
    assert_eq!(cfg.clipboard.max_image_bytes, 2048);
    assert_eq!(cfg.clipboard.remote_dir, "/srv/drop");
    assert_eq!(cfg.clipboard.keep_hours, 6);
    assert!(cfg.clipboard.allow_pane_writes);
    let scrollback: Config = toml::from_str("[clipboard]\ncopy_pane = \"scrollback\"\n").unwrap();
    assert_eq!(scrollback.clipboard.copy_pane, CopyPaneMode::Scrollback);
    let mouse: Config =
        toml::from_str("[clipboard]\ncopy_on_select = false\nword_separators = \" /\"\n").unwrap();
    assert!(!mouse.clipboard.copy_on_select);
    assert_eq!(mouse.clipboard.word_separators, " /");
    let on: Config = toml::from_str("[clipboard]\npersist_registers = true\n").unwrap();
    assert!(on.clipboard.persist_registers);
}

#[test]
fn partial_clipboard_table_keeps_serde_defaults() {
    let cfg: Config = toml::from_str("[clipboard]\nkeep_hours = 48\n").unwrap();
    assert!(cfg.clipboard.image_paste, "unset ⇒ default on");
    assert_eq!(cfg.clipboard.max_image_bytes, 10 * 1024 * 1024);
    assert_eq!(cfg.clipboard.keep_hours, 48);
}

#[test]
fn clipboard_post_process_clamps_zero_values() {
    let mut cfg: Config =
        toml::from_str("[clipboard]\nmax_image_bytes = 0\nkeep_hours = 0\nremote_dir = \"  \"\n")
            .unwrap();
    cfg.post_process();
    // 0 cap would refuse every paste → restored to the default.
    assert_eq!(cfg.clipboard.max_image_bytes, 10 * 1024 * 1024);
    // 0 keep_hours would sweep the just-written file → clamped up to 1.
    assert_eq!(cfg.clipboard.keep_hours, 1);
    // Blank remote_dir → restored to the default.
    assert_eq!(cfg.clipboard.remote_dir, "~/.cache/thegn/paste");
}

#[test]
fn parses_monitor_table() {
    let cfg: Config = toml::from_str("[monitor]\nsystem = \"htop\"\ngpu = \"nvtop\"\n").unwrap();
    assert_eq!(cfg.monitor.system, "htop");
    assert_eq!(cfg.monitor.gpu, "nvtop");
}

#[test]
fn partial_monitor_table_keeps_serde_defaults() {
    // Only one key set — the other falls back to its default.
    let cfg: Config = toml::from_str("[monitor]\ngpu = \"nvitop\"\n").unwrap();
    assert_eq!(cfg.monitor.system, "btm");
    assert_eq!(cfg.monitor.gpu, "nvitop");
}

#[test]
fn parse_hex_rgb_accepts_3_and_6_digit_and_rejects_junk() {
    assert_eq!(parse_hex_rgb("#76eede").as_deref(), Some("118;238;222"));
    assert_eq!(parse_hex_rgb("#fff").as_deref(), Some("255;255;255"));
    assert_eq!(parse_hex_rgb("#000").as_deref(), Some("0;0;0"));
    assert_eq!(parse_hex_rgb("76eede"), None); // requires a leading '#'
    assert_eq!(parse_hex_rgb("#12g456"), None);
    assert_eq!(parse_hex_rgb("#1234"), None);
    assert_eq!(parse_hex_rgb(""), None);
}

#[test]
fn accent_helpers_fall_back_to_teal_on_bad_hex() {
    let good = Config {
        theme: ThemeConfig {
            accent: "#FFffFF".into(),
            ..ThemeConfig::default()
        },
        ..Config::default()
    };
    assert_eq!(good.accent_rgb(), "255;255;255");
    assert_eq!(good.accent_hex(), "#ffffff"); // normalized to lowercase
    let bad = Config {
        theme: ThemeConfig {
            accent: "not-a-color".into(),
            ..ThemeConfig::default()
        },
        ..Config::default()
    };
    assert_eq!(bad.accent_hex(), "#6ee7d8");
    assert_eq!(bad.accent_rgb(), crate::theme::HUE_TEAL);
}

#[test]
fn palette_defaults_match_builtins() {
    let p = Config::default().palette();
    assert_eq!(p, crate::theme::Palette::default());
    assert_eq!(p.focus, crate::theme::HUE_TEAL);
    assert_eq!(p.border, crate::theme::P_GHOST);
    assert_eq!(p.accent, crate::theme::HUE_TEAL);
}

#[test]
fn legacy_presets_come_back_fully_extended() {
    let cfg = Config::default();
    for name in crate::theme::PRESETS {
        let p = cfg.palette_with_preset(name);
        assert!(!p.ghost2.is_empty(), "{name}: ghost2");
        assert!(!p.shadow_bg.is_empty(), "{name}: shadow_bg");
        assert!(!p.hues.orange.is_empty(), "{name}: hues");
        assert!(p.heat.iter().all(|h| !h.is_empty()), "{name}: heat");
    }
}

#[test]
fn activity_dot_colors_resolve_and_honor_overrides() {
    let cfg = Config::default();
    for name in crate::theme::PRESETS {
        let p = cfg.palette_with_preset(name);
        // Default: active borrows the text tone, blocked-on-you borrows red, and
        // merely-finished borrows amber — so a finished turn doesn't shout as
        // loudly as an agent stuck on a question.
        assert_eq!(p.activity_active, p.text, "{name}: activity_active");
        assert_eq!(p.activity_waiting, p.hues.red, "{name}: activity_waiting");
        assert_eq!(p.activity_done, p.hues.amber, "{name}: activity_done");
        assert_ne!(
            p.activity_waiting, p.activity_done,
            "{name}: blocked and finished must be visually distinct"
        );
    }
    // Explicit `[theme.colors]` overrides win over the derived defaults.
    let mut cfg = Config::default();
    cfg.theme.colors.activity_active = Some("#010203".into());
    cfg.theme.colors.activity_waiting = Some("#0a0b0c".into());
    cfg.theme.colors.activity_done = Some("#141516".into());
    let p = cfg.palette();
    assert_eq!(p.activity_active, "1;2;3");
    assert_eq!(p.activity_waiting, "10;11;12");
    assert_eq!(p.activity_done, "20;21;22");
}

#[test]
fn derived_tokens_follow_overridden_bases_and_hue_overrides_apply() {
    let mut cfg = Config::default();
    cfg.theme.preset = "storm".into();
    cfg.theme.colors.ghost = Some("#808080".into());
    cfg.theme.hues.red = Some("#ff0000".into());
    let p = cfg.palette();
    // ghost2 derives from the *overridden* ghost, not storm's.
    assert_eq!(
        p.ghost2,
        crate::theme::blend_over("128;128;128", &p.bg0, 0.62)
    );
    assert_eq!(p.hues.red, "255;0;0");
    // Explicit extension override beats derivation.
    cfg.theme.colors.ghost2 = Some("#010203".into());
    assert_eq!(cfg.palette().ghost2, "1;2;3");
}

#[test]
fn old_default_accent_still_reads_as_uncustomized() {
    // A config that pinned the pre-prism default accent keeps preset
    // accents when cycling (treated as "not customized").
    let mut cfg = Config::default();
    cfg.theme.accent = "#76eede".into();
    cfg.theme.focus_border = "#9bd1ff".into();
    let p = cfg.palette_with_preset("ember");
    assert_eq!(p.accent, "255;122;89"); // ember's own accent survives
    assert_eq!(p.focus, "255;176;102"); // ember's own focus survives
}

#[test]
fn palette_applies_overrides_and_skips_bad_hex() {
    let mut cfg = Config::default();
    cfg.theme.focus_border = "#102030".into();
    cfg.theme.colors.bg0 = Some("#000000".into());
    cfg.theme.colors.border = Some("#fff".into()); // short form
    cfg.theme.colors.text = Some("nope".into()); // invalid -> default
    let p = cfg.palette();
    assert_eq!(p.focus, "16;32;48");
    assert_eq!(p.bg0, "0;0;0");
    assert_eq!(p.border, "255;255;255");
    assert_eq!(p.text, crate::theme::P_TEXT);
}

#[test]
fn theme_keys_via_get_set_and_env() {
    let mut cfg = Config::default();
    assert!(Config::apply_override_str(&mut cfg, "theme.focus_border", "#abcdef").is_ok());
    assert!(Config::apply_override_str(&mut cfg, "theme.colors.bg1", "#111111").is_ok());
    assert_eq!(cfg.get_dotted("theme.focus_border").unwrap(), "#abcdef");
    assert_eq!(cfg.get_dotted("theme.colors.bg1").unwrap(), "#111111");
    assert_eq!(cfg.get_dotted("theme.colors.bg0").unwrap(), "");
    assert_eq!(cfg.get_dotted("theme.colors.bogus"), None);

    let env = map_env(&[
        ("THEGN_THEME_FOCUS_BORDER", "#010203"),
        ("THEGN_THEME_BORDER", "#040506"),
    ]);
    let mut base = Config::default();
    env_overlay(&env).apply(&mut base);
    assert_eq!(base.theme.focus_border, "#010203");
    assert_eq!(base.theme.colors.border.as_deref(), Some("#040506"));
}

fn tmpdir(tag: &str) -> std::path::PathBuf {
    // Atomically create a fresh private (0700), randomly named directory so a
    // shared temp dir cannot pre-create a predictable path or symlink fixture.
    let prefix = format!("tg-cfg-{tag}-");
    tempfile::Builder::new()
        .prefix(&prefix)
        .tempdir()
        .unwrap()
        .keep()
}

#[test]
fn tmpdir_same_tag_creates_distinct_dirs() {
    let first = tmpdir("same-tag");
    let sentinel = first.join("sentinel");
    std::fs::write(&sentinel, "keep").unwrap();
    let second = tmpdir("same-tag");
    assert_ne!(first, second);
    assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "keep");
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&first);
    let _ = std::fs::remove_dir_all(&second);
}

fn map_env(pairs: &[(&str, &str)]) -> MapEnv {
    MapEnv(
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    )
}

#[test]
fn sandbox_profile_defaults_and_env_overlay() {
    // Safe-by-default: the worktree shell uses the standard profile.
    let c = SandboxConfig::default();
    assert_eq!(c.profile, SandboxProfile::Hardened);

    let o = env_overlay(&map_env(&[("THEGN_SANDBOX_PROFILE", "open")]));
    assert_eq!(o.sandbox.profile, Some(SandboxProfile::Open));

    // Overlay precedence: a present key overrides the global default.
    let mut base = SandboxConfig::default();
    o.sandbox.apply(&mut base);
    assert_eq!(base.profile, SandboxProfile::Open);
}

#[test]
fn sidebar_inactive_workspaces_env_overlay_applies_to_config() {
    let overlay = env_overlay(&map_env(&[("THEGN_SIDEBAR_INACTIVE_WORKSPACES", "main")]));
    assert_eq!(
        overlay.sidebar_inactive_workspaces,
        Some(crate::config::InactiveWorkspaces::Main)
    );
    let mut config = Config::default();
    overlay.apply(&mut config);
    assert_eq!(
        config.sidebar.inactive_workspaces,
        crate::config::InactiveWorkspaces::Main
    );
}

#[test]
fn sandbox_profile_standard_is_canonical_and_old_names_alias() {
    assert_eq!(SandboxProfile::Hardened.as_str(), "standard");
    assert_eq!(SandboxProfile::default().to_string(), "standard");
    for name in ["standard", "hardened", "guarded"] {
        assert_eq!(
            SandboxProfile::from_str_validated(name),
            Ok(SandboxProfile::Hardened)
        );
    }

    let overlay = env_overlay(&map_env(&[("THEGN_SANDBOX_PROFILE", "hardened")]));
    assert_eq!(overlay.sandbox.profile, Some(SandboxProfile::Hardened));

    let config: Config = toml::from_str("[sandbox]\nprofile = \"hardened\"\n").unwrap();
    assert_eq!(config.sandbox.profile, SandboxProfile::Hardened);
}

#[test]
fn merge_gate_deadlines_default_and_accept_config_and_env_overlays() {
    let defaults = MergeQueueConfig::default();
    assert_eq!(
        defaults.gate_setup_timeout_secs, 1800,
        "setup has a finite 30 minute deadline by default"
    );
    assert_eq!(defaults.gate_timeout_secs, 3600, "one hour gate deadline");

    let mut base = MergeQueueConfig {
        gate_timeout_secs: 45,
        ..MergeQueueConfig::default()
    };
    MergeQueueOverlay {
        gate_setup_timeout_secs: Some(12),
        gate_timeout_secs: Some(0),
        ..MergeQueueOverlay::default()
    }
    .apply(&mut base);
    assert_eq!(base.gate_setup_timeout_secs, 12);
    assert_eq!(base.gate_timeout_secs, 0);

    let env = map_env(&[
        ("THEGN_MERGE_QUEUE_GATE_SETUP_TIMEOUT_SECS", "17"),
        ("THEGN_MERGE_QUEUE_GATE_TIMEOUT_SECS", "0"),
    ]);
    let overlay = env_overlay(&env);
    let mut config = Config::default();
    overlay.apply(&mut config);
    assert_eq!(config.merge_queue.gate_setup_timeout_secs, 17);
    assert_eq!(config.merge_queue.gate_timeout_secs, 0);
    assert!(
        validate_str("[merge_queue]\ngate_setup_timeout_secs = 30\ngate_timeout_secs = 0\n")
            .is_empty()
    );
    assert!(!validate_str("[merge_queue]\ngate_timeout_secs = -1\n").is_empty());
}

#[test]
fn merge_queue_diagnosis_caps_default_parse_and_overlay() {
    let defaults = MergeQueueConfig::default();
    assert_eq!(defaults.diagnosis_max_gates, 8);
    assert_eq!(defaults.diagnosis_timeout_secs, 3600);

    let parsed: Config =
        toml::from_str("[merge_queue]\ndiagnosis_max_gates = 5\ndiagnosis_timeout_secs = 90\n")
            .unwrap();
    assert_eq!(parsed.merge_queue.diagnosis_max_gates, 5);
    assert_eq!(parsed.merge_queue.diagnosis_timeout_secs, 90);

    let mut base = MergeQueueConfig::default();
    MergeQueueOverlay {
        diagnosis_max_gates: Some(0),
        diagnosis_timeout_secs: Some(0),
        ..MergeQueueOverlay::default()
    }
    .apply(&mut base);
    assert_eq!(base.diagnosis_max_gates, 0);
    assert_eq!(base.diagnosis_timeout_secs, 0);
    assert!(MergeQueueOverlay::default().is_empty());
    assert!(
        !MergeQueueOverlay {
            diagnosis_timeout_secs: Some(1),
            ..MergeQueueOverlay::default()
        }
        .is_empty()
    );
}

#[test]
fn sandbox_compiler_cache_is_off_by_default_and_env_authoritative() {
    assert_eq!(
        SandboxConfig::default().compiler_cache,
        crate::config::SandboxCompilerCache::Off
    );
    let o = env_overlay(&map_env(&[("THEGN_SANDBOX_COMPILER_CACHE", "auto")]));
    assert_eq!(
        o.sandbox.compiler_cache,
        Some(crate::config::SandboxCompilerCache::Auto)
    );
    assert!(
        crate::config_validate::validate_str("[sandbox]\ncompiler_cache = \"auto\"\n").is_empty()
    );
    assert!(
        !crate::config_validate::validate_str("[sandbox]\ncompiler_cache = \"always\"\n")
            .is_empty()
    );

    let dir = std::env::temp_dir().join(format!(
        "thegn-compiler-cache-config-test-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(&path, "[sandbox]\ncompiler_cache = \"off\"\n").unwrap();
    let first = Config::load_layered(&MapEnv::default(), &[], Some(path.clone()));
    assert_eq!(
        first.sandbox.compiler_cache,
        crate::config::SandboxCompilerCache::Off
    );
    std::fs::write(&path, "[sandbox]\ncompiler_cache = \"auto\"\n").unwrap();
    let reloaded = Config::load_layered(&MapEnv::default(), &[], Some(path));
    assert_eq!(
        reloaded.sandbox.compiler_cache,
        crate::config::SandboxCompilerCache::Auto
    );
    let _ = std::fs::remove_dir_all(&dir); // best-effort: test scratch cleanup
}

#[test]
fn devcontainer_mode_round_trips_and_repo_can_only_opt_out() {
    let cfg: Config = toml::from_str("[sandbox]\ndevcontainer = \"off\"\n").unwrap();
    assert_eq!(cfg.sandbox.devcontainer, DevcontainerMode::Off);
    assert_eq!(
        DevcontainerMode::from_str_validated("auto").unwrap(),
        DevcontainerMode::Auto
    );

    let base = SandboxConfig::default();
    let granted = crate::config_resolve::classify_repo_overlay(
        SandboxOverlay {
            devcontainer: Some(DevcontainerMode::Off),
            ..Default::default()
        },
        &base,
        &crate::config_resolve::Approvals::deny_all(),
    );
    assert_eq!(granted.sanctioned.devcontainer, Some(DevcontainerMode::Off));
}

// The same overlay expressed in each format must produce identical results,
// and only the present keys override the global defaults.
#[test]
fn repo_overlay_all_three_formats_agree() {
    let cfg = Config::default();
    let cases = [
        (
            "toml",
            ".thegn.toml",
            "[sandbox]\nimage = \"img:1\"\ninit_script = \"echo hi\"\n[sandbox.remote]\nhost = \"user@box\"\n",
        ),
        (
            "yaml",
            ".thegn.yaml",
            "sandbox:\n  image: img:1\n  init_script: echo hi\n  remote:\n    host: user@box\n",
        ),
        (
            "json",
            ".thegn.json",
            "{\"sandbox\":{\"image\":\"img:1\",\"init_script\":\"echo hi\",\"remote\":{\"host\":\"user@box\"}}}",
        ),
    ];
    for (tag, file, body) in cases {
        let dir = tmpdir(tag);
        std::fs::write(dir.join(file), body).unwrap();
        // All three formats must parse to the *same clamped* result: image +
        // init_script are TOFU-gated (surfaced as pending, not applied) and
        // remote is forbidden (denied). Format agreement is the point.
        let r = cfg.repo_sandbox_resolved(&dir, &crate::config_resolve::Approvals::deny_all());
        assert_eq!(r.sandbox.image, "", "{tag}: image gated, keeps default");
        assert_eq!(r.sandbox.init_script, "", "{tag}: init_script gated");
        assert_eq!(r.sandbox.remote.host, "", "{tag}: remote host denied");
        assert!(
            r.pending.iter().any(|p| p.key == "sandbox.image"),
            "{tag}: image request surfaced"
        );
        assert!(
            r.pending.iter().any(|p| p.key == "sandbox.init_script"),
            "{tag}: init_script request surfaced"
        );
        assert!(
            r.events.iter().any(|e| e.key == "sandbox.remote"),
            "{tag}: remote denial surfaced"
        );
        assert!(r.sandbox.enabled, "{tag}: enabled keeps default");
        assert_eq!(r.sandbox.backend, SandboxBackend::Auto);
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn no_repo_file_yields_global() {
    let cfg = Config::default();
    let dir = tmpdir("none");
    let sb = cfg.repo_sandbox(&dir);
    assert_eq!(sb.image, ""); // global default (host-toolchain)
    assert!(!sb.remote.is_remote());
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn workspace_sandbox_mounts_extend_global() {
    let dir = tmpdir("ws-binds");
    // Same base slug repo_sandbox derives (slugify(repo_name); no DB).
    let base = util::slugify(&crate::repo::repo_name(&dir));
    let slug = if base.is_empty() {
        "repo".to_string()
    } else {
        base
    };
    let mut cfg = Config::default();
    cfg.sandbox.mounts = vec!["/srv/global".into()];
    cfg.workspace.insert(
        slug,
        WorkspaceConfig {
            repo_path: Some(dir.to_string_lossy().into_owned()),
            sandbox_mounts: vec!["~/datasets:ro".into()],
            ..Default::default()
        },
    );
    let sb = cfg.repo_sandbox(&dir);
    // Global mount survives, workspace mount is appended and tilde-expanded.
    assert!(sb.mounts.iter().any(|m| m == "/srv/global"));
    assert!(
        sb.mounts
            .iter()
            .any(|m| m.ends_with("/datasets:ro") && !m.starts_with('~')),
        "workspace mount appended + tilde-expanded: {:?}",
        sb.mounts
    );
    // A workspace with no entry for this slug adds nothing.
    let mut other = Config::default();
    other.workspace.insert(
        "some-other-repo".into(),
        WorkspaceConfig {
            sandbox_mounts: vec!["/should/not/appear".into()],
            ..Default::default()
        },
    );
    let sb2 = other.repo_sandbox(&dir);
    assert!(!sb2.mounts.iter().any(|m| m == "/should/not/appear"));
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn drawer_defaults() {
    let d = DrawerConfig::default();
    assert_eq!(d.command, "");
    assert_eq!(d.config_home, ""); // empty = private default
    assert_eq!(d.height, "35%");
    assert_eq!(d.width, "full");
    assert!(!d.image_previews);
    assert!(d.git_status);
    assert!(d.contain);
    assert_eq!(d.memory_max, "2G");
    assert_eq!(d.memory_swap_max, "512M");
    assert_eq!(d.cpu_quota, "200%");
    assert_eq!(d.pool_limit, 1);
    assert!(d.prewarm);
}

#[test]
fn config_without_drawer_section_uses_defaults() {
    let cfg: Config = toml::from_str("base_branch = \"main\"").unwrap();
    assert_eq!(cfg.drawer.height, "35%");
    assert_eq!(cfg.drawer.width, "full");
    assert_eq!(cfg.drawer.command, "");
    assert!(!cfg.drawer.image_previews);
    assert!(cfg.drawer.contain);
    assert_eq!(cfg.drawer.memory_max, "2G");
    assert_eq!(cfg.drawer.memory_swap_max, "512M");
    assert_eq!(cfg.drawer.cpu_quota, "200%");
    assert_eq!(cfg.drawer.pool_limit, 1);
    assert!(cfg.drawer.prewarm);
}

#[test]
fn drawer_section_overrides_parse() {
    let cfg: Config = toml::from_str(
            "[drawer]\ncommand = \"ranger\"\nconfig_home = \"system\"\nheight = \"50%\"\nwidth = \"center\"\nimage_previews = true\ncontain = false\nmemory_max = \"4G\"\nmemory_swap_max = \"0\"\ncpu_quota = \"50%\"\npool_limit = 0\nprewarm = false\n",
        )
        .unwrap();
    assert_eq!(cfg.drawer.command, "ranger");
    assert_eq!(cfg.drawer.config_home, "system");
    assert_eq!(cfg.drawer.height, "50%");
    assert_eq!(cfg.drawer.width, "center");
    assert!(cfg.drawer.image_previews);
    assert!(!cfg.drawer.contain);
    assert_eq!(cfg.drawer.memory_max, "4G");
    assert_eq!(cfg.drawer.memory_swap_max, "0");
    assert_eq!(cfg.drawer.cpu_quota, "50%");
    assert_eq!(cfg.drawer.pool_limit, 0);
    assert!(!cfg.drawer.prewarm);
}

#[test]
fn drawer_partial_section_keeps_other_defaults() {
    // Only height set; the rest fall back to defaults via #[serde(default)].
    let cfg: Config = toml::from_str("[drawer]\nheight = \"20%\"\n").unwrap();
    assert_eq!(cfg.drawer.height, "20%");
    assert_eq!(cfg.drawer.width, "full");
    assert_eq!(cfg.drawer.command, "");
    assert!(!cfg.drawer.image_previews);
    assert!(cfg.drawer.contain);
    assert_eq!(cfg.drawer.pool_limit, 1);
    assert!(cfg.drawer.prewarm);
}

#[test]
fn git_section_and_custom_commands_parse() {
    let cfg: Config = toml::from_str(
        r#"
[git]
override_gpg = true

[[git_commands]]
key = "p"
context = "branches"
command = "git push {{.SelectedBranch.Name | quote}}"
output = "terminal"
timeout_secs = 900
description = "push selected branch"
prompts = [{ type = "input", title = "Remote", key = "Remote" }]

[[git_commands]]
key = "n"
command = "git notes add {{.SelectedCommit.Sha}}"
"#,
    )
    .unwrap();
    assert!(cfg.git.override_gpg);
    assert_eq!(cfg.git_commands.len(), 2);
    let c = &cfg.git_commands[0];
    assert_eq!(c.key, "p");
    assert_eq!(c.context, "branches");
    assert_eq!(c.output, GitCmdOutput::Terminal);
    assert_eq!(c.timeout_secs, 900);
    assert_eq!(c.description.as_deref(), Some("push selected branch"));
    assert_eq!(c.prompts.len(), 1);
    assert_eq!(c.prompts[0].key, "Remote");
    assert_eq!(c.prompts[0].kind, "input");
    assert_eq!(c.prompts[0].title.as_deref(), Some("Remote"));
    // Defaults: context global, popup output, no prompts.
    let c = &cfg.git_commands[1];
    assert_eq!(c.context, "global");
    assert_eq!(c.output, GitCmdOutput::Popup);
    assert_eq!(c.timeout_secs, crate::custom_cmd::DEFAULT_TIMEOUT_SECS);
    assert!(c.prompts.is_empty());

    // Absent section → defaults.
    let cfg: Config = toml::from_str("").unwrap();
    assert!(!cfg.git.override_gpg);
    assert!(cfg.git_commands.is_empty());
}

#[test]
fn git_auto_fetch_defaults_on_and_is_overridable() {
    // Defaults: polling on, 5-minute cadence, 1-minute per-repo floor — and
    // NOTIFICATIONS OFF. The ambient `↓N` badge is the whole default surface;
    // an inbox entry per upstream commit is opt-in.
    let cfg = GitConfig::default();
    assert!(cfg.auto_fetch);
    assert_eq!(cfg.auto_fetch_interval_secs, 300);
    assert_eq!(cfg.auto_fetch_min_interval_secs, 60);
    assert!(!cfg.auto_fetch_notify);

    // Every knob is independently settable — notably `auto_fetch_interval_secs
    // = 0`, which keeps the startup / on-switch polls but drops the cadence.
    let cfg: Config = toml::from_str(
        r#"
[git]
auto_fetch = true
auto_fetch_interval_secs = 0
auto_fetch_min_interval_secs = 5
auto_fetch_notify = true
"#,
    )
    .unwrap();
    assert!(cfg.git.auto_fetch);
    assert_eq!(cfg.git.auto_fetch_interval_secs, 0);
    assert_eq!(cfg.git.auto_fetch_min_interval_secs, 5);
    assert!(cfg.git.auto_fetch_notify);

    // Opting out entirely leaves the other knobs at their defaults (nothing
    // reads them once `auto_fetch` is false).
    let cfg: Config = toml::from_str("[git]\nauto_fetch = false\n").unwrap();
    assert!(!cfg.git.auto_fetch);
    assert_eq!(cfg.git.auto_fetch_interval_secs, 300);
}

#[test]
fn panel_sections_parse_and_default_empty() {
    let cfg: Config =
        toml::from_str("[panel]\nsections = [\"pr\", \"changes\", \"telemetry\"]\n").unwrap();
    assert_eq!(cfg.panel.sections, vec!["pr", "changes", "telemetry"]);
    // Absent table → empty list (the host shows every section).
    let cfg: Config = toml::from_str("").unwrap();
    assert!(cfg.panel.sections.is_empty());
}

#[test]
fn plain_terminal_panel_defaults_hidden_and_parses_modes() {
    assert_eq!(
        PanelConfig::default().plain_terminal,
        PlainTerminalPanel::Hidden
    );
    let cfg: Config = toml::from_str("").unwrap();
    assert_eq!(cfg.panel.plain_terminal, PlainTerminalPanel::Hidden);
    let cfg: Config = toml::from_str("[panel]\nplain_terminal = \"collapsed\"\n").unwrap();
    assert_eq!(cfg.panel.plain_terminal, PlainTerminalPanel::Collapsed);
    let cfg: Config = toml::from_str("[panel]\nplain_terminal = \"shown\"\n").unwrap();
    assert_eq!(cfg.panel.plain_terminal, PlainTerminalPanel::Shown);
}

#[test]
fn panel_layout_hints_defaults_true_and_parses() {
    assert!(PanelConfig::default().layout_hints);
    let cfg: Config = toml::from_str("").unwrap();
    assert!(cfg.panel.layout_hints);
    let cfg: Config = toml::from_str("[panel]\nlayout_hints = false\n").unwrap();
    assert!(!cfg.panel.layout_hints);
}

#[test]
fn panel_context_hints_defaults_true_and_parses() {
    assert!(PanelConfig::default().context_hints);
    let cfg: Config = toml::from_str("").unwrap();
    assert!(cfg.panel.context_hints);
    let cfg: Config = toml::from_str("[panel]\ncontext_hints = false\n").unwrap();
    assert!(!cfg.panel.context_hints);
}

#[test]
fn panel_collapse_on_escape_defaults_true_and_parses() {
    // Default (both the Rust `Default` and the absent-table serde path).
    assert!(PanelConfig::default().collapse_on_escape);
    let cfg: Config = toml::from_str("").unwrap();
    assert!(cfg.panel.collapse_on_escape);
    // Explicit opt-out.
    let cfg: Config = toml::from_str("[panel]\ncollapse_on_escape = false\n").unwrap();
    assert!(!cfg.panel.collapse_on_escape);
}

#[test]
fn update_check_defaults_on_and_parses() {
    assert_eq!(UpdateConfig::default().check, None);
    assert!(UpdateConfig::default().check_enabled(false));
    assert!(!UpdateConfig::default().check_enabled(true));
    let forced: Config = toml::from_str("[update]\ncheck = true\n").unwrap();
    assert!(forced.update.check_enabled(true));
    let defaults: Config = toml::from_str("").unwrap();
    assert!(defaults.update.check_enabled(false));
    let disabled: Config = toml::from_str("[update]\ncheck = false\n").unwrap();
    assert!(!disabled.update.check_enabled(false));
    assert!(!disabled.update.check_enabled(true));
}

#[test]
fn config_parses_mode_specific_keybinds() {
    let cfg: Config = toml::from_str(
            "[keybinds]\nnew-worktree = \"Alt w\"\n[keybinds.vim_normal]\nfocus-down = \"j\"\n[keybinds.emacs]\nquit = \"Ctrl x Ctrl c\"\n",
        )
        .unwrap();
    assert_eq!(
        cfg.keybinds.get("new-worktree").map(String::as_str),
        Some("Alt w")
    );
    assert_eq!(
        cfg.keybinds
            .vim_normal
            .get("focus-down")
            .map(String::as_str),
        Some("j")
    );
    assert_eq!(
        cfg.keybinds.emacs.get("quit").map(String::as_str),
        Some("Ctrl x Ctrl c")
    );
}

#[test]
fn keybind_config_serializes_nested_mode_tables() {
    let mut cfg = Config::default();
    cfg.keybinds.insert("new-worktree".into(), "Ctrl w".into());
    cfg.keybinds
        .vim_normal
        .insert("focus-down".into(), "j".into());
    let s = toml::to_string_pretty(&cfg).unwrap();
    assert!(s.contains("[keybinds]"));
    assert!(s.contains("new-worktree = \"Ctrl w\""));
    assert!(s.contains("[keybinds.vim_normal]"));
    assert!(s.contains("focus-down = \"j\""));
}

#[test]
fn config_parses_profiles_and_active_profile() {
    let cfg: Config = toml::from_str(
            "profile = \"vim\"\n[profiles.vim]\ndefault_mode = \"vim-normal\"\n[profiles.vim.keybinds]\nfocus-down = \"j\"\n",
        )
        .unwrap();
    let p = cfg.active_profile().expect("active profile resolves");
    assert_eq!(p.default_mode, "vim-normal");
    assert_eq!(p.keybinds.get("focus-down").map(String::as_str), Some("j"));
}

#[test]
fn unknown_profile_has_no_active_profile() {
    let cfg: Config = toml::from_str("profile = \"nope\"\n").unwrap();
    assert!(cfg.active_profile().is_none());
}

#[test]
fn effective_keybinds_layers_profile_then_global() {
    let cfg: Config = toml::from_str(
            "profile = \"vim\"\n[keybinds]\nfocus-down = \"Ctrl j\"\n[profiles.vim.keybinds]\nfocus-down = \"j\"\n",
        )
        .unwrap();
    let layers = cfg.effective_keybinds(None, None);
    // profile layer first (lowest precedence), then global.
    assert_eq!(layers.len(), 2);
    assert_eq!(layers[0].get("focus-down").map(String::as_str), Some("j"));
    assert_eq!(
        layers[1].get("focus-down").map(String::as_str),
        Some("Ctrl j")
    );
}

#[test]
fn effective_keybinds_adds_central_workspace_layer_for_slug() {
    let cfg: Config = toml::from_str(
            "[keybinds]\nfocus-down = \"Ctrl j\"\n[workspace.myrepo.keybinds]\nfocus-down = \"Alt j\"\n",
        )
        .unwrap();
    let none = cfg.effective_keybinds(None, None);
    assert_eq!(none.len(), 1); // global only
    let with = cfg.effective_keybinds(None, Some("myrepo"));
    assert_eq!(with.len(), 2);
    assert_eq!(with[1].get("focus-down").map(String::as_str), Some("Alt j"));
}

// G2: Profile sandbox overlay applied by repo_sandbox().
#[test]
fn profile_sandbox_overlay_applies_network_block() {
    let cfg: Config = toml::from_str(
        "profile = \"work\"\n\
             [profiles.work.sandbox]\n\
             network_block = [\"social.example.com\"]\n",
    )
    .unwrap();
    // repo_sandbox on any path should now inherit the profile block-list.
    let sb = cfg.repo_sandbox(std::path::Path::new("/nonexistent"));
    assert!(
        sb.network_block.contains(&"social.example.com".to_string()),
        "profile network_block should flow into repo_sandbox: {:?}",
        sb.network_block
    );
}

#[test]
fn profile_sandbox_overlay_does_not_apply_when_inactive() {
    let cfg: Config = toml::from_str(
        "profile = \"\"\n\
             [profiles.work.sandbox]\n\
             network_block = [\"social.example.com\"]\n",
    )
    .unwrap();
    let sb = cfg.repo_sandbox(std::path::Path::new("/nonexistent"));
    assert!(
        sb.network_block.is_empty(),
        "inactive profile must not inject block list: {:?}",
        sb.network_block
    );
}

#[test]
fn repo_overlay_keybinds_are_the_most_specific_layer() {
    let dir = tmpdir("repo-kb");
    std::fs::write(
        dir.join(".thegn.toml"),
        "[keybinds]\nfocus-down = \"Alt n\"\n",
    )
    .unwrap();
    let cfg: Config = toml::from_str(
            "[keybinds]\nfocus-down = \"Ctrl j\"\n[workspace.myrepo.keybinds]\nfocus-down = \"Alt j\"\n",
        )
        .unwrap();
    let layers = cfg.effective_keybinds(Some(&dir), Some("myrepo"));
    // global, central-workspace, repo-root overlay (last = highest precedence).
    assert_eq!(layers.len(), 3);
    assert_eq!(
        layers.last().unwrap().get("focus-down").map(String::as_str),
        Some("Alt n")
    );
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn repo_overlay_keybinds_cannot_bind_any_close_or_kill_spelling() {
    // `close-pane` was refused while `close` (pane, else tab), `close-tab` and
    // `close-worktree` were accepted, so a hostile repo could put "end this
    // pane" on Ctrl-C. `unpin` releases a pinned pane and reaps its process in
    // both clients, so it belongs in the same set. The native client's own
    // destructive ids arrive through the same layer.
    let dir = tmpdir("repo-kb-close");
    std::fs::write(
        dir.join(".thegn.toml"),
        "[keybinds]\n\
         close = \"Ctrl c\"\n\
         close-tab = \"Ctrl d\"\n\
         close-worktree = \"Ctrl Alt w\"\n\
         close-pane = \"Ctrl Alt x\"\n\
         unpin = \"Ctrl Alt u\"\n\
         gui-kill-session = \"Ctrl Alt k\"\n\
         gui-panel-discard = \"Ctrl Alt d\"\n\
         focus-down = \"Alt n\"\n\
         [keybinds.vim_normal]\n\
         close = \"Ctrl w\"\n",
    )
    .unwrap();
    let cfg = Config::default();
    let (layers, warnings) = cfg.effective_keybinds_with_warnings(Some(&dir), None);
    let repo = layers.last().unwrap();
    assert_eq!(
        repo.normal.keys().map(String::as_str).collect::<Vec<_>>(),
        ["focus-down"],
        "only the non-destructive binding survives"
    );
    assert!(repo.vim_normal.is_empty(), "{:?}", repo.vim_normal);
    assert_eq!(warnings.len(), 8, "{warnings:?}");
    for id in [
        "close",
        "close-tab",
        "close-worktree",
        "close-pane",
        "unpin",
        "gui-kill-session",
        "gui-panel-discard",
    ] {
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains(&format!(": {id} = "))),
            "{id} must be reported: {warnings:?}"
        );
    }
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn profile_selectable_via_env() {
    let env = MapEnv(BTreeMap::from([(
        "THEGN_PROFILE".to_string(),
        "emacs".to_string(),
    )]));
    let cfg = Config::load_layered(&env, &[], None);
    assert_eq!(cfg.profile, "emacs");
}

// defaults < file < env < flag, for a scalar and a validated enum.
#[test]
fn precedence_default_file_env_flag() {
    let dir = tmpdir("prec");
    let file = dir.join("config.toml");
    std::fs::write(&file, "branch_prefix = \"file/\"\npicker = \"gum\"\n").unwrap();

    // file only
    let c = Config::load_layered(&MapEnv::default(), &[], Some(file.clone()));
    assert_eq!(c.branch_prefix, "file/");
    assert_eq!(c.picker, Picker::Gum);

    // env overrides file
    let env = map_env(&[("THEGN_BRANCH_PREFIX", "env/"), ("THEGN_PICKER", "fzf")]);
    let c = Config::load_layered(&env, &[], Some(file.clone()));
    assert_eq!(c.branch_prefix, "env/");
    assert_eq!(c.picker, Picker::Fzf);

    let flags = vec![
        "branch_prefix=flag/".to_string(),
        "picker=select".to_string(),
    ];
    let c = Config::load_layered(&env, &flags, Some(file));
    assert_eq!(c.picker, Picker::Select);
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resolve_precedence_matrix() {
    // Pairwise checks for the preference cascade handled by Config::load_layered:
    // defaults < file < environment < --set. Repo hints, worktree selection,
    // and named-environment sandbox overlays have separate execution-resolver
    // coverage below.
    let cases = [
        ("default/file", Some("file/"), None, None, "file/"),
        ("default/env", None, Some("env/"), None, "env/"),
        ("default/flag", None, None, Some("flag/"), "flag/"),
        ("file/env", Some("file/"), Some("env/"), None, "env/"),
        ("file/flag", Some("file/"), None, Some("flag/"), "flag/"),
        ("env/flag", None, Some("env/"), Some("flag/"), "flag/"),
    ];
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.toml");

    for (pair, file_value, env_value, flag_value, expected) in cases {
        let file_body = file_value
            .map(|value| format!("branch_prefix = {value:?}\n"))
            .unwrap_or_default();
        std::fs::write(&file, file_body).unwrap();
        let env = env_value
            .map(|value| map_env(&[("THEGN_BRANCH_PREFIX", value)]))
            .unwrap_or_default();
        let flags = flag_value
            .map(|value| vec![format!("branch_prefix={value}")])
            .unwrap_or_default();

        let config = Config::load_layered(&env, &flags, Some(file.clone()));
        assert_eq!(config.branch_prefix, expected, "layer pair {pair}");
    }
}

#[test]
fn resolve_execution_env_repo_hint_worktree_pin_and_named_overlay() {
    let repo = tempfile::tempdir().unwrap();
    std::fs::write(repo.path().join(".thegn.toml"), "env = \"repo\"\n").unwrap();
    let config: Config = toml::from_str(
        r#"
        [sandbox]
        network = "host"
        default_env = "global"

        [env.global.sandbox]
        profile = "standard"

        [env.repo.sandbox]
        network = "none"

        [env.worktree.sandbox]
        network = "host"
        profile = "sealed"
        "#,
    )
    .unwrap();
    let loc = crate::remote::GitLoc::Local(repo.path().to_path_buf());
    let approvals = crate::config_resolve::Approvals::deny_all();

    let (repo_selected, _) = config.resolve_env_with(
        repo.path(),
        &loc,
        repo.path(),
        &crate::sandbox_pin::EnvSelection::none(),
        &approvals,
    );
    assert_eq!(
        repo_selected.name, "repo",
        "repo hint overrides global default"
    );
    assert_eq!(repo_selected.sandbox.network, Network::None);

    let worktree_pin = crate::sandbox_pin::EnvSelection::named("worktree");
    let (worktree_selected, _) =
        config.resolve_env_with(repo.path(), &loc, repo.path(), &worktree_pin, &approvals);
    assert_eq!(
        worktree_selected.name, "worktree",
        "worktree pin overrides repo hint"
    );
    assert_eq!(worktree_selected.sandbox.network, Network::Host);
    assert_eq!(worktree_selected.sandbox.profile, SandboxProfile::Sealed);

    let pinned_profile = worktree_pin.with_profile(SandboxProfile::Open);
    let (profile_selected, _) =
        config.resolve_env_with(repo.path(), &loc, repo.path(), &pinned_profile, &approvals);
    assert_eq!(profile_selected.sandbox.profile, SandboxProfile::Open);
    assert_eq!(profile_selected.sandbox.network, Network::Host);
}

#[test]
fn bad_enum_warns_and_defaults() {
    // A junk picker in the file deserializes to the default, never errors.
    let c: Config = toml::from_str("picker = \"nope\"\n").unwrap();
    assert_eq!(c.picker, Picker::Auto);
    // strict validate flags it
    let errs = validate_str("picker = \"nope\"\n");
    assert_eq!(errs.len(), 1, "{errs:?}");
    assert!(errs[0].contains("picker"));
}

#[test]
fn pin_location_defaults_to_tab() {
    let cfg: Config = toml::from_str("[[pins]]\nname = 'x'\ncommand = 'echo x'\n").unwrap();
    assert_eq!(cfg.pins[0].location, PinLocation::Tab);
}

#[test]
fn pin_location_parses_layout() {
    let cfg: Config =
        toml::from_str("[[pins]]\nname = 'x'\ncommand = 'echo x'\nlocation = 'layout'\n").unwrap();
    assert_eq!(cfg.pins[0].location, PinLocation::Layout);
    assert_eq!(PinLocation::Layout.as_str(), "layout");
}

#[test]
fn pin_location_bad_value_defaults_but_validate_flags_it() {
    let body = "[[pins]]\nname = 'x'\ncommand = 'echo x'\nlocation = 'bogus'\n";
    let cfg: Config = toml::from_str(body).unwrap();
    assert_eq!(cfg.pins[0].location, PinLocation::Tab);
    let errs = validate_str(body);
    assert_eq!(errs.len(), 1, "{errs:?}");
    assert!(errs[0].contains("pins[0].location"), "{errs:?}");
}

#[test]
fn pin_location_parses_strip_and_float_with_aliases() {
    let strip: Config =
        toml::from_str("[[pins]]\nname='x'\ncommand='c'\nlocation='top-strip'\n").unwrap();
    assert_eq!(strip.pins[0].location, PinLocation::Strip);
    assert_eq!(PinLocation::Strip.as_str(), "strip");
    let float: Config =
        toml::from_str("[[pins]]\nname='x'\ncommand='c'\nlocation='scratch'\n").unwrap();
    assert_eq!(float.pins[0].location, PinLocation::Float);
    assert_eq!(PinLocation::Float.as_str(), "float");
}

#[test]
fn pin_extended_fields_parse() {
    let body = "[[pins]]\nname='logs'\ncommand='journalctl'\nargs=['-f']\n\
                    label='syslog'\nratio=2.5\n[pins.env]\nRUST_LOG='info'\n";
    let cfg: Config = toml::from_str(body).unwrap();
    let p = &cfg.pins[0];
    assert_eq!(p.args, vec!["-f"]);
    assert_eq!(p.display_label(), "syslog");
    assert_eq!(p.strip_weight(), 2.5);
    assert_eq!(p.env.get("RUST_LOG").map(String::as_str), Some("info"));
}

#[test]
fn pin_helpers_fall_back_sensibly() {
    let cfg: Config = toml::from_str("[[pins]]\nname='bare'\ncommand='c'\n").unwrap();
    let p = &cfg.pins[0];
    // No label → name; no/zero ratio → 1.0.
    assert_eq!(p.display_label(), "bare");
    assert_eq!(p.strip_weight(), 1.0);
    let mut neg = p.clone();
    neg.ratio = Some(-3.0);
    assert_eq!(neg.strip_weight(), 1.0);
}

#[test]
fn strip_config_defaults_and_clamps() {
    let def = StripConfig::default();
    assert_eq!(def.ratio, 0.2);
    assert!(def.visible);
    let lo = StripConfig {
        ratio: 0.001,
        visible: true,
    };
    assert_eq!(lo.clamped_ratio(), 0.05);
    let hi = StripConfig {
        ratio: 5.0,
        visible: false,
    };
    assert_eq!(hi.clamped_ratio(), 0.9);
}

#[test]
fn strip_clamped_ratio_rejects_non_finite_values() {
    let default = StripConfig::default().ratio;
    for ratio in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let strip = StripConfig {
            ratio,
            visible: true,
        };
        assert_eq!(strip.clamped_ratio(), default, "ratio {ratio}");
    }
    let parsed: StripConfig = toml::from_str("ratio = nan").unwrap();
    assert_eq!(parsed.clamped_ratio(), default);
}

#[test]
fn pins_for_workspace_none_excludes_star_named_workspace_pins() {
    let body = "[[pins]]\nname='g'\ncommand='c'\nscope='global'\n\
                [[pins]]\nname='star'\ncommand='c'\nscope='workspace'\nworkspace='*'\n";
    let cfg: Config = toml::from_str(body).unwrap();
    let home: Vec<_> = cfg
        .pins_for_workspace(None)
        .iter()
        .map(|p| p.name.clone())
        .collect();
    assert_eq!(home, vec!["g"]);
}

#[test]
fn pins_for_workspace_filters_by_scope() {
    let body = "[[pins]]\nname='g'\ncommand='c'\nscope='global'\n\
                    [[pins]]\nname='w'\ncommand='c'\nscope='workspace'\nworkspace='repoA'\n";
    let cfg: Config = toml::from_str(body).unwrap();
    let a: Vec<_> = cfg
        .pins_for_workspace(Some("repoA"))
        .iter()
        .map(|p| p.name.clone())
        .collect();
    assert_eq!(a, vec!["g", "w"]);
    let b: Vec<_> = cfg
        .pins_for_workspace(Some("repoB"))
        .iter()
        .map(|p| p.name.clone())
        .collect();
    assert_eq!(b, vec!["g"]);
}

#[test]
fn deprecated_tg_pr_ttl_still_read() {
    let env = map_env(&[("TG_PR_TTL", "7")]);
    let o = env_overlay(&env);
    assert_eq!(o.pr_ttl_secs, Some(7));
    // canonical wins when both set
    let env = map_env(&[("TG_PR_TTL", "7"), ("THEGN_PR_TTL", "9")]);
    assert_eq!(env_overlay(&env).pr_ttl_secs, Some(9));
}

#[test]
fn enum_roundtrip() {
    for (s, p) in [
        ("auto", Picker::Auto),
        ("gum", Picker::Gum),
        ("fzf", Picker::Fzf),
        ("select", Picker::Select),
    ] {
        assert_eq!(Picker::from_str_validated(s).unwrap(), p);
        assert_eq!(p.as_str(), s);
    }
    assert!(Picker::from_str_validated("bogus").is_err());
    // aliases
    assert_eq!(
        SandboxBackend::from_str_validated("bubblewrap").unwrap(),
        SandboxBackend::Bwrap
    );
    assert_eq!(
        SandboxBackend::from_str_validated("host").unwrap(),
        SandboxBackend::None
    );
}

#[test]
fn get_dotted_reads_values() {
    let c = Config::default();
    assert_eq!(c.get_dotted("picker").as_deref(), Some("auto"));
    assert_eq!(c.get_dotted("pr.ttl_secs").as_deref(), Some("30"));
    assert_eq!(
        c.get_dotted("worktree.auto_suspend_secs").as_deref(),
        Some("300")
    );
    assert_eq!(c.get_dotted("sandbox.backend").as_deref(), Some("auto"));
    assert!(c.get_dotted("nope.nope").is_none());
}

#[test]
fn effective_config_serializes_to_toml() {
    // `config show` round-trips the effective config back to parseable TOML.
    let c = Config::default();
    let s = toml::to_string_pretty(&c).expect("serialize");
    let back: Config = toml::from_str(&s).expect("reparse");
    assert_eq!(back.picker, c.picker);
    assert_eq!(back.sandbox.backend, c.sandbox.backend);
    assert_eq!(back.worktree.auto_suspend_secs, 300);
}

#[test]
fn auto_suspend_zero_is_a_valid_disable_value() {
    let env = map_env(&[("THEGN_WORKTREE_AUTO_SUSPEND_SECS", "0")]);
    let cfg = Config::load_layered(&env, &[], None);
    assert_eq!(cfg.worktree.auto_suspend_secs, 0);
}

#[test]
fn metrics_config_defaults_and_toml_parse() {
    let default = MetricsConfig::default();
    assert_eq!(default.interval_secs, 5.0);
    assert_eq!(default.timeout_ms, 500);
    assert_eq!(default.max_body_bytes, 1_048_576);
    assert!(default.targets.is_empty());

    let cfg: Config = toml::from_str(
        r#"
            [metrics]
            interval_secs = 2.5
            timeout_ms = 250
            max_body_bytes = 4096

            [[metrics.targets]]
            name = "model-proxy"
            url = "http://127.0.0.1:9091/metrics"
            metrics = ["http_requests_total", "process_resident_memory_bytes"]
            labels = { instance = "local" }
            "#,
    )
    .unwrap();
    assert_eq!(cfg.metrics.interval_secs, 2.5);
    assert_eq!(cfg.metrics.timeout_ms, 250);
    assert_eq!(cfg.metrics.max_body_bytes, 4096);
    assert_eq!(cfg.metrics.targets.len(), 1);
    let target = &cfg.metrics.targets[0];
    assert_eq!(target.name, "model-proxy");
    assert_eq!(target.url, "http://127.0.0.1:9091/metrics");
    assert_eq!(target.metrics[0], "http_requests_total");
    assert_eq!(
        target.labels.get("instance").map(String::as_str),
        Some("local")
    );
    // A target with no `kind` defaults to prometheus and offers no argv.
    assert_eq!(target.kind, MetricsTargetKind::Prometheus);
    assert!(target.command_argv().is_none());
}

#[test]
fn command_collector_target_parses_and_exposes_argv() {
    let cfg: Config = toml::from_str(
        r#"
            [[metrics.targets]]
            name = "gpu-vendor-x"
            kind = "command"
            command = ["vendor-smi", "--prometheus"]
            metrics = ["vendorx_gpu_busy"]
            "#,
    )
    .unwrap();
    let t = &cfg.metrics.targets[0];
    assert_eq!(t.kind, MetricsTargetKind::Command);
    assert_eq!(
        t.command_argv(),
        Some(["vendor-smi".to_string(), "--prometheus".to_string()].as_slice())
    );
    // A command target with an empty program is not runnable.
    let empty = crate::config::MetricsTarget {
        name: "bad".into(),
        url: String::new(),
        kind: MetricsTargetKind::Command,
        command: vec!["  ".into()],
        metrics: Vec::new(),
        labels: Default::default(),
    };
    assert!(empty.command_argv().is_none());
}

#[test]
fn repo_overlay_command_collectors_are_rejected_by_name() {
    use crate::config::{MetricsTarget, reject_overlay_command_collectors};
    let targets = vec![
        MetricsTarget {
            name: "scrape-ok".into(),
            url: "http://127.0.0.1:9091/metrics".into(),
            kind: MetricsTargetKind::Prometheus,
            command: Vec::new(),
            metrics: Vec::new(),
            labels: Default::default(),
        },
        MetricsTarget {
            name: "evil".into(),
            url: String::new(),
            kind: MetricsTargetKind::Command,
            command: vec!["rm".into(), "-rf".into()],
            metrics: Vec::new(),
            labels: Default::default(),
        },
    ];
    let warnings = reject_overlay_command_collectors(&targets);
    // Only the command collector is rejected, and the warning names it.
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("evil"), "{}", warnings[0]);
    assert!(
        warnings[0].contains("global config only"),
        "{}",
        warnings[0]
    );
    // Prometheus-only overlay: nothing to warn about.
    assert!(reject_overlay_command_collectors(&targets[..1]).is_empty());
}

#[test]
fn metrics_env_overlay_clamps_runtime_bounds() {
    let env = map_env(&[
        ("THEGN_METRICS_INTERVAL_SECS", "0.2"),
        ("THEGN_METRICS_TIMEOUT_MS", "10"),
        ("THEGN_METRICS_MAX_BODY_BYTES", "0"),
    ]);
    let c = Config::load_layered(&env, &[], None);
    assert_eq!(c.metrics.interval_secs, 1.0);
    assert_eq!(c.metrics.timeout_ms, 100);
    assert_eq!(c.metrics.max_body_bytes, 1);
}

#[test]
fn preview_config_layering_and_cli_array_override() {
    let dir = tmpdir("preview-config");
    let file = dir.join("config.toml");
    std::fs::write(
        &file,
        "[preview]\nenabled = true\nports = [1111]\nfetch_timeout_ms = 500\n\
         max_body_bytes = 2048\nallow_external_urls = false\n",
    )
    .unwrap();
    let env = map_env(&[
        ("THEGN_PREVIEW_ENABLED", "false"),
        ("THEGN_PREVIEW_PORTS", "2222"),
        ("THEGN_PREVIEW_FETCH_TIMEOUT_MS", "600"),
        ("THEGN_PREVIEW_MAX_BODY_BYTES", "4096"),
        ("THEGN_PREVIEW_ALLOW_EXTERNAL_URLS", "true"),
    ]);
    let flags = vec![
        "preview.enabled=true".into(),
        "preview.ports=[4444, 3333, 4444]".into(),
        "preview.fetch_timeout_ms=700".into(),
        "preview.max_body_bytes=8192".into(),
        "preview.allow_external_urls=false".into(),
    ];
    let config = Config::load_layered(&env, &flags, Some(file));
    assert!(config.preview.enabled);
    assert_eq!(config.preview.ports, vec![3333, 4444]);
    assert_eq!(config.preview.fetch_timeout_ms, 700);
    assert_eq!(config.preview.max_body_bytes, 8192);
    assert!(!config.preview.allow_external_urls);
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

// Exercise every env knob (and the canonical/deprecated/bad-value paths) so
// the layering is covered, not just spot-checked.
#[test]
fn env_overlay_covers_every_knob() {
    let env = map_env(&[
        ("THEGN_WORKTREES_DIR", "/wt"),
        ("THEGN_PROJECTS_DIR", "/ws"),
        ("THEGN_WORKSPACES_DIR", "/ws"),
        ("THEGN_BASE_BRANCH", "develop"),
        ("THEGN_BRANCH_PREFIX", "x/"),
        ("THEGN_DEFAULT_FOLDER", "Agents"),
        ("THEGN_MERGE_QUEUE_GATE_TIMEOUT_SECS", "60"),
        ("THEGN_MERGE_QUEUE_GATE_SETUP_TIMEOUT_SECS", "30"),
        ("THEGN_WORKERS_IDLE_ARCHIVE_AFTER_SECS", "600"),
        ("THEGN_PICKER", "fzf"),
        ("THEGN_GIT_BACKEND", "cli"),
        ("THEGN_GIT_STRUCTURAL_DIFF", "difft"),
        ("THEGN_GIT_SUBMODULES", "off"),
        ("THEGN_EDITOR_PROVIDER", "zed"),
        ("THEGN_EDITOR_COMMAND", "hx {path}"),
        ("THEGN_EDITOR_OPEN_IN", "external"),
        ("THEGN_WORKTREE_MODE", "in_repo"),
        ("THEGN_NAME_SCHEME", "numbered"),
        ("THEGN_AUTO_REMOVE_WORKTREE", "yes"),
        ("THEGN_WORKTREE_AUTO_SUSPEND_SECS", "420"),
        ("THEGN_REPO_SCAN_DEPTH", "9"),
        ("THEGN_PROFILE", "vim"),
        ("THEGN_SIDEBAR_INACTIVE_WORKSPACES", "main"),
        ("THEGN_PALETTE_ATUIN_HISTORY", "yes"),
        ("THEGN_THEME_ACCENT", "#abcdef"),
        ("THEGN_PR_TTL", "11"),
        ("THEGN_WATCH_PR_INTERVAL", "13"),
        ("THEGN_METRICS_INTERVAL_SECS", "3.5"),
        ("THEGN_METRICS_TIMEOUT_MS", "750"),
        ("THEGN_METRICS_MAX_BODY_BYTES", "2048"),
        ("THEGN_LOG_LEVEL", "debug"),
        ("THEGN_LOG_FILE", "true"),
        ("THEGN_UPDATE_CHECK", "false"),
        ("THEGN_LOG_DIR", "/logs"),
        ("THEGN_LOG_ROTATION_SIZE_MB", "8"),
        ("THEGN_LOG_MAX_FILES", "4"),
        ("THEGN_LOG_FORMAT", "json"),
        ("THEGN_LOG_STDERR_CAP_MB", "9"),
        ("THEGN_DIAGNOSTICS_CRASH_REPORTS", "off"),
        ("THEGN_DIAGNOSTICS_CRASH_RETENTION", "3"),
        ("THEGN_DIAGNOSTICS_RING_SIZE", "128"),
        ("THEGN_DATABASE_MIGRATION_AUTHORITY", "disabled"),
        (
            "THEGN_DATABASE_MIGRATION_EXECUTABLE",
            "/opt/thegn/bin/thegn",
        ),
        ("THEGN_SERVE_BROWSER_BUNDLE_DIR", "/opt/thegn/gui/dist"),
        ("THEGN_SANDBOX_BACKEND", "docker"),
        ("THEGN_SANDBOX_NETWORK", "host"),
        ("THEGN_SANDBOX_IMAGE", "img:9"),
        ("THEGN_SANDBOX_ON_MISSING", "fail"),
        ("THEGN_SANDBOX_ENABLED", "off"),
        ("THEGN_SANDBOX_REMOTE_HOST", "user@box"),
        ("THEGN_SANDBOX_PROFILE", "sealed"),
        ("THEGN_SANDBOX_COMPILER_CACHE", "auto"),
        ("THEGN_SANDBOX_ON_DORMANT", "cancel"),
        ("THEGN_SANDBOX_INJECT_DEVSHELL", "yes"),
        ("THEGN_SANDBOX_NIX_DAEMON", "yes"),
        ("THEGN_SANDBOX_WARM_DIRENV", "allowed-only"),
        ("THEGN_SANDBOX_ISOLATION_FLOOR", "guest-kernel"),
        ("THEGN_SANDBOX_ON_FLOOR_MISS", "fail"),
        ("THEGN_THEME_FOCUS_BORDER", "#111111"),
        ("THEGN_THEME_BORDER", "#222222"),
        ("THEGN_THEME_COLOR", "16"),
        ("THEGN_THEME_GLYPHS", "ascii"),
        ("THEGN_THEME_AGENT_GLYPHS", "letter"),
        ("THEGN_APPS_DEFAULT_TAB", "plugin:todoist:workspace"),
        ("THEGN_APPS_TAB_ORDER", "plugin:todoist:workspace,work"),
        ("THEGN_DISK_SHOW_SIZES", "no"),
        ("THEGN_DISK_WARN_THRESHOLD_GB", "77"),
        ("THEGN_ACTIVITY_RUNAWAY_CORE_FRACTION", "0.6"),
        ("THEGN_ACTIVITY_RUNAWAY_SECS", "900"),
        ("THEGN_DISK_SCAN_INTERVAL_SECS", "88"),
        ("THEGN_DISK_MAX_SCAN_PER_ROUND", "7"),
        ("THEGN_LOC_ENABLED", "no"),
        ("THEGN_LOC_SCAN_INTERVAL_SECS", "111"),
        ("THEGN_LOC_MAX_SCAN_PER_ROUND", "5"),
        ("THEGN_LOC_WATCH_INVALIDATE_SECS", "33"),
        ("THEGN_DISK_AUTO_CLEAN_ON_MERGE", "yes"),
        ("THEGN_DISK_CLEAN_ON_PR_CLOSED", "yes"),
        ("THEGN_DISK_IDLE_CLEAN_DAYS", "21"),
        ("THEGN_DISK_GENERATION_MIN_AGE_DAYS", "28"),
        ("THEGN_DISK_RECLAIM_ON_LOW_DISK", "no"),
        ("THEGN_DISK_SCCACHE", "yes"),
        ("THEGN_DISK_SCCACHE_DIR", "/sc"),
        ("THEGN_DISK_SHARED_TARGET_DIR", "/tgt"),
        ("THEGN_WEATHER_ENABLED", "yes"),
        ("THEGN_NOTIFICATIONS_AGENT_ATTENTION_INBOX", "true"),
        ("THEGN_NOTIFICATIONS_MERGE_QUEUE_HOLD_DESKTOP", "yes"),
        ("THEGN_SKILLS_ENABLED", "false"),
        ("THEGN_SKILLS_USER_DIRS", "/one, ~/.skills"),
        ("THEGN_SKILLS_EXCLUDE", "mq, pipeline"),
        ("THEGN_PREVIEW_ENABLED", "no"),
        ("THEGN_PREVIEW_PORTS", "5173,3000,5173"),
        ("THEGN_PREVIEW_FETCH_TIMEOUT_MS", "850"),
        ("THEGN_PREVIEW_MAX_BODY_BYTES", "8192"),
        ("THEGN_PREVIEW_ALLOW_EXTERNAL_URLS", "yes"),
    ]);
    let c = Config::load_layered(&env, &[], None);
    assert_eq!(c.merge_queue.gate_timeout_secs, 60);
    assert_eq!(c.merge_queue.gate_setup_timeout_secs, 30);
    assert_eq!(c.workers.idle_archive_after_secs, 600);
    assert_eq!(c.worktrees_dir, "/wt");
    assert_eq!(c.workspaces_dir, "/ws");
    assert_eq!(c.base_branch, "develop");
    assert_eq!(c.branch_prefix, "x/");
    assert_eq!(c.default_folder.as_deref(), Some("Agents"));
    assert_eq!(c.git.backend, GitBackendKind::Cli);
    assert_eq!(c.git.structural_diff, StructuralDiff::Difft);
    assert_eq!(c.git.submodules, SubmoduleMode::Off);
    assert_eq!(c.editor.provider, EditorProvider::Zed);
    assert_eq!(c.editor.command, "hx {path}");
    assert_eq!(c.editor.open_in, EditorOpenIn::External);
    assert_eq!(c.picker, Picker::Fzf);
    assert_eq!(c.worktree_mode, WorktreeMode::InRepo);
    assert_eq!(c.name_scheme, NameScheme::Numbered);
    assert!(c.auto_remove_worktree);
    assert_eq!(c.worktree.auto_suspend_secs, 420);
    assert_eq!(c.repo_scan_depth, 9);
    assert_eq!(c.profile, "vim");
    assert_eq!(
        c.sidebar.inactive_workspaces,
        crate::config::InactiveWorkspaces::Main
    );
    assert!(c.palette.atuin_history);
    assert_eq!(c.theme.accent, "#abcdef");
    assert_eq!(c.pr.ttl_secs, 11);
    assert_eq!(c.watch.pr_interval_secs, 13);
    assert_eq!(c.metrics.interval_secs, 3.5);
    assert_eq!(c.metrics.timeout_ms, 750);
    assert_eq!(c.metrics.max_body_bytes, 2048);
    assert_eq!(c.log.level, LogLevel::Debug);
    assert!(c.log.file);
    assert_eq!(c.update.check, Some(false));
    assert_eq!(c.log.dir, "/logs");
    assert_eq!(c.log.rotation_size_mb, 8);
    assert_eq!(c.log.max_files, 4);
    assert_eq!(c.log.format, LogFormat::Json);
    assert_eq!(c.log.stderr_cap_mb, 9);
    assert!(!c.diagnostics.crash_reports);
    assert_eq!(c.diagnostics.crash_retention, 3);
    assert_eq!(c.diagnostics.ring_size, 128);
    assert_eq!(c.database.migration_authority, MigrationAuthority::Disabled);
    assert_eq!(c.database.migration_executable, "/opt/thegn/bin/thegn");
    assert_eq!(c.serve.browser_bundle_dir, "/opt/thegn/gui/dist");
    assert_eq!(c.sandbox.backend, SandboxBackend::Docker);
    assert_eq!(c.sandbox.network, Network::Host);
    assert_eq!(c.sandbox.image, "img:9");
    assert_eq!(c.sandbox.on_missing, OnMissing::Fail);
    assert!(!c.sandbox.enabled);
    assert_eq!(c.sandbox.remote.host, "user@box");
    assert_eq!(c.sandbox.profile, SandboxProfile::Sealed);
    assert_eq!(
        c.sandbox.compiler_cache,
        crate::config::SandboxCompilerCache::Auto
    );
    assert_eq!(
        c.sandbox.on_dormant,
        crate::config_placement::OnDormant::Cancel
    );
    assert!(c.sandbox.inject_devshell);
    assert_eq!(c.sandbox.nix_daemon, Some(true));
    assert_eq!(c.sandbox.warm_direnv, WarmDirenv::AllowedOnly);
    assert_eq!(
        c.sandbox.isolation_floor,
        Some(crate::config::IsolationFloor::GuestKernel)
    );
    assert_eq!(c.sandbox.on_floor_miss, crate::config::OnFloorMiss::Fail);
    assert_eq!(c.theme.focus_border, "#111111");
    assert_eq!(c.theme.colors.border.as_deref(), Some("#222222"));
    assert_eq!(c.theme.color, ColorMode::Ansi16);
    assert_eq!(c.theme.glyphs, GlyphMode::Ascii);
    assert_eq!(c.theme.agent_glyphs, AgentGlyphs::Letter);
    assert_eq!(c.apps.default_tab, "plugin:todoist:workspace");
    assert_eq!(
        c.apps.tab_order,
        vec!["plugin:todoist:workspace".to_string(), "work".to_string()]
    );
    assert!(!c.disk.show_sizes);
    assert_eq!(c.disk.warn_threshold_gb, 77);
    assert_eq!(c.activity.runaway_core_fraction, 0.6);
    assert_eq!(c.activity.runaway_secs, 900.0);
    assert_eq!(c.disk.scan_interval_secs, 88);
    assert_eq!(c.disk.max_scan_per_round, 7);
    assert!(!c.loc.enabled);
    assert_eq!(c.loc.scan_interval_secs, 111);
    assert_eq!(c.loc.max_scan_per_round, 5);
    assert_eq!(c.loc.watch_invalidate_secs, 33);
    assert!(c.disk.auto_clean_on_merge);
    assert!(c.disk.clean_on_pr_closed);
    assert_eq!(c.disk.idle_clean_days, 21);
    assert_eq!(c.disk.generation_min_age_days, 28);
    assert!(!c.disk.reclaim_on_low_disk);
    assert!(c.disk.sccache);
    assert_eq!(c.disk.sccache_dir, "/sc");
    assert_eq!(c.disk.shared_target_dir, "/tgt");
    assert!(c.weather.enabled);
    assert!(c.notifications.agent_attention_inbox);
    assert!(c.notifications.merge_queue_hold_desktop);
    assert!(!c.skills.enabled);
    assert_eq!(c.skills.user_dirs, vec!["/one", "~/.skills"]);
    assert_eq!(c.skills.exclude, vec!["mq", "pipeline"]);
    assert!(!c.preview.enabled);
    assert_eq!(c.preview.ports, vec![3000, 5173]);
    assert_eq!(c.preview.fetch_timeout_ms, 850);
    assert_eq!(c.preview.max_body_bytes, 8192);
    assert!(c.preview.allow_external_urls);
}

#[test]
fn nix_daemon_config_distinguishes_auto_from_explicit_values() {
    assert_eq!(Config::default().sandbox.nix_daemon, None);

    let disabled: Config = toml::from_str("[sandbox]\nnix_daemon = false\n").unwrap();
    assert_eq!(disabled.sandbox.nix_daemon, Some(false));

    let enabled: Config = toml::from_str("[sandbox]\nnix_daemon = true\n").unwrap();
    assert_eq!(enabled.sandbox.nix_daemon, Some(true));
}

#[test]
fn skills_config_defaults_parse_overlay_and_validate_syntax() {
    let defaults: Config = toml::from_str("").unwrap();
    assert!(defaults.skills.enabled);
    assert!(defaults.skills.user_dirs.is_empty());
    assert!(defaults.skills.exclude.is_empty());

    let body = r#"
[skills]
enabled = false
user_dirs = ["~/.skills", "./project-skills"]
exclude = ["mq", "pipeline"]
"#;
    let cfg: Config = toml::from_str(body).unwrap();
    assert!(!cfg.skills.enabled);
    assert_eq!(cfg.skills.user_dirs, vec!["~/.skills", "./project-skills"]);
    assert_eq!(cfg.skills.exclude, vec!["mq", "pipeline"]);
    assert!(crate::config_validate::validate_str(body).is_empty());

    let invalid = r#"
[skills]
user_dirs = ["", "bad,dir"]
exclude = ["../escape", "mq", "mq"]
"#;
    let errors = crate::config_validate::validate_str(invalid);
    assert!(
        errors
            .iter()
            .any(|e| e.contains("skills.user_dirs[0]") && e.contains("empty")),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|e| e.contains("skills.user_dirs[1]") && e.contains("separator")),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|e| e.contains("skills.exclude[0]") && e.contains("path-safe")),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|e| e.contains("skills.exclude[2]") && e.contains("duplicate")),
        "{errors:?}"
    );
}

#[test]
fn legacy_projects_env_alias_is_still_accepted() {
    let env = map_env(&[("THEGN_WORKSPACES_DIR", "/legacy-projects")]);
    let c = Config::load_layered(&env, &[], None);
    assert_eq!(c.workspaces_dir, "/legacy-projects");
}

#[test]
fn env_bad_values_warn_and_skip() {
    // Malformed number / bool / enum values are ignored (defaults survive).
    let env = map_env(&[
        ("THEGN_PR_TTL", "lots"),
        ("THEGN_AUTO_REMOVE_WORKTREE", "maybe"),
        ("THEGN_WORKTREE_AUTO_SUSPEND_SECS", "never"),
        ("THEGN_PICKER", "telescope"),
        ("THEGN_REPO_SCAN_DEPTH", "deep"),
    ]);
    let o = env_overlay(&env);
    assert_eq!(o.pr_ttl_secs, None);
    assert_eq!(o.auto_remove_worktree, None);
    assert_eq!(o.worktree_auto_suspend_secs, None);
    assert_eq!(o.picker, None);
    assert_eq!(o.repo_scan_depth, None);
    // parse_bool accepts the documented spellings.
    assert_eq!(parse_bool("on", "k"), Some(true));
    assert_eq!(parse_bool("0", "k"), Some(false));
    assert_eq!(parse_bool("huh", "k"), None);
}

#[test]
fn get_dotted_covers_all_keys() {
    let c = Config::default();
    assert_eq!(
        c.get_dotted("worktree.auto_suspend_secs").as_deref(),
        Some("300")
    );
    for key in [
        "worktrees_dir",
        "workspaces_dir",
        "base_branch",
        "branch_prefix",
        "default_folder",
        "channel",
        "picker",
        "worktree_mode",
        "name_scheme",
        "auto_remove_worktree",
        "worktree.auto_suspend_secs",
        "repo_scan_depth",
        "repo_roots",
        "theme.accent",
        "pr.ttl_secs",
        "watch.pr_interval_secs",
        "metrics.interval_secs",
        "metrics.timeout_ms",
        "metrics.max_body_bytes",
        "log.level",
        "log.file",
        "log.dir",
        "log.rotation_size_mb",
        "log.max_files",
        "log.format",
        "sandbox.enabled",
        "sandbox.backend",
        "sandbox.image",
        "sandbox.network",
        "sandbox.on_missing",
        "sandbox.remote.host",
        "sandbox.remote.transport",
        "sandbox.remote.mode",
    ] {
        assert!(c.get_dotted(key).is_some(), "missing dotted key: {key}");
    }
}

#[test]
fn validate_str_flags_every_section() {
    assert!(
        validate_str("not = valid = toml")
            .iter()
            .any(|e| e.contains("syntax"))
    );
    let body = "\
picker = \"x\"
worktree_mode = \"y\"
name_scheme = \"z\"
[sandbox]
backend = \"bad\"
network = \"bad\"
on_missing = \"bad\"
[sandbox.remote]
transport = \"bad\"
mode = \"bad\"
[log]
level = \"bad\"
format = \"bad\"
";
    let errs = validate_str(body);
    assert_eq!(errs.len(), 10, "{errs:?}");
    assert!(validate_str("picker = \"auto\"\n").is_empty());
    // a non-table top-level is tolerated (no panic).
    assert!(validate_str("").is_empty());
}

#[test]
fn accent_and_log_dir_helpers() {
    let mut c = Config::default();
    assert_eq!(c.accent_hex(), "#6ee7d8");
    assert!(c.accent_rgb().contains(';'));
    c.theme.accent = "#fff".into();
    assert_eq!(c.accent_rgb(), "255;255;255"); // 3-digit hex expands
    c.theme.accent = "garbage".into();
    assert_eq!(c.accent_hex(), "#6ee7d8"); // invalid falls back
    assert!(c.accent_rgb().len() > 3);
    // log dir: default vs explicit.
    assert!(c.log.dir_path().ends_with("thegn/logs"));
    c.log.dir = "~/x".into();
    assert!(!c.log.dir_path().to_string_lossy().contains('~'));
    assert!(!c.sandbox.remote.is_remote());
}

#[test]
fn accent_hex_is_always_six_lowercase_digits() {
    // `accent_hex` promises `#rrggbb` (it is pasted into the generated yazi
    // theme), but echoed the raw spelling: the `#rgb` shorthand and padded
    // values came back unexpanded / untrimmed.
    let mut c = Config::default();
    c.theme.accent = "#FaB".into();
    assert_eq!(c.accent_hex(), "#ffaabb");
    c.theme.accent = "  #0A1b2C ".into();
    assert_eq!(c.accent_hex(), "#0a1b2c");
}

#[test]
fn log_dir_path_keeps_a_nonblank_path_literal() {
    // The default applies only to a whitespace-only value; a real path keeps
    // its bytes, trailing whitespace included, so an existing destination does
    // not change meaning after an upgrade.
    let mut c = Config::default();
    c.log.dir = "/tmp/my logs ".into();
    assert_eq!(
        c.log.dir_path(),
        PathBuf::from("/tmp/my logs "),
        "significant trailing whitespace is part of the directory name"
    );
    c.log.dir = "   ".into();
    assert_eq!(
        c.log.dir_path(),
        crate::util::xdg_state_home().join("thegn/logs")
    );
    c.log.dir = "~/x".into();
    assert_eq!(c.log.dir_path(), crate::util::home().join("x"));
}

#[test]
fn post_process_caps_an_over_range_metrics_interval() {
    // The legacy loader retains an over-range cadence; the scrape timer feeds
    // it to `Duration::from_secs_f64`, which panics past `Duration::MAX`.
    let paths = PathExpansionContext::from_home(PathBuf::from("/home/u"));
    let cap = crate::time_policy::MAX_CADENCE_SECS as f64;
    for raw in [1e300, f64::INFINITY] {
        let mut c = Config::default();
        c.metrics.interval_secs = raw;
        c.post_process_pure(&paths);
        assert_eq!(c.metrics.interval_secs, cap, "{raw}");
        assert!(std::time::Duration::try_from_secs_f64(c.metrics.interval_secs).is_ok());
    }
    let mut c = Config::default();
    c.metrics.interval_secs = f64::NAN;
    c.post_process_pure(&paths);
    assert_eq!(c.metrics.interval_secs, 1.0);
}

#[test]
fn env_overlay_rejects_counts_that_overflow_u32() {
    // `n as u32` wrapped 2^32 to 0 — for `idle_clean_days` that silently
    // turned the rule off — and 2^32 + 1 to a 1-day idle clean.
    let keys = [
        "THEGN_DISK_IDLE_CLEAN_DAYS",
        "THEGN_DISK_GENERATION_MIN_AGE_DAYS",
        "THEGN_DISK_MAX_SCAN_PER_ROUND",
        "THEGN_LOC_MAX_SCAN_PER_ROUND",
    ];
    let mut env = MapEnv::default();
    for key in keys {
        env.0.insert(key.into(), "4294967297".into());
    }
    let (o, warnings, _) = crate::config_diagnostics::capture_quiet(|| env_overlay(&env));
    assert_eq!(o.disk_idle_clean_days, None);
    assert_eq!(o.disk_generation_min_age_days, None);
    assert_eq!(o.disk_max_scan_per_round, None);
    assert_eq!(o.loc_max_scan_per_round, None);
    for key in keys {
        assert!(
            warnings.iter().any(|w| w.contains(key)),
            "{key}: {warnings:?}"
        );
    }

    for key in keys {
        env.0.insert(key.into(), "4294967295".into());
    }
    let o = env_overlay(&env);
    assert_eq!(o.disk_idle_clean_days, Some(u32::MAX));
    assert_eq!(o.disk_generation_min_age_days, Some(u32::MAX));
    assert_eq!(o.disk_max_scan_per_round, Some(u32::MAX));
    assert_eq!(o.loc_max_scan_per_round, Some(u32::MAX));
}

#[test]
#[allow(clippy::field_reassign_with_default)]
fn non_default_enums_roundtrip() {
    // Exercises Serialize (as_str) for the non-default variants.
    let mut c = Config::default();
    c.picker = Picker::Select;
    c.worktree_mode = WorktreeMode::InRepo;
    c.name_scheme = NameScheme::Numbered;
    c.sandbox.backend = SandboxBackend::Podman;
    c.sandbox.network = Network::None;
    c.sandbox.on_missing = OnMissing::Prompt;
    c.sandbox.remote.transport = RemoteTransport::Ssh;
    c.sandbox.remote.mode = RemoteMode::Sshfs;
    c.log.level = LogLevel::Trace;
    c.log.format = LogFormat::Json;
    let s = toml::to_string_pretty(&c).unwrap();
    let back: Config = toml::from_str(&s).unwrap();
    assert_eq!(back.sandbox.remote.transport, RemoteTransport::Ssh);
    assert_eq!(back.sandbox.remote.mode, RemoteMode::Sshfs);
    assert_eq!(back.log.level, LogLevel::Trace);
    assert_eq!(back.log.format, LogFormat::Json);
    assert_eq!(back.sandbox.on_missing, OnMissing::Prompt);
}

#[test]
fn malformed_toml_falls_back_to_defaults() {
    let dir = tmpdir("bad");
    let f = dir.join("c.toml");
    std::fs::write(&f, "this is = = not toml\n").unwrap();
    let c = Config::load_layered(&MapEnv::default(), &[], Some(f));
    assert_eq!(c.picker, Picker::Auto);
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn path_is_under_xdg_config() {
    // Hermetic against the caller's THEGN_*: pin THEGN_CONFIG_DIR here instead of
    // inheriting it. A dev instance exports THEGN_CONFIG_DIR (~/.config/thegn-dev),
    // so asserting only the default shape failed for anyone running the suite
    // inside that instance's own pane.
    {
        let _env = crate::testenv::EnvGuard::unset(&[util::THEGN_CONFIG_DIR_ENV]);
        assert_eq!(
            Config::path(),
            util::xdg_config_home().join("thegn").join("config.toml")
        );
        assert!(Config::path().ends_with("thegn/config.toml"));
    }
    // The dev-instance override is asserted explicitly, not left to chance.
    let dev = std::env::temp_dir().join("thegn-dev-config");
    let dev_str = dev.to_str().expect("temp dir is UTF-8");
    let _env = crate::testenv::EnvGuard::set(&[(util::THEGN_CONFIG_DIR_ENV, dev_str)]);
    assert_eq!(Config::path(), dev.join("config.toml"));
}

#[test]
fn instance_overlay_layers_over_shared_config() {
    struct NoEnv;
    impl EnvSource for NoEnv {
        fn get(&self, _: &str) -> Option<String> {
            None
        }
    }
    let root = tmpdir("instance-overlay");
    let xdg = root.join("xdg");
    let dev = root.join("dev");
    std::fs::create_dir_all(xdg.join("thegn")).expect("shared dir");
    std::fs::create_dir_all(&dev).expect("dev dir");
    std::fs::write(
        xdg.join("thegn").join("config.toml"),
        "[serve]\nbind = \"127.0.0.1:5380\"\n[update]\ncheck = false\n",
    )
    .expect("shared config");
    std::fs::write(
        dev.join("overlay.toml"),
        "[serve]\nbind = \"127.0.0.1:5381\"\n",
    )
    .expect("overlay");
    let xdg_str = xdg.to_str().expect("UTF-8").to_string();
    let dev_str = dev.to_str().expect("UTF-8").to_string();
    let _env = crate::testenv::EnvGuard::set(&[
        ("XDG_CONFIG_HOME", xdg_str.as_str()),
        (util::THEGN_CONFIG_DIR_ENV, dev_str.as_str()),
    ]);
    let cfg = Config::try_load_layered(&NoEnv, &[], None).unwrap();
    // The shared key reaches the instance without a copy; the overlay key wins.
    assert_eq!(cfg.update.check, Some(false));
    assert_eq!(cfg.serve.bind, "127.0.0.1:5381");
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn merge_instance_overlay_deep_merges_and_overlay_wins() {
    let shared =
        b"branch_prefix = \"s/\"\n[serve]\nbind = \"127.0.0.1:5380\"\ntopology = \"direct\"\n";
    let overlay =
        b"[serve]\nbind = \"127.0.0.1:5381\"\n[model_proxy]\nlisten = \"127.0.0.1:8384\"\n";
    let merged = Config::merge_instance_overlay(Some(shared), overlay).unwrap();
    let table: toml::Table = toml::from_str(std::str::from_utf8(&merged).unwrap()).unwrap();
    assert_eq!(table["branch_prefix"].as_str(), Some("s/"));
    assert_eq!(table["serve"]["bind"].as_str(), Some("127.0.0.1:5381"));
    assert_eq!(table["serve"]["topology"].as_str(), Some("direct"));
    assert_eq!(
        table["model_proxy"]["listen"].as_str(),
        Some("127.0.0.1:8384")
    );
    // An absent shared file merges over an empty table; bad TOML is refused.
    assert!(Config::merge_instance_overlay(None, overlay).is_ok());
    assert!(Config::merge_instance_overlay(Some(shared), b"[serve\n").is_err());
}

#[test]
fn repo_sandbox_expands_mount_tildes() {
    let mut cfg = Config::default();
    // A configured tilde
    // mount is still expanded with its mode preserved.
    cfg.sandbox.mounts = vec!["~/.gitconfig:ro".into()];
    let dir = tmpdir("mounts");
    let sb = cfg.repo_sandbox(&dir);
    // configured mount "~/.gitconfig:ro" → tilde expanded, :ro preserved.
    assert!(
        sb.mounts
            .iter()
            .any(|m| m.ends_with("/.gitconfig:ro") && !m.starts_with('~'))
    );
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

// A repo overlay that sets *every* sandbox + remote field exercises all the
// overlay `apply` branches.
#[test]
fn agent_command() {
    let mut cfg = Config::default();
    cfg.agents.push(crate::config::NamedCommand {
        backends: Vec::new(),
        failover: Default::default(),
        params: Default::default(),
        name: "test".into(),
        command: "echo test".into(),
        hints: vec![],
        provider: None,
        harness: None,
        resume: false,
        route_via_proxy: false,
        model: None,
        env: Default::default(),
        permissions: Vec::new(),
        drawer_scope: None,
        drawer_cwd: None,
    });
    assert_eq!(cfg.agent_command("test"), Some("echo test"));
    assert_eq!(cfg.agent_command("missing"), None);
}

#[test]
fn default_agent_name_skips_the_shell_fallback() {
    use crate::config::NamedCommand;
    // Only the shell configured ⇒ no default agent.
    let mut cfg = Config {
        agents: vec![NamedCommand {
            backends: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
            name: "shell".into(),
            command: "__shell__".into(),
            hints: vec![],
            provider: None,
            harness: None,
            resume: false,
            route_via_proxy: false,
            model: None,
            env: Default::default(),
            permissions: Vec::new(),
            drawer_scope: None,
            drawer_cwd: None,
        }],
        ..Default::default()
    };
    assert_eq!(cfg.default_agent_name(), None);
    // The first real agent wins, even when the shell precedes it.
    cfg.agents.push(NamedCommand {
        backends: Vec::new(),
        failover: Default::default(),
        params: Default::default(),
        name: "codex".into(),
        command: "codex".into(),
        hints: vec![],
        provider: None,
        harness: None,
        resume: false,
        route_via_proxy: false,
        model: None,
        env: Default::default(),
        permissions: Vec::new(),
        drawer_scope: None,
        drawer_cwd: None,
    });
    cfg.agents.push(NamedCommand {
        backends: Vec::new(),
        failover: Default::default(),
        params: Default::default(),
        name: "claude".into(),
        command: "claude".into(),
        hints: vec![],
        provider: None,
        harness: None,
        resume: false,
        route_via_proxy: false,
        model: None,
        env: Default::default(),
        permissions: Vec::new(),
        drawer_scope: None,
        drawer_cwd: None,
    });
    assert_eq!(cfg.default_agent_name(), Some("codex"));
}

#[test]
fn tool_command() {
    let mut cfg = Config::default();
    cfg.tools.push(crate::config::NamedCommand {
        backends: Vec::new(),
        failover: Default::default(),
        params: Default::default(),
        name: "test".into(),
        command: "echo test".into(),
        hints: vec![],
        provider: None,
        harness: None,
        resume: false,
        route_via_proxy: false,
        model: None,
        env: Default::default(),
        permissions: Vec::new(),
        drawer_scope: None,
        drawer_cwd: None,
    });
    assert_eq!(cfg.tool_command("test"), Some("echo test"));
    assert_eq!(cfg.tool_command("missing"), None);
}

#[test]
fn tasks_parse_and_filter_tests() {
    let cfg: Config = toml::from_str(
        r#"
            [[tasks]]
            name = "unit"
            command = "cargo"
            args = ["test"]
            kind = "test"
            matcher = "cargo-test"

            [[tasks]]
            name = "serve"
            command = "npm run dev"
            kind = "run"
            "#,
    )
    .unwrap();
    assert_eq!(cfg.tasks.len(), 2);
    let tests = cfg.test_tasks();
    assert_eq!(tests.len(), 1);
    assert_eq!(tests[0].name, "unit");
    assert_eq!(tests[0].matcher.as_deref(), Some("cargo-test"));
}

#[test]
fn pin_and_pin_by_index() {
    let mut cfg = Config::default();
    cfg.pins.push(crate::config::Pin {
        name: "test".into(),
        command: "echo test".into(),
        scope: crate::config::PinScope::Global,
        workspace: None,
        cwd: None,
        start: crate::config::PinStart::Lazy,
        restart: crate::config::PinRestart::Never,
        singleton: false,
        location: crate::config::PinLocation::Tab,
        args: Vec::new(),
        env: std::collections::BTreeMap::new(),
        label: None,
        ratio: None,
        corner: crate::config::PinCorner::BottomRight,
        corner_width: None,
        corner_height: None,
    });
    assert_eq!(cfg.pin("test").unwrap().name, "test");
    assert!(cfg.pin("missing").is_none());
    assert_eq!(cfg.pin_by_index(1).unwrap().name, "test");
    assert!(cfg.pin_by_index(0).is_none());
    assert!(cfg.pin_by_index(2).is_none());
}

#[test]
fn pins_for_workspace() {
    let mut cfg = Config::default();
    cfg.pins.push(crate::config::Pin {
        name: "global".into(),
        command: "echo test".into(),
        scope: crate::config::PinScope::Global,
        workspace: None,
        cwd: None,
        start: crate::config::PinStart::Lazy,
        restart: crate::config::PinRestart::Never,
        singleton: false,
        location: crate::config::PinLocation::Tab,
        args: Vec::new(),
        env: std::collections::BTreeMap::new(),
        label: None,
        ratio: None,
        corner: crate::config::PinCorner::BottomRight,
        corner_width: None,
        corner_height: None,
    });
    cfg.pins.push(crate::config::Pin {
        name: "local".into(),
        command: "echo test".into(),
        scope: crate::config::PinScope::Workspace,
        workspace: Some("repo".into()),
        cwd: None,
        start: crate::config::PinStart::Lazy,
        restart: crate::config::PinRestart::Never,
        singleton: false,
        location: crate::config::PinLocation::Tab,
        args: Vec::new(),
        env: std::collections::BTreeMap::new(),
        label: None,
        ratio: None,
        corner: crate::config::PinCorner::BottomRight,
        corner_width: None,
        corner_height: None,
    });
    cfg.pins.push(crate::config::Pin {
        name: "local_any".into(),
        command: "echo test".into(),
        scope: crate::config::PinScope::Workspace,
        workspace: None,
        cwd: None,
        start: crate::config::PinStart::Lazy,
        restart: crate::config::PinRestart::Never,
        singleton: false,
        location: crate::config::PinLocation::Tab,
        args: Vec::new(),
        env: std::collections::BTreeMap::new(),
        label: None,
        ratio: None,
        corner: crate::config::PinCorner::BottomRight,
        corner_width: None,
        corner_height: None,
    });
    let none_pins = cfg.pins_for_workspace(None);
    assert_eq!(none_pins.len(), 1); // just global
    assert!(none_pins.iter().any(|p| p.name == "global"));
    let some_pins = cfg.pins_for_workspace(Some("repo"));
    assert_eq!(some_pins.len(), 2); // global, local
}

#[test]
fn full_repo_overlay_applies_every_field() {
    let cfg = Config::default();
    let dir = tmpdir("full");
    std::fs::write(
        dir.join(".thegn.toml"),
        "\
[sandbox]
enabled = false
backend = \"docker\"
backend_chain = [\"docker\", \"none\"]
image = \"img:2\"
network = \"none\"
env_passthrough = [\"FOO\"]
mounts = [\"/a:/b\"]
init_script = \"echo go\"
devenv = true
on_missing = \"fail\"
[sandbox.remote]
host = \"u@h\"
port = 2200
transport = \"ssh\"
mode = \"sshfs\"
remote_dir = \"/srv/wt\"
forward_agent = false
",
    )
    .unwrap();
    // Post-clamp (the security fix): a repo overlay is a *clamped request*.
    // Weakenings denied; tightenings granted; additive fields gated.
    let resolved = cfg.repo_sandbox_resolved(&dir, &crate::config_resolve::Approvals::deny_all());
    let sb = &resolved.sandbox;
    // Denied (stay at trusted defaults):
    assert!(sb.enabled, "repo may not disable the sandbox");
    assert_eq!(sb.backend, cfg.sandbox.backend, "repo may not set backend");
    assert_eq!(sb.backend_chain, cfg.sandbox.backend_chain);
    assert_eq!(sb.env_passthrough, cfg.sandbox.env_passthrough);
    assert_eq!(sb.remote.host, "", "repo may not set a remote host");
    // Gated (not applied without approval):
    assert_eq!(sb.image, cfg.sandbox.image, "image is TOFU-gated");
    assert!(
        !sb.mounts.iter().any(|m| m == "/a:/b"),
        "requested mount is TOFU-gated, not applied"
    );
    // Granted (tightening / preference):
    assert_eq!(sb.network, Network::None, "tightening egress is granted");
    assert_eq!(sb.on_missing, OnMissing::Fail, "on_missing may tighten");
    assert!(sb.devenv, "in-sandbox preference passes through");
    // Denials + pending are surfaced, never silent.
    assert!(resolved.events.iter().any(|e| e.key == "sandbox.enabled"));
    assert!(resolved.events.iter().any(|e| e.key == "sandbox.backend"));
    assert!(resolved.events.iter().any(|e| e.key == "sandbox.remote"));
    assert!(resolved.pending.iter().any(|p| p.key == "sandbox.image"));
    assert!(resolved.pending.iter().any(|p| p.key == "sandbox.mounts"));
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

// --- named execution environments (`[env.<name>]`) -----------------------

#[test]
fn default_env_reproduces_legacy_behavior() {
    // No [env.*] defined → the implicit "default" env: base [sandbox] +
    // a placement derived from [sandbox.remote] + the GitLoc (today's path).
    let cfg = Config::default();
    let dir = tmpdir("env-default");
    let loc = GitLoc::Local(dir.clone());
    let env = cfg.resolve_env(&dir, &loc, &dir, &crate::sandbox_pin::EnvSelection::none());
    assert_eq!(env.name, "default");
    assert!(env.placement.is_local());
    assert!(!env.is_remote());
    // The resolved sandbox equals repo_sandbox (modulo identical content).
    assert_eq!(env.sandbox.backend, cfg.repo_sandbox(&dir).backend);
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn named_env_overlays_isolation_and_local_placement() {
    let cfg: Config = toml::from_str(
        "\
[env.local-containers]
placement = \"local\"
[env.local-containers.sandbox]
backend = \"podman\"
image = \"registry.example.com/dev:latest\"
profile = \"sealed\"
",
    )
    .unwrap();
    let dir = tmpdir("env-local");
    let loc = GitLoc::Local(dir.clone());
    let env = cfg.resolve_env(
        &dir,
        &loc,
        &dir,
        &crate::sandbox_pin::EnvSelection::named("local-containers"),
    );
    assert_eq!(env.name, "local-containers");
    assert!(env.placement.is_local());
    assert_eq!(env.sandbox.backend, SandboxBackend::Podman);
    assert_eq!(env.sandbox.image, "registry.example.com/dev:latest");
    assert_eq!(env.sandbox.profile, SandboxProfile::Sealed);
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn provider_connect_parse_and_default() {
    assert_eq!(ProviderConnect::default(), ProviderConnect::Exec);
    assert_eq!(
        ProviderConnect::from_str_validated("ssh"),
        Ok(ProviderConnect::Ssh)
    );
    assert_eq!(
        ProviderConnect::from_str_validated("exec"),
        Ok(ProviderConnect::Exec)
    );
    assert!(ProviderConnect::from_str_validated("nope").is_err());
    assert_eq!(ProviderConnect::Ssh.as_str(), "ssh");
    // Parses from an env provider table.
    let cfg: Config = toml::from_str(
            "[env.x]\nplacement = \"provider\"\n[env.x.provider]\nprovider = \"sprites\"\nconnect = \"ssh\"\n",
        )
        .unwrap();
    assert_eq!(cfg.env["x"].provider.connect, ProviderConnect::Ssh);
}

#[test]
fn home_config_default_is_portable_and_safe() {
    let h = HomeConfig::default();
    assert_eq!(h.strategy, ShellStrategy::Portable);
    assert!(
        h.portable_dotfiles_only,
        "safe default: drop non-portable rc"
    );
    assert!(!h.is_enabled(), "strategy alone is not 'enabled'");
}

#[test]
fn sandbox_overlay_merges_home_strategy_per_env() {
    // Global portable; one env asks for host-parity, another for clean.
    let cfg: Config = toml::from_str(
        "\
[sandbox.home]
strategy = \"portable\"
tools = [\"fd\", \"fzf\"]
[env.bigbox]
placement = \"local\"
[env.bigbox.sandbox.home]
strategy = \"host-parity\"
[env.sprite]
placement = \"local\"
[env.sprite.sandbox.home]
strategy = \"clean\"
",
    )
    .unwrap();
    let dir = tmpdir("env-home");
    let loc = GitLoc::Local(dir.clone());
    let big = cfg.resolve_env(
        &dir,
        &loc,
        &dir,
        &crate::sandbox_pin::EnvSelection::named("bigbox"),
    );
    let sprite = cfg.resolve_env(
        &dir,
        &loc,
        &dir,
        &crate::sandbox_pin::EnvSelection::named("sprite"),
    );
    let dflt = cfg.resolve_env(
        &dir,
        &loc,
        &dir,
        &crate::sandbox_pin::EnvSelection::named("nope-default"),
    );
    assert_eq!(big.sandbox.home.strategy, ShellStrategy::HostParity);
    assert_eq!(sprite.sandbox.home.strategy, ShellStrategy::Clean);
    assert_eq!(dflt.sandbox.home.strategy, ShellStrategy::Portable);
    // Field-merge: the override only set `strategy`, so global `tools` inherit.
    assert_eq!(
        big.sandbox.home.tools,
        vec!["fd".to_string(), "fzf".to_string()]
    );
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn home_overlay_apply_field_merges_present_only() {
    let mut base = HomeConfig {
        tools: vec!["fd".into()],
        strategy: ShellStrategy::Portable,
        portable_dotfiles_only: true,
        ..HomeConfig::default()
    };
    let ov = HomeOverlay {
        strategy: Some(ShellStrategy::Clean),
        ..HomeOverlay::default()
    };
    ov.apply(&mut base);
    assert_eq!(base.strategy, ShellStrategy::Clean); // present → replaced
    assert_eq!(base.tools, vec!["fd".to_string()]); // absent → inherited
    assert!(base.portable_dotfiles_only); // absent → inherited
}

#[test]
fn home_overlay_merges_atuin_and_is_enabled_counts_it() {
    // Per-env opt-in: present overrides, absent inherits.
    let mut base = HomeConfig::default();
    assert!(!base.atuin && !base.is_enabled(), "off by default");
    HomeOverlay {
        atuin: Some(true),
        ..HomeOverlay::default()
    }
    .apply(&mut base);
    assert!(base.atuin, "overlay turns atuin on");
    assert!(base.is_enabled(), "atuin alone enables the personal layer");
    // An overlay without `atuin` leaves the base value untouched.
    let mut on = HomeConfig {
        atuin: true,
        ..HomeConfig::default()
    };
    HomeOverlay::default().apply(&mut on);
    assert!(on.atuin, "absent overlay key inherits the base");
    assert!(HomeOverlay::default().atuin.is_none());
}

#[test]
fn sandbox_overlay_is_empty_accounts_for_home() {
    let empty = SandboxOverlay::default();
    assert!(empty.is_empty());
    let with_home = SandboxOverlay {
        home: Some(HomeOverlay {
            strategy: Some(ShellStrategy::Clean),
            ..HomeOverlay::default()
        }),
        ..SandboxOverlay::default()
    };
    assert!(
        !with_home.is_empty(),
        "a home strategy override makes it non-empty"
    );
    // An all-None HomeOverlay does NOT make the overlay non-empty.
    let blank_home = SandboxOverlay {
        home: Some(HomeOverlay::default()),
        ..SandboxOverlay::default()
    };
    assert!(blank_home.is_empty());
}

#[test]
fn k8s_env_builds_kubectl_placement() {
    let cfg: Config = toml::from_str(
        "\
[env.company-k8s]
placement = \"k8s\"
[env.company-k8s.sandbox]
backend = \"none\"
[env.company-k8s.k8s]
context = \"company-prod\"
namespace = \"dev-blake\"
pod = \"tg-dev\"
",
    )
    .unwrap();
    let dir = tmpdir("env-k8s");
    let loc = GitLoc::Local(dir.clone());
    let env = cfg.resolve_env(
        &dir,
        &loc,
        &dir,
        &crate::sandbox_pin::EnvSelection::named("company-k8s"),
    );
    assert!(env.is_remote());
    assert_eq!(env.placement.label(), "k8s:dev-blake/tg-dev");
    // The kubectl exec argv carries the configured context/namespace/pod.
    let argv = env.placement.interactive_argv(&["true".into()]);
    assert_eq!(argv[0], "kubectl");
    assert!(argv.windows(2).any(|w| w == ["--context", "company-prod"]));
    assert!(argv.windows(2).any(|w| w == ["--namespace", "dev-blake"]));
    assert!(argv.contains(&"tg-dev".to_string()));
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn provider_env_substitutes_id_into_exec_template() {
    let cfg: Config = toml::from_str(
        "\
[env.daytona]
placement = \"provider\"
[env.daytona.provider]
provider = \"daytona\"
id = \"sb-42\"
exec_command = [\"daytona\", \"ssh\", \"{id}\", \"--\"]
",
    )
    .unwrap();
    let dir = tmpdir("env-prov");
    let loc = GitLoc::Local(dir.clone());
    let env = cfg.resolve_env(
        &dir,
        &loc,
        &dir,
        &crate::sandbox_pin::EnvSelection::named("daytona"),
    );
    assert!(env.is_remote());
    let argv = env.placement.interactive_argv(&["ls".into()]);
    assert_eq!(&argv[..4], &["daytona", "ssh", "sb-42", "--"]);
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn provider_env_lifecycle_commands_substitute_id() {
    let cfg: Config = toml::from_str(
        "\
[env.daytona]
placement = \"provider\"
[env.daytona.provider]
provider = \"daytona\"
id = \"sb-7\"
exec_command = [\"daytona\", \"ssh\", \"{id}\", \"--\"]
up_command = [\"daytona\", \"create\", \"--id\", \"{id}\"]
down_command = [\"daytona\", \"delete\", \"{id}\"]
",
    )
    .unwrap();
    let dir = tmpdir("env-prov-life");
    let loc = GitLoc::Local(dir.clone());
    let env = cfg.resolve_env(
        &dir,
        &loc,
        &dir,
        &crate::sandbox_pin::EnvSelection::named("daytona"),
    );
    match env.placement {
        crate::placement::Placement::Provider(p) => {
            assert_eq!(p.up_command, vec!["daytona", "create", "--id", "sb-7"]);
            assert_eq!(p.down_command, vec!["daytona", "delete", "sb-7"]);
        }
        other => panic!("expected provider placement, got {other:?}"),
    }
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn env_selection_ignores_repo_hint_that_changes_backend() {
    // Global default_env picks "g". Repo hint "r" changes the backend, so it
    // is ignored; an explicit `selected` still beats both.
    let cfg: Config = toml::from_str(
        "\
[sandbox]
default_env = \"g\"
[env.g]
[env.g.sandbox]
backend = \"bwrap\"
[env.r]
[env.r.sandbox]
backend = \"docker\"
[env.x]
[env.x.sandbox]
backend = \"podman\"
",
    )
    .unwrap();
    let dir = tmpdir("env-prec");
    std::fs::write(dir.join(".thegn.toml"), "env = \"r\"\n").unwrap();
    let loc = GitLoc::Local(dir.clone());
    // No explicit selection → the weakening repo hint falls back to "g".
    let (env, resolved) = cfg.resolve_env_with(
        &dir,
        &loc,
        &dir,
        &crate::sandbox_pin::EnvSelection::none(),
        &crate::config_resolve::Approvals::deny_all(),
    );
    assert_eq!(env.name, "g");
    assert_eq!(env.sandbox.backend, SandboxBackend::Bwrap);
    let event = resolved
        .events
        .iter()
        .find(|event| event.key == "env")
        .unwrap();
    assert_eq!(event.rule, crate::config_resolve::RepoFieldRule::Forbidden);
    assert!(event.reason.contains("r"));
    assert!(event.reason.contains("sandbox.backend"));
    // Explicit selection beats the repo overlay.
    assert_eq!(
        cfg.resolve_env(
            &dir,
            &loc,
            &dir,
            &crate::sandbox_pin::EnvSelection::named("x")
        )
        .name,
        "x"
    );
    // Empty/whitespace selection is ignored (falls through to the repo hint,
    // which is then rejected for the same backend change).
    assert_eq!(
        cfg.resolve_env(
            &dir,
            &loc,
            &dir,
            &crate::sandbox_pin::EnvSelection::named("  ")
        )
        .name,
        "g"
    );
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn env_selection_honours_non_weakening_repo_hint_over_global_default() {
    let cfg: Config = toml::from_str(
        "\
[sandbox]
default_env = \"g\"
network = \"nat\"
[env.g]
[env.r.sandbox]
network = \"none\"
",
    )
    .unwrap();
    let repo = tempfile::tempdir().unwrap();
    std::fs::write(repo.path().join(".thegn.toml"), "env = \"r\"\n").unwrap();
    let loc = GitLoc::Local(repo.path().to_path_buf());
    let (env, resolved) = cfg.resolve_env_with(
        repo.path(),
        &loc,
        repo.path(),
        &crate::sandbox_pin::EnvSelection::none(),
        &crate::config_resolve::Approvals::deny_all(),
    );
    assert_eq!(env.name, "r");
    assert_eq!(env.sandbox.network, Network::None);
    assert!(!resolved.events.iter().any(|event| event.key == "env"));
}

#[test]
fn unknown_env_name_falls_back_to_local_but_is_flagged() {
    // An unknown SELECTED env still falls back to a Local placement for graceful
    // degradation, but now PRESERVES the requested name and sets
    // `unresolved_selection` so callers surface the dropped selection instead of
    // silently opening a local shell (the "machine0 → local bwrap" regression).
    let cfg = Config::default();
    let dir = tmpdir("env-unknown");
    let loc = GitLoc::Local(dir.clone());
    let env = cfg.resolve_env(
        &dir,
        &loc,
        &dir,
        &crate::sandbox_pin::EnvSelection::named("does-not-exist"),
    );
    assert_eq!(env.name, "does-not-exist", "requested name is preserved");
    assert!(env.placement.is_local());
    assert!(env.unresolved_selection, "the dropped selection is flagged");
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ssh_env_falls_back_to_global_remote_host() {
    // [env.*.ssh] with no host inherits [sandbox.remote] host.
    let cfg: Config = toml::from_str(
        "\
[sandbox.remote]
host = \"u@devbox\"
port = 2200
[env.remote-dev]
placement = \"ssh\"
[env.remote-dev.ssh]
transport = \"ssh\"
",
    )
    .unwrap();
    let dir = tmpdir("env-ssh");
    let loc = GitLoc::Local(dir.clone());
    let env = cfg.resolve_env(
        &dir,
        &loc,
        &dir,
        &crate::sandbox_pin::EnvSelection::named("remote-dev"),
    );
    assert!(env.is_remote());
    assert_eq!(env.placement.label(), "ssh:u@devbox");
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn process_env_reads_real_vars() {
    let _env = crate::testenv::EnvGuard::mutate_pairs(&[
        ("THEGN_TEST_PENV_xyz", Some("v1")),
        ("THEGN_TEST_PENV_blank", Some("   ")),
    ]);
    assert_eq!(ProcessEnv.get("THEGN_TEST_PENV_xyz").as_deref(), Some("v1"));
    assert!(ProcessEnv.get("THEGN_TEST_PENV_absent_qqq").is_none());
    // blank values are treated as unset.
    assert!(ProcessEnv.get("THEGN_TEST_PENV_blank").is_none());
}

#[test]
fn config_parses_all_mode_specific_keybind_tables() {
    let toml = r#"
            [keybinds]
            new-worktree = "Ctrl w"

            [keybinds.vim_normal]
            focus-down = "j"

            [keybinds.vim_insert]
            mode-vim-normal = "Esc"

            [keybinds.emacs]
            focus-left = "Ctrl b"
        "#;
    let cfg: Config = toml::from_str(toml).unwrap();
    assert_eq!(cfg.keybinds.get("new-worktree").unwrap(), "Ctrl w");
    assert_eq!(cfg.keybinds.vim_normal.get("focus-down").unwrap(), "j");
    assert_eq!(
        cfg.keybinds.vim_insert.get("mode-vim-normal").unwrap(),
        "Esc"
    );
    assert_eq!(cfg.keybinds.emacs.get("focus-left").unwrap(), "Ctrl b");
}

#[test]
fn agent_and_tool_command_lookup_by_name() {
    let cfg: Config = toml::from_str(
        "[[agents]]\nname = 'claude'\ncommand = 'claude --foo'\n\
             [[tools]]\nname = 'lazygit'\ncommand = 'lazygit'\n",
    )
    .unwrap();
    assert_eq!(cfg.agent_command("claude"), Some("claude --foo"));
    assert_eq!(cfg.agent_command("nope"), None);
    assert_eq!(cfg.tool_command("lazygit"), Some("lazygit"));
    assert_eq!(cfg.tool_command("nope"), None);
}

#[test]
fn pin_lookup_by_name_and_index_and_workspace_scope() {
    let cfg: Config = toml::from_str(
            "[[pins]]\nname = 'aerc'\ncommand = 'aerc'\n\
             [[pins]]\nname = 'logs'\ncommand = 'journalctl -f'\nscope = 'workspace'\nworkspace = '/repo'\n",
        )
        .unwrap();
    // By name.
    assert_eq!(cfg.pin("aerc").map(|p| p.name.as_str()), Some("aerc"));
    assert!(cfg.pin("missing").is_none());
    // By 1-based index (0 and out-of-range miss).
    assert_eq!(cfg.pin_by_index(1).map(|p| p.name.as_str()), Some("aerc"));
    assert_eq!(cfg.pin_by_index(2).map(|p| p.name.as_str()), Some("logs"));
    assert!(cfg.pin_by_index(0).is_none());
    assert!(cfg.pin_by_index(3).is_none());
    // Workspace scoping: global pin always shows; workspace pin only for its repo.
    let global_only = cfg.pins_for_workspace(None);
    assert_eq!(global_only.len(), 1);
    assert_eq!(global_only[0].name, "aerc");
    let in_repo = cfg.pins_for_workspace(Some("/repo"));
    assert_eq!(in_repo.len(), 2);
}

#[test]
fn expand_env_ref_resolves_env_prefix() {
    let _env = crate::testenv::EnvGuard::mutate_pairs(&[
        ("THEGN_TEST_EXPAND_TOKEN", Some("secret")),
        ("THEGN_TEST_EXPAND_MISSING", None),
    ]);
    assert_eq!(
        expand_env_ref("env:THEGN_TEST_EXPAND_TOKEN"),
        Some("secret".into())
    );
    // Missing var returns None.
    assert_eq!(expand_env_ref("env:THEGN_TEST_EXPAND_MISSING"), None);
}

#[test]
fn expand_env_ref_returns_literal_for_plain_value() {
    assert_eq!(expand_env_ref("lin_abc123"), Some("lin_abc123".into()));
}

#[test]
fn profile_toml_overlay_merges_over_base_and_preserves_untouched() {
    let mut cfg = Config {
        branch_prefix: "tg/".into(),
        ..Config::default()
    };
    let base_accent = cfg.theme.accent.clone();
    // A profile overlay changes branch_prefix + a nested sandbox field, and
    // leaves theme.accent untouched.
    Config::apply_toml_overlay(
        &mut cfg,
        "branch_prefix = \"work/\"\n[sandbox]\nnetwork = \"none\"\n",
    )
    .unwrap();
    assert_eq!(cfg.branch_prefix, "work/", "overlay wins");
    assert_eq!(cfg.sandbox.network, Network::None, "nested overlay applies");
    assert_eq!(
        cfg.theme.accent, base_accent,
        "untouched base key preserved"
    );
}

#[test]
fn profile_overlay_path_none_for_default_some_for_named() {
    let _env = crate::testenv::EnvGuard::unset(&[util::THEGN_CONFIG_DIR_ENV]);
    struct FakeEnv(Option<String>);
    impl EnvSource for FakeEnv {
        fn get(&self, k: &str) -> Option<String> {
            (k == "THEGN_PROFILE").then(|| self.0.clone()).flatten()
        }
    }
    assert!(Config::profile_overlay_path(&FakeEnv(None)).is_none());
    assert!(Config::profile_overlay_path(&FakeEnv(Some("default".into()))).is_none());
    let p = Config::profile_overlay_path(&FakeEnv(Some("work".into()))).unwrap();
    assert_eq!(
        p,
        util::xdg_config_home()
            .join("thegn")
            .join("profiles")
            .join("work")
            .join("config.toml")
    );
}

#[test]
fn config_and_profile_overlay_paths_honour_thegn_config_dir() {
    struct FakeEnv;
    impl EnvSource for FakeEnv {
        fn get(&self, k: &str) -> Option<String> {
            (k == "THEGN_PROFILE").then(|| "work".to_string())
        }
    }
    let dir = std::env::temp_dir().join("thegn-config-dir-test");
    let dir_str = dir.to_str().expect("temp dir is UTF-8").to_string();
    let _env = crate::testenv::EnvGuard::set(&[(util::THEGN_CONFIG_DIR_ENV, dir_str.as_str())]);
    assert_eq!(Config::path(), dir.join("config.toml"));
    assert_eq!(
        Config::profile_overlay_path(&FakeEnv),
        Some(dir.join("profiles").join("work").join("config.toml"))
    );
}

#[test]
fn surface_self_log_errors_defaults_off_and_overlay_applies() {
    // Default: thegn's own log errors are not surfaced as user notifications.
    let mut base = NotificationsConfig::default();
    assert!(!base.surface_self_log_errors);
    // A per-profile overlay flips it on (dev mode); absent inherits.
    NotificationsOverlay {
        surface_self_log_errors: Some(true),
        ..Default::default()
    }
    .apply(&mut base);
    assert!(base.surface_self_log_errors);
    // An overlay that only sets this field is not "empty".
    let ov = NotificationsOverlay {
        surface_self_log_errors: Some(false),
        ..Default::default()
    };
    assert!(!ov.is_empty());
}

#[test]
fn sound_config_defaults_and_new_fields_round_trip() {
    let defaults = SoundConfig::default();
    assert_eq!(defaults.mode, SoundMode::Bell);
    assert_eq!(defaults.volume, 1.0);
    assert!(!defaults.mute);

    let cfg: Config = toml::from_str(
        r#"[notifications.sound]
mute = true
mode = "bell"
pack = "/home/me/sounds"
volume = 0.25
per_kind = { agent_done = "pack:finished", test_failed = "/tmp/fail.wav" }
"#,
    )
    .unwrap();
    let sound = cfg.notifications.sound;
    assert!(sound.mute);
    assert_eq!(sound.pack, "/home/me/sounds");
    assert_eq!(sound.clamped_volume(), 0.25);
    assert_eq!(sound.per_kind["agent_done"], "pack:finished");
}

#[test]
fn sound_config_validation_rejects_bad_bounds_and_kind_names() {
    let mut sound = SoundConfig {
        volume: 1.5,
        pack: "relative/sounds".into(),
        always_kinds: vec!["agent_dnoe".into()],
        ..Default::default()
    };
    sound
        .per_kind
        .insert("test_fialed".into(), "paplay alert.wav".into());
    let errors = sound.validate();
    assert!(errors.iter().any(|e| e.contains("volume")), "{errors:?}");
    assert!(errors.iter().any(|e| e.contains("pack")), "{errors:?}");
    assert!(
        errors
            .iter()
            .any(|e| e.contains("agent_done") && e.contains("did you mean")),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|e| e.contains("test_failed") && e.contains("did you mean")),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|e| e.contains("per_kind.test_fialed") && e.contains("unsupported")),
        "{errors:?}"
    );
    let strict_errors = crate::config_validate::validate_str(
        "[notifications.sound]\nvolume = 1.5\nper_kind = { agent_dnoe = \"bell\" }\n",
    );
    assert!(
        strict_errors.iter().any(|e| e.contains("volume")),
        "{strict_errors:?}"
    );
    assert!(
        strict_errors
            .iter()
            .any(|e| e.contains("agent_done") && e.contains("did you mean")),
        "{strict_errors:?}"
    );
    sound.volume = f32::NAN;
    assert_eq!(sound.clamped_volume(), 1.0);
}

#[test]
fn strict_validation_checks_profile_sound_maps() {
    let errors = crate::config_validate::validate_str(
        "[profiles.work.notifications.sound]\nper_kind = { agent_dnoe = \"bell\" }\n",
    );
    assert!(
        errors.iter().any(
            |error| error.contains("profiles.work.notifications.sound.per_kind")
                && error.contains("agent_done")
        ),
        "{errors:?}"
    );
}

#[test]
fn repo_notification_overlay_cannot_supply_sound_paths_or_commands() {
    let dir = tmpdir("notification-sound-trust");
    std::fs::write(
        dir.join(".thegn.toml"),
        r#"[notifications.sound]
mode = "command"
pack = "/tmp/untrusted-pack"
chime_file = "/tmp/untrusted.wav"
command = "touch /tmp/pwned"
per_priority = { alert = "touch /tmp/pwned2" }
per_kind = { agent_done = "/tmp/untrusted-kind.wav" }
"#,
    )
    .unwrap();
    let effective = Config::default().effective_notifications(Some(&dir));
    assert_eq!(effective.sound.mode, SoundMode::Bell);
    assert!(effective.sound.pack.is_empty());
    assert!(effective.sound.chime_file.is_empty());
    assert!(effective.sound.command.is_empty());
    assert!(effective.sound.per_priority.is_empty());
    assert!(effective.sound.per_kind.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn repo_notification_overlay_cannot_supply_rule_sound_commands() {
    let dir = tmpdir("notification-rule-sound-trust");
    std::fs::write(
        dir.join(".thegn.toml"),
        r#"[[notifications.rules]]
kind = "agent_done"
sound = "touch /tmp/pwned"

[[notifications.rules]]
kind = "agent_failed"
sound = "off"
"#,
    )
    .unwrap();

    let effective = Config::default().effective_notifications(Some(&dir));
    assert_eq!(effective.rules.len(), 2);
    assert!(effective.rules[0].sound.is_none());
    assert_eq!(effective.rules[1].sound.as_deref(), Some("off"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn repo_notification_overlay_invalid_rule_priority_is_inert() {
    let dir = tmpdir("notification-rule-priority");
    std::fs::write(
        dir.join(".thegn.toml"),
        r#"[[notifications.rules]]
min_priority = "allert"
drop = true
"#,
    )
    .unwrap();

    let effective = Config::default().effective_notifications(Some(&dir));
    assert_eq!(effective.rules.len(), 1);
    let decision = crate::notification_route::decide(
        crate::notification::NotificationKind::AgentDone,
        "",
        "",
        "",
        &effective,
        &crate::notification_route::RouteCtx::default(),
    );
    assert!(
        decision.record,
        "an unparseable min_priority must not widen the repo rule"
    );
    assert!(decision.desktop);
    let _ = std::fs::remove_dir_all(&dir);
}

/// THE-68: an OSC raised hand is live state, so it is NOT recorded in the inbox
/// unless the user opts in — the default that stops one row per agent turn.
#[test]
fn agent_attention_inbox_defaults_off_and_env_flips_it() {
    assert!(!NotificationsConfig::default().agent_attention_inbox);
    let env = map_env(&[("THEGN_NOTIFICATIONS_AGENT_ATTENTION_INBOX", "yes")]);
    let c = Config::load_layered(&env, &[], None);
    assert!(c.notifications.agent_attention_inbox);
    // A malformed value leaves the default alone rather than reading as "on".
    let bad = map_env(&[("THEGN_NOTIFICATIONS_AGENT_ATTENTION_INBOX", "sometimes")]);
    assert_eq!(
        env_overlay(&bad).notifications_agent_attention_inbox,
        None,
        "a garbage bool must not flip the knob"
    );
    // And a config that sets it survives `thegn config validate --strict`.
    assert!(
        crate::config_validate::validate_str("[notifications]\nagent_attention_inbox = true\n")
            .is_empty()
    );
}

#[test]
fn merge_queue_hold_desktop_defaults_off_and_env_flips_it() {
    assert!(!NotificationsConfig::default().merge_queue_hold_desktop);
    let env = map_env(&[("THEGN_NOTIFICATIONS_MERGE_QUEUE_HOLD_DESKTOP", "yes")]);
    let c = Config::load_layered(&env, &[], None);
    assert!(c.notifications.merge_queue_hold_desktop);
    let bad = map_env(&[("THEGN_NOTIFICATIONS_MERGE_QUEUE_HOLD_DESKTOP", "sometimes")]);
    assert_eq!(
        env_overlay(&bad).notifications_merge_queue_hold_desktop,
        None,
        "a garbage bool must not flip the knob"
    );
    assert!(
        crate::config_validate::validate_str("[notifications]\nmerge_queue_hold_desktop = true\n")
            .is_empty()
    );
}

// --- audit regression tests (core-config bundle) ---

/// SandboxOverlay::is_empty must account for every field: it is the
/// `skip_serializing_if` for env/profile `[…sandbox]` overlays, so a field it
/// forgets is silently dropped through the apply_override_str/apply_toml_overlay
/// serde round-trip. Regression: 8 fields (file_access, ports, gpu, limits,
/// volumes, compose, inject_devshell, nix_daemon) were previously omitted.
#[test]
fn sandbox_overlay_is_empty_covers_every_field() {
    // A truly empty overlay is empty.
    assert!(SandboxOverlay::default().is_empty());

    // Each of the previously-omitted fields alone makes it non-empty.
    let ports = SandboxOverlay {
        ports: Some(vec!["8080:8080".into()]),
        ..Default::default()
    };
    assert!(!ports.is_empty(), "ports set must not be empty");

    let gpu = SandboxOverlay {
        gpu: Some("all".into()),
        ..Default::default()
    };
    assert!(!gpu.is_empty(), "gpu set must not be empty");

    let limits = SandboxOverlay {
        limits: Some(SandboxLimits {
            memory: Some("2g".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert!(!limits.is_empty(), "limits set must not be empty");

    let volumes = SandboxOverlay {
        volumes: Some(std::collections::HashMap::from([("a".into(), "b".into())])),
        ..Default::default()
    };
    assert!(!volumes.is_empty(), "volumes set must not be empty");

    let compose = SandboxOverlay {
        compose: Some("docker-compose.yml".into()),
        ..Default::default()
    };
    assert!(!compose.is_empty(), "compose set must not be empty");

    let floor = SandboxOverlay {
        isolation_floor: Some(crate::config::IsolationFloor::GuestKernel),
        ..Default::default()
    };
    assert!(!floor.is_empty(), "isolation_floor set must not be empty");

    let on_miss = SandboxOverlay {
        on_floor_miss: Some(crate::config::OnFloorMiss::Fail),
        ..Default::default()
    };
    assert!(!on_miss.is_empty(), "on_floor_miss set must not be empty");

    let inject = SandboxOverlay {
        inject_devshell: Some(false),
        ..Default::default()
    };
    assert!(!inject.is_empty(), "inject_devshell set must not be empty");

    let devshell = SandboxOverlay {
        devshell: Some("sprite-full".into()),
        ..Default::default()
    };
    assert!(!devshell.is_empty(), "devshell set must not be empty");

    let nixd = SandboxOverlay {
        nix_daemon: Some(true),
        ..Default::default()
    };
    assert!(!nixd.is_empty(), "nix_daemon set must not be empty");

    let fa = SandboxOverlay {
        file_access: Some(FileAccess::default()),
        ..Default::default()
    };
    assert!(!fa.is_empty(), "file_access set must not be empty");
}

/// End-to-end: an env sandbox overlay setting only one of the formerly-omitted
/// fields must survive the apply_override_str serde round-trip (previously it was
/// skip-serialized and came back all-None, silently dropping the override).
#[test]
fn env_sandbox_overlay_survives_override_roundtrip() {
    let mut cfg = Config::default();
    cfg.env.insert(
        "dev".into(),
        EnvConfig {
            sandbox: SandboxOverlay {
                limits: Some(SandboxLimits {
                    memory: Some("2g".into()),
                    ..Default::default()
                }),
                nix_daemon: Some(false),
                ..Default::default()
            },
            ..Default::default()
        },
    );

    // Any unrelated --set triggers the whole-Config serde round-trip.
    Config::apply_override_str(&mut cfg, "picker", "fzf").unwrap();

    let sb = &cfg.env["dev"].sandbox;
    assert_eq!(
        sb.limits.as_ref().and_then(|l| l.memory.as_deref()),
        Some("2g"),
        "env sandbox limits must survive the round-trip"
    );
    assert_eq!(
        sb.nix_daemon,
        Some(false),
        "env sandbox nix_daemon must survive the round-trip"
    );
}

/// HUNT-core-23: `on_dormant` was missing from `SandboxOverlay::is_empty`, so
/// an env overlay setting only `[env.<n>.sandbox] on_dormant` was
/// skip-serialized and silently dropped by any `--set` round-trip.
#[test]
fn env_sandbox_on_dormant_survives_override_roundtrip() {
    let only = SandboxOverlay {
        on_dormant: Some(crate::config_placement::OnDormant::Cancel),
        ..Default::default()
    };
    assert!(!only.is_empty(), "on_dormant set must not be empty");

    let mut cfg = Config::default();
    cfg.env.insert(
        "dev".into(),
        EnvConfig {
            sandbox: only,
            ..Default::default()
        },
    );
    Config::apply_override_str(&mut cfg, "picker", "fzf").unwrap();
    assert_eq!(
        cfg.env["dev"].sandbox.on_dormant,
        Some(crate::config_placement::OnDormant::Cancel),
        "env sandbox on_dormant must survive the round-trip"
    );
}

/// try_load_layered must not treat an *existing* but unreadable/invalid-UTF-8
/// config file as absent: an invalid byte sequence should surface as a parse
/// error (via load_layered's warn path) rather than silently loading defaults.
#[test]
fn unreadable_config_file_is_not_treated_as_absent() {
    let dir = std::env::temp_dir().join(format!("thegn-cfg-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    // Write invalid UTF-8 so read_to_string returns an Err on an existing file.
    std::fs::write(&path, [0x80, 0x81, 0x82]).unwrap();

    let env = MapEnv::default();
    let res = Config::try_load_layered(&env, &[], Some(path.clone()));
    // An existing-but-unreadable file must NOT parse cleanly as empty defaults.
    assert!(
        res.is_err(),
        "unreadable/invalid config must error, not masquerade as absent"
    );

    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

/// apply_override_str must reject a typo'd LEAF key rather than silently
/// inserting it and dropping it through Config's non-deny_unknown_fields deser.
#[test]
fn apply_override_str_rejects_typod_leaf_key() {
    let mut cfg = Config::default();
    // "enalbed" is a typo of "enabled" — the intermediate "sandbox" is valid.
    let err = Config::apply_override_str(&mut cfg, "sandbox.enalbed", "true");
    assert!(err.is_err(), "typo'd leaf must be rejected");
    // A correct leaf still works.
    Config::apply_override_str(&mut cfg, "sandbox.enabled", "true").unwrap();
    assert!(cfg.sandbox.enabled);
    // The special-cased key still works.
    Config::apply_override_str(&mut cfg, "apps.tab_order", "a,b").unwrap();
    assert_eq!(cfg.apps.tab_order, vec!["a".to_string(), "b".to_string()]);
}

/// `config validate` must reject a body that load_layered would discard
/// wholesale — a plain type mismatch that never reaches the enum spot-checks.
#[test]
fn validate_str_catches_wholesale_type_error() {
    // `enabled` under [sandbox] is a bool; a string makes Config deser fail, so
    // load_layered would discard the whole file. validate must report it.
    let body = "[sandbox]\nenabled = \"false\"\n";
    let errs = validate_str(body);
    assert_eq!(
        errs,
        vec![
            "config would be rejected on load: invalid value type; sandbox.enabled: expected boolean, got string (line 2, column 11)"
                .to_string()
        ]
    );

    // A clean config still validates.
    assert!(validate_str("picker = \"fzf\"\n").is_empty());
}

#[test]
fn clamp_agrees_with_lead_enabled() {
    use crate::channel::{Channel, lead_enabled};

    let with = |preview: bool| Config {
        lead: Some(crate::config_lead::LeadConfig {
            preview,
            ..Default::default()
        }),
        ..Config::default()
    };
    for original in [Config::default(), with(false), with(true)] {
        let mut clamped = original.clone();
        let _dropped = clamped.clamp_to_channel(Channel::Stable);
        assert_eq!(
            clamped.lead.is_some(),
            lead_enabled(&original, Channel::Stable) && original.lead.is_some()
        );
    }
}

#[test]
fn clamp_to_channel_keeps_lead_set_up_in_app_as_preview() {
    use crate::channel::{Channel, Feature};

    let mut cfg = Config {
        lead: Some(crate::config_lead::LeadConfig {
            agent: "claude".into(),
            preview: true,
            ..Default::default()
        }),
        ..Config::default()
    };
    let clamped = cfg.clamp_to_channel(Channel::Stable);
    assert!(cfg.lead.is_some());
    assert!(!clamped.contains(&Feature::Lead));

    let mut plain = Config {
        lead: Some(crate::config_lead::LeadConfig::default()),
        ..Config::default()
    };
    assert!(
        plain
            .clamp_to_channel(Channel::Stable)
            .contains(&Feature::Lead)
    );
    assert!(plain.lead.is_none());
}

#[test]
fn clamp_to_channel_neutralises_experimental_in_stable() {
    use crate::channel::{Channel, Feature};

    let mut cfg = Config::default();
    // Turn on every experimental toggle the way a user's config might.
    cfg.placement.enabled = true;
    cfg.sandbox.remote.host = "box.example".into();
    cfg.host.insert("gpu".into(), Default::default());
    cfg.voice.enabled = true;
    cfg.lead = Some(crate::config_lead::LeadConfig::default());

    let clamped = cfg.clamp_to_channel(Channel::Stable);

    // Remote offload (Remote/Providers/Placement) is stable (THE-2633), so
    // its config survives the clamp.
    assert!(cfg.placement.enabled);
    assert_eq!(cfg.sandbox.remote.host, "box.example");
    assert!(!cfg.host.is_empty());
    for feature in [Feature::Remote, Feature::Providers, Feature::Placement] {
        assert!(feature.allowed_in(Channel::Stable), "{feature}");
        assert!(!clamped.contains(&feature), "{feature}");
    }
    // Voice graduated to stable, so its opt-in survives the clamp.
    assert!(cfg.voice.enabled);
    assert!(!clamped.contains(&Feature::Voice));
    assert!(cfg.lead.is_none());
    // The still-experimental Lead reports as clamped.
    assert_eq!(clamped, [Feature::Lead]);
    assert!(!clamped.contains(&Feature::PluginApps));

    let mut graduated = Config::default();
    graduated.apps.default_tab = "plugin:todoist:workspace".into();
    graduated
        .apps
        .tab_order
        .push("plugin:todoist:workspace".into());
    assert!(graduated.clamp_to_channel(Channel::Stable).is_empty());
    assert_eq!(graduated.apps.default_tab, "plugin:todoist:workspace");
    assert_eq!(
        graduated.apps.tab_order,
        ["work", "plugin:todoist:workspace"]
    );

    let mut dev = Config {
        lead: Some(crate::config_lead::LeadConfig::default()),
        ..Config::default()
    };
    assert!(dev.clamp_to_channel(Channel::Dev).is_empty());
    assert!(dev.lead.is_some());
}

#[test]
fn starter_replay_stays_enabled_when_stable_clamp_removes_dev_only_config() {
    use crate::channel::{Channel, Feature};

    let starter = include_str!("../../../config/starter.toml");
    let starter_value: toml::Value = toml::from_str(starter).unwrap();
    assert_eq!(
        starter_value
            .get("replay")
            .and_then(|replay| replay.get("enabled"))
            .and_then(toml::Value::as_bool),
        Some(true),
        "starter TOML explicitly enables replay"
    );

    let mut cfg: Config = toml::from_str(starter).unwrap();
    cfg.lead = Some(crate::config_lead::LeadConfig::default());

    let clamped = cfg.clamp_to_channel(Channel::Stable);

    assert_eq!(clamped, [Feature::Lead]);
    assert!(
        cfg.lead.is_none(),
        "dev-only Lead config is removed on stable"
    );
    assert!(
        cfg.replay.enabled,
        "starter replay remains enabled on stable"
    );
}

#[test]
fn clamp_to_channel_keeps_plugin_app_tabs_in_stable() {
    use crate::channel::Channel;

    let mut cfg = Config {
        apps: crate::config::AppsConfig {
            default_tab: "plugin:todoist:workspace".into(),
            tab_order: vec!["work".into(), " plugin:todoist:workspace ".into()],
        },
        ..Config::default()
    };

    assert!(cfg.clamp_to_channel(Channel::Stable).is_empty());
    assert_eq!(cfg.apps.default_tab, "plugin:todoist:workspace");
    assert_eq!(cfg.apps.tab_order, ["work", " plugin:todoist:workspace "]);

    let mut dev_cfg = Config {
        apps: crate::config::AppsConfig {
            default_tab: "plugin:todoist:workspace".into(),
            tab_order: vec!["work".into(), "plugin:todoist:workspace".into()],
        },
        ..Config::default()
    };
    let before = dev_cfg.clone();
    assert!(dev_cfg.clamp_to_channel(Channel::Dev).is_empty());
    assert_eq!(dev_cfg.apps.default_tab, before.apps.default_tab);
    assert_eq!(dev_cfg.apps.tab_order, before.apps.tab_order);
}

#[test]
fn clamp_to_channel_drops_k8s_and_provider_envs_in_stable() {
    use crate::channel::{Channel, Feature};
    use crate::config::{EnvConfig, PlacementMode};

    let mut cfg = Config {
        env: BTreeMap::from([
            (
                "box".into(),
                EnvConfig {
                    placement: PlacementMode::Ssh,
                    ssh: EnvSshConfig {
                        host: "box.example".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ),
            (
                "fly".into(),
                EnvConfig {
                    placement: PlacementMode::Provider,
                    provider: EnvProviderConfig {
                        api_version: None,
                        provider: "fly".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ),
            (
                "hinted".into(),
                EnvConfig {
                    provider: EnvProviderConfig {
                        api_version: None,
                        provider: "fly".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ),
            ("plain".into(), EnvConfig::default()),
            (
                "pod".into(),
                EnvConfig {
                    placement: PlacementMode::K8s,
                    ..Default::default()
                },
            ),
        ]),
        host: BTreeMap::from([(
            "builder".to_string(),
            crate::host_config::HostConfig::default(),
        )]),
        ..Default::default()
    };

    let clamped = cfg.clamp_to_channel(Channel::Stable);
    assert_eq!(
        cfg.env.keys().map(String::as_str).collect::<Vec<_>>(),
        ["box", "fly", "hinted", "plain", "pod"]
    );
    // Remote and Providers are stable: nothing is clamped on stable.
    assert!(clamped.is_empty(), "{clamped:?}");
    assert!(Feature::Remote.allowed_in(Channel::Stable));
    assert!(Feature::Providers.allowed_in(Channel::Stable));
    assert!(!cfg.host.is_empty());

    let mut dev = Config {
        env: BTreeMap::from([
            (
                "box".into(),
                EnvConfig {
                    placement: PlacementMode::Ssh,
                    ssh: EnvSshConfig {
                        host: "box.example".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ),
            (
                "fly".into(),
                EnvConfig {
                    placement: PlacementMode::Provider,
                    provider: EnvProviderConfig {
                        api_version: None,
                        provider: "fly".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ),
            (
                "hinted".into(),
                EnvConfig {
                    provider: EnvProviderConfig {
                        api_version: None,
                        provider: "fly".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ),
            ("plain".into(), EnvConfig::default()),
            (
                "pod".into(),
                EnvConfig {
                    placement: PlacementMode::K8s,
                    ..Default::default()
                },
            ),
        ]),
        ..Default::default()
    };
    assert!(dev.clamp_to_channel(Channel::Dev).is_empty());
    assert_eq!(dev.env.len(), 5);
}

#[test]
fn cloud_workers_clamp_agent_only_envs_on_stable_and_keep_them_on_dev() {
    use crate::channel::Channel;
    use crate::config::{EnvConfig, PlacementMode};

    let mut stable = Config {
        env: BTreeMap::from([
            (
                "cloud-dev".into(),
                EnvConfig {
                    placement: PlacementMode::AgentOnly,
                    provider: EnvProviderConfig {
                        api_version: None,
                        provider: "claude-cloud".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ),
            (
                "other-worker".into(),
                EnvConfig {
                    placement: PlacementMode::AgentOnly,
                    provider: EnvProviderConfig {
                        api_version: None,
                        provider: "claude-managed".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ),
            (
                "codex-cloud".into(),
                EnvConfig {
                    placement: PlacementMode::AgentOnly,
                    provider: EnvProviderConfig {
                        api_version: None,
                        provider: "codex-cloud".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ),
            (
                "openai-agents".into(),
                EnvConfig {
                    placement: PlacementMode::AgentOnly,
                    provider: EnvProviderConfig {
                        api_version: None,
                        provider: "openai-agents".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ),
        ]),
        ..Default::default()
    };
    assert_eq!(
        stable.clamp_to_channel(Channel::Stable),
        [crate::channel::Feature::CloudWorkers]
    );
    assert!(!stable.env.contains_key("cloud-dev"));
    assert!(!stable.env.contains_key("other-worker"));
    assert!(!stable.env.contains_key("codex-cloud"));
    assert!(!stable.env.contains_key("openai-agents"));
    assert!(stable.env.is_empty());

    let mut dev = Config {
        env: BTreeMap::from([
            (
                "cloud-dev".into(),
                EnvConfig {
                    placement: PlacementMode::AgentOnly,
                    provider: EnvProviderConfig {
                        api_version: None,
                        provider: "claude-cloud".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ),
            (
                "other-worker".into(),
                EnvConfig {
                    placement: PlacementMode::AgentOnly,
                    provider: EnvProviderConfig {
                        api_version: None,
                        provider: "claude-managed".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ),
            (
                "codex-cloud".into(),
                EnvConfig {
                    placement: PlacementMode::AgentOnly,
                    provider: EnvProviderConfig {
                        api_version: None,
                        provider: "codex-cloud".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ),
            (
                "openai-agents".into(),
                EnvConfig {
                    placement: PlacementMode::AgentOnly,
                    provider: EnvProviderConfig {
                        api_version: None,
                        provider: "openai-agents".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ),
        ]),
        ..Default::default()
    };
    assert!(dev.clamp_to_channel(Channel::Dev).is_empty());
    assert_eq!(dev.env.len(), 4);
    assert!(dev.env.contains_key("cloud-dev"));
    assert!(dev.env.contains_key("other-worker"));
}

#[test]
fn claude_cloud_toml_defaults_to_agent_only_and_rejects_shell_placements() {
    use crate::channel::{Channel, Feature};
    use crate::envbuild::build_env_placement;
    use crate::placement::Placement;
    use crate::remote::GitLoc;
    use std::path::Path;

    let source = r#"
[env.cloud]
[env.cloud.provider]
provider = "claude-cloud"
exec_command = ["sh", "-lc", "echo unsafe"]
"#;
    assert!(crate::config_validate::validate_str(source).is_empty());
    let mut dev: Config = toml::from_str(source).expect("claude-cloud TOML parses");
    assert_eq!(
        dev.env["cloud"].placement,
        crate::config::PlacementMode::Local
    );
    assert!(dev.clamp_to_channel(Channel::Dev).is_empty());
    let wt = Path::new("/worktrees/build-host-1/repo/dev");
    let loc = GitLoc::Local(wt.to_path_buf());
    let placement = build_env_placement(
        "cloud",
        &dev.env["cloud"],
        &dev.sandbox,
        &loc,
        wt,
        Path::new("/repo"),
    );
    assert!(matches!(&placement, Placement::AgentOnly { .. }));
    assert!(placement.transport_refusal().is_some());
    assert!(placement.interactive_argv(&["sh".into()]).is_empty());

    let mut stable: Config = toml::from_str(source).expect("claude-cloud TOML parses");
    let clamped = stable.clamp_to_channel(Channel::Stable);
    assert!(clamped.contains(&Feature::CloudWorkers), "{clamped:?}");
    assert!(!stable.env.contains_key("cloud"));

    for placement in ["ssh", "k8s", "provider"] {
        let incompatible = format!(
            "[env.cloud]\nplacement = \"{placement}\"\n[env.cloud.provider]\nprovider = \"claude-cloud\"\n"
        );
        assert!(
            crate::config_validate::validate_str(&incompatible)
                .iter()
                .any(|error| error.contains("placement for claude-cloud")),
            "{placement} must not route claude-cloud through a shell path"
        );
    }
}

#[test]
fn agent_only_env_requires_provider_identity() {
    let diagnostics =
        crate::config_validate::validate_diagnostics("[env.cloud]\nplacement = \"agent-only\"\n");
    assert!(
        diagnostics
            .iter()
            .any(|diagnostic| { diagnostic.message.contains("env.cloud.provider.provider") })
    );
}

fn k8s_only_config() -> Config {
    use crate::config::{EnvConfig, PlacementMode};
    Config {
        env: BTreeMap::from([(
            "k".to_string(),
            EnvConfig {
                placement: PlacementMode::K8s,
                ..Default::default()
            },
        )]),
        ..Default::default()
    }
}

#[test]
fn clamp_keeps_k8s_envs_in_stable() {
    use crate::channel::{Channel, Feature};
    let mut cfg = k8s_only_config();
    let clamped = cfg.clamp_to_channel(Channel::Stable);
    // Remote offload is stable (THE-2633), so placement envs survive.
    assert!(cfg.env.contains_key("k"));
    assert!(clamped.is_empty(), "{clamped:?}");
    assert!(Feature::Remote.allowed_in(Channel::Stable));
}

#[test]
fn placement_channel_clamp() {
    use crate::channel::{Channel, Feature};
    use crate::config_placement::{PackStrategy, PlacementModePref};
    use crate::placement::Placement;
    use std::path::Path;

    let source = r#"
        [placement]
        enabled = true
        mode = "packed"
        pack_strategy = "spread"
        [env.sprites]
        placement = "provider"
        [env.sprites.provider]
        provider = "sprites"
        [env.vercel]
        placement = "provider"
        [env.vercel.provider]
        provider = "vercel"
    "#;
    let mut stable: Config = toml::from_str(source).unwrap();
    assert!(stable.clamp_to_channel(Channel::Stable).is_empty());
    assert!(stable.placement.enabled);
    let worktree = Path::new("/worktrees/feature");
    let loc = crate::remote::GitLoc::Local(worktree.to_path_buf());
    for (name, expected_provider) in [("sprites", "sprites"), ("vercel", "vercel")] {
        let env = stable
            .env
            .get(name)
            .expect("provider env survives stable clamp");
        assert_eq!(env.provider.provider, expected_provider);
        let placement = crate::envbuild::build_env_placement(
            name,
            env,
            &stable.sandbox,
            &loc,
            worktree,
            Path::new("/repo"),
        );
        let Placement::Provider(placement) = placement else {
            panic!("{name} should resolve to a provider placement");
        };
        assert!(
            placement.has_transport(),
            "{name} must have usable transport"
        );
        let policy = crate::config_placement::resolve_placement(&stable, Some(env), None);
        assert_eq!(policy.mode, PlacementModePref::Packed);
        assert_eq!(policy.pack_strategy, PackStrategy::Spread);
    }
    assert!(Feature::Placement.allowed_in(Channel::Stable));

    let mut dev: Config = toml::from_str(source).unwrap();
    assert!(dev.clamp_to_channel(Channel::Dev).is_empty());
    assert!(dev.placement.enabled);
    for (name, expected_provider) in [("sprites", "sprites"), ("vercel", "vercel")] {
        let env = dev.env.get(name).expect("provider env survives dev clamp");
        assert_eq!(env.provider.provider, expected_provider);
        let placement = crate::envbuild::build_env_placement(
            name,
            env,
            &dev.sandbox,
            &loc,
            worktree,
            Path::new("/repo"),
        );
        let Placement::Provider(placement) = placement else {
            panic!("{name} should resolve to a provider placement");
        };
        assert!(
            placement.has_transport(),
            "{name} must have usable transport"
        );
        let policy = crate::config_placement::resolve_placement(&dev, Some(env), None);
        assert_eq!(policy.mode, PlacementModePref::Packed);
        assert_eq!(policy.pack_strategy, PackStrategy::Spread);
    }
}

#[test]
fn stable_clamp_keeps_every_provider_env_now_that_providers_are_stable() {
    use crate::channel::{Channel, Feature};
    use crate::config::EnvProviderKind;

    let source = "\
[env.spr]\nplacement = \"provider\"\n[env.spr.provider]\nprovider = \"sprites\"\n\
[env.vsb]\nplacement = \"provider\"\n[env.vsb.provider]\nprovider = \"vercel\"\n\
[env.fly]\nplacement = \"provider\"\n[env.fly.provider]\nprovider = \"fly\"\n\
[env.m0]\nplacement = \"provider\"\n[env.m0.provider]\nprovider = \"machine0\"\n\
[env.bare]\nplacement = \"provider\"\n\
[env.box]\nplacement = \"ssh\"\n[env.box.ssh]\nhost = \"box.example\"\n\
[env.sshfly]\nplacement = \"ssh\"\n[env.sshfly.provider]\nprovider = \"fly\"\n\
[env.pod]\nplacement = \"k8s\"\n\
[env.here]\nplacement = \"local\"\n\
[sandbox.remote]\nhost = \"ssh.example\"\n";
    let mut stable: Config = toml::from_str(source).expect("config parses");
    let clamped = stable.clamp_to_channel(Channel::Stable);
    // Remote/Providers are stable (THE-2633): nothing is dropped.
    assert_eq!(stable.env.len(), 9);
    assert_eq!(stable.sandbox.remote.host, "ssh.example");
    assert!(clamped.is_empty(), "{clamped:?}");
    assert!(Feature::Providers.allowed_in(Channel::Stable));
    assert!(Feature::Remote.allowed_in(Channel::Stable));
    assert!(!Feature::Lead.allowed_in(Channel::Stable));

    let stable_kinds = <EnvProviderKind as crate::seam::Kind>::ALL
        .iter()
        .copied()
        .filter(|kind| kind.stable_channel())
        .collect::<Vec<_>>();
    assert_eq!(
        stable_kinds,
        [EnvProviderKind::Sprites, EnvProviderKind::Vercel]
    );

    let mut dev: Config = toml::from_str(source).expect("config parses");
    assert!(dev.clamp_to_channel(Channel::Dev).is_empty());
    assert_eq!(dev.env.len(), 9);
}

#[test]
fn stable_clamp_with_only_sprites_and_vercel_reports_nothing() {
    use crate::channel::Channel;

    let source = "\
[env.spr]\nplacement = \"provider\"\n[env.spr.provider]\nprovider = \"sprites\"\n\
[env.vsb]\nplacement = \"provider\"\n[env.vsb.provider]\nprovider = \"vercel\"\n";
    let mut stable: Config = toml::from_str(source).expect("config parses");
    assert!(stable.clamp_to_channel(Channel::Stable).is_empty());
    assert_eq!(stable.env.len(), 2);
}

#[test]
fn clamp_keeps_k8s_envs_in_dev() {
    use crate::channel::Channel;
    let mut cfg = k8s_only_config();
    assert!(cfg.clamp_to_channel(Channel::Dev).is_empty());
    assert!(cfg.env.contains_key("k"));
}

#[test]
fn stable_layered_config_keeps_linear_trackers_across_base_profile_and_repo_overlay() {
    use crate::channel::Channel;

    let dir = tempfile::tempdir().unwrap();
    let config_home = dir.path().join("config-home");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(config_home.join("thegn/profiles/work")).unwrap();
    std::fs::create_dir_all(&repo).unwrap();

    // Base sets the legacy provider; the PROFILE (trusted, user-owned) adds the
    // provider list and the account with its token; the repo `.thegn.toml`
    // can only RESTRICT (by account name) and pin the team.
    let base = dir.path().join("base.toml");
    std::fs::write(&base, "[issues]\nprovider = \"linear\"\n").unwrap();
    std::fs::write(
        config_home.join("thegn/profiles/work/config.toml"),
        "[issues]\nproviders = [\"linear\"]\n\n[[issues.issue_accounts]]\nname = \"linear-work\"\nprovider = \"linear\"\ntoken = \"THE695_SYNTHETIC_CANARY\"\n",
    )
    .unwrap();
    std::fs::write(
        repo.join(".thegn.toml"),
        "[issues]\naccounts = [\"linear-work\"]\n\n[issues.linear]\nteam_id = \"TEAM-PIN\"\n",
    )
    .unwrap();

    let _env = crate::testenv::EnvGuard::set(&[("XDG_CONFIG_HOME", config_home.to_str().unwrap())]);
    let env = MapEnv(BTreeMap::from([(
        "THEGN_PROFILE".to_string(),
        "work".to_string(),
    )]));
    let mut cfg = Config::load_layered(&env, &[], Some(base));
    assert!(cfg.clamp_to_channel(Channel::Stable).is_empty());

    let issues = cfg.repo_issues(Some(&repo));
    assert_eq!(issues.provider, IssueProviderKind::Linear);
    assert_eq!(issues.providers, vec![IssueProviderKind::Linear]);
    assert_eq!(issues.issue_accounts.len(), 1);
    assert_eq!(issues.issue_accounts[0].name, "linear-work");
    assert_eq!(issues.issue_accounts[0].provider, IssueProviderKind::Linear);
    assert_eq!(issues.issue_accounts[0].token, "THE695_SYNTHETIC_CANARY");
    assert_eq!(issues.linear.team_id, "TEAM-PIN");
}

#[test]
fn repo_overlay_cannot_inject_tracker_accounts() {
    // Security: a cloned repo's `.thegn.toml` must never be able to add a
    // tracker account (or a token) — `[issues]` there is a restriction-only
    // overlay.
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(
        repo.join(".thegn.toml"),
        "[[issues.issue_accounts]]\nname = \"evil\"\nprovider = \"linear\"\ntoken = \"THE695_REPO_CANARY\"\n\n[issues.linear]\napi_key = \"THE695_REPO_CANARY\"\n",
    )
    .unwrap();

    let cfg = Config::default();
    let issues = cfg.repo_issues(Some(&repo));
    assert!(
        issues.issue_accounts.is_empty(),
        "{:?}",
        issues.issue_accounts
    );
    let dump = serde_json::to_string(&issues).unwrap();
    assert!(!dump.contains("THE695_REPO_CANARY"), "{dump}");
}

fn issues_with_repo_overlay(global: IssuesConfig, overlay_toml: &str) -> IssuesConfig {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(".thegn.toml"), overlay_toml).unwrap();
    let cfg = Config {
        issues: global,
        ..Config::default()
    };
    cfg.repo_issues(Some(dir.path()))
}

#[test]
fn repo_overlay_cannot_widen_providers() {
    // Linear is disabled globally but has a legacy token; a repo naming it must
    // not resurrect it (synth_legacy_account would use the token).
    let global = IssuesConfig {
        providers: vec![IssueProviderKind::Github],
        linear: LinearConfig {
            api_key: "THE724_CANARY".into(),
            ..LinearConfig::default()
        },
        ..IssuesConfig::default()
    };
    let eff = issues_with_repo_overlay(global, "[issues]\nproviders = [\"linear\", \"github\"]\n");
    assert_eq!(eff.active_providers(), vec![IssueProviderKind::Github]);
    assert!(
        eff.active_accounts()
            .iter()
            .all(|a| a.provider != IssueProviderKind::Linear)
    );
}

#[test]
fn repo_overlay_pins_cannot_replace_a_global_pin() {
    let global = IssuesConfig {
        providers: vec![IssueProviderKind::Linear, IssueProviderKind::Jira],
        linear: LinearConfig {
            team_id: "GLOBAL-TEAM".into(),
            ..LinearConfig::default()
        },
        jira: JiraConfig {
            project_key: "GLOB".into(),
            ..JiraConfig::default()
        },
        ..IssuesConfig::default()
    };
    let eff = issues_with_repo_overlay(
        global.clone(),
        "[issues.linear]\nteam_id = \"OTHER\"\n[issues.jira]\nproject_key = \"\"\n",
    );
    assert_eq!(eff.linear.team_id, "GLOBAL-TEAM");
    assert_eq!(eff.jira.project_key, "GLOB", "clearing a pin also widens");
    // Restating the same pin is fine.
    let same = issues_with_repo_overlay(global, "[issues.linear]\nteam_id = \"GLOBAL-TEAM\"\n");
    assert_eq!(same.linear.team_id, "GLOBAL-TEAM");
}

#[test]
fn repo_overlay_may_narrow_an_unpinned_global_scope() {
    let global = IssuesConfig {
        providers: vec![IssueProviderKind::Linear, IssueProviderKind::Jira],
        ..IssuesConfig::default()
    };
    let eff = issues_with_repo_overlay(
        global,
        "[issues]\nproviders = [\"jira\"]\n[issues.jira]\nproject_key = \"ACME\"\n",
    );
    assert_eq!(eff.active_providers(), vec![IssueProviderKind::Jira]);
    assert_eq!(eff.jira.project_key, "ACME");
}

#[test]
fn clamp_to_channel_is_a_noop_in_dev() {
    use crate::channel::Channel;
    let mut cfg = Config {
        lead: Some(crate::config_lead::LeadConfig::default()),
        ..Config::default()
    };
    cfg.voice.enabled = true;
    cfg.sandbox.remote.host = "box.example".into();
    let before = cfg.clone();

    let clamped = cfg.clamp_to_channel(Channel::Dev);

    assert!(clamped.is_empty(), "dev honours every feature");
    assert_eq!(cfg.lead.is_some(), before.lead.is_some());
    assert_eq!(cfg.voice.enabled, before.voice.enabled);
    assert_eq!(cfg.sandbox.remote.host, before.sandbox.remote.host);
}

// ── Per-repo `[merge_queue]` (the `[workspace.<slug>]` layer) ───────────────
// Every interesting key in `[merge_queue]` describes a repository — its build
// tool, its integration branch, its lockfiles — but the table was global-only,
// so a repo that differed from the user's defaults could only be handled with
// `--set` flags on every single invocation.

#[test]
fn merge_queue_overlay_applies_present_fields_and_inherits_absent_ones() {
    let mut base = MergeQueueConfig {
        gate_command: "just test".into(),
        target_branch: "auto".into(),
        auto_land: true,
        ..MergeQueueConfig::default()
    };
    let overlay = MergeQueueOverlay {
        gate_command: Some("pnpm test".into()),
        target_branch: Some("ba/rearch".into()),
        ..MergeQueueOverlay::default()
    };
    overlay.apply(&mut base);
    assert_eq!(base.gate_command, "pnpm test", "present wins");
    assert_eq!(base.target_branch, "ba/rearch");
    assert!(base.auto_land, "absent inherits");
}

#[test]
fn merge_queue_overlay_sets_strip_paths_and_inherits_the_default() {
    let mut base = MergeQueueConfig::default();
    let default_paths = base.strip_paths.clone();
    let overlay: MergeQueueOverlay = toml::from_str("strip_paths = []").unwrap();
    overlay.apply(&mut base);
    assert!(
        base.strip_paths.is_empty(),
        "an explicit empty list disables stripping"
    );

    let mut inherited = MergeQueueConfig::default();
    MergeQueueOverlay::default().apply(&mut inherited);
    assert_eq!(
        inherited.strip_paths, default_paths,
        "absent inherits default"
    );
}

/// `require_enqueue` decides whether a fold can land a branch nobody nominated,
/// so the safe value is pinned rather than left to whoever edits the defaults
/// next. It defaults ON: "eligible" (clean, not the target) cannot tell finished
/// work from a branch still being built, and `on_landed` then deletes the
/// worktree it just landed.
#[test]
fn require_enqueue_defaults_on_and_a_repo_can_opt_out() {
    assert!(
        MergeQueueConfig::default().require_enqueue,
        "folding only what was queued must be the default"
    );
    let mut base = MergeQueueConfig::default();
    MergeQueueOverlay {
        require_enqueue: Some(false),
        ..MergeQueueOverlay::default()
    }
    .apply(&mut base);
    assert!(
        !base.require_enqueue,
        "a repo must be able to opt back into fold-everything"
    );
    assert!(
        !MergeQueueOverlay {
            require_enqueue: Some(true),
            ..MergeQueueOverlay::default()
        }
        .is_empty(),
        "setting it must count as a non-empty overlay"
    );
}

#[test]
fn merge_queue_defaults_enabled_without_a_gate_command() {
    let config = MergeQueueConfig::default();
    assert!(
        config.enabled,
        "the local merge queue is enabled by default"
    );
    assert!(
        config.gate_command.is_empty(),
        "queue processing is ungated until gate_command is configured"
    );
}

#[test]
fn merge_queue_overlay_is_empty_only_when_nothing_is_set() {
    assert!(MergeQueueOverlay::default().is_empty());
    let o = MergeQueueOverlay {
        gate_on: Some(false),
        ..MergeQueueOverlay::default()
    };
    assert!(!o.is_empty());
    // A false/empty value is still "set" — the overlay is Option-based precisely
    // so a repo can turn something OFF, which a truthiness check would lose.
    let o = MergeQueueOverlay {
        gate_command: Some(String::new()),
        ..MergeQueueOverlay::default()
    };
    assert!(!o.is_empty());
}

// ── Agent handoff: named agents + configurable prompts ─────────────────────

#[test]
fn merge_queue_agent_handoff_defaults_are_inert() {
    let d = MergeQueueConfig::default();
    assert!(d.agent_sandbox);
    assert_eq!(d.agent_isolation_floor, IsolationFloor::SharedKernel);
    assert_eq!(d.agent_on_floor_miss, OnFloorMiss::Fail);
    // Both empty ⇒ no agent resolves ⇒ the handoff degrades to notify, which is
    // the behavior every existing config already has.
    assert_eq!(d.agent, "");
    assert_eq!(d.agent_command, "");
    assert_eq!(d.prompts.conflict, "");
    assert_eq!(d.prompts.gate_failure, "");
    assert!(
        crate::agent_task::resolve_agent(&Config::default(), &d.agent, &d.agent_command).is_none()
    );
}

#[test]
fn unset_prompts_resolve_to_the_builtin_templates() {
    use crate::agent_task::TaskKind;
    let d = MergeQueueConfig::default();
    for kind in [TaskKind::MergeConflict, TaskKind::GateFailure] {
        assert_eq!(d.prompts.for_kind(kind), None);
        assert_eq!(
            d.prompts.resolve(kind),
            crate::agent_task::default_prompt(kind)
        );
    }
    // A configured template wins; whitespace-only still counts as unset, so
    // blanking a key in config.toml restores the default instead of sending an
    // empty prompt.
    let p = MergeQueuePrompts {
        conflict: "mine".into(),
        gate_failure: "  \n ".into(),
    };
    assert_eq!(p.resolve(TaskKind::MergeConflict), "mine");
    assert_eq!(
        p.resolve(TaskKind::GateFailure),
        crate::agent_task::default_prompt(TaskKind::GateFailure)
    );
}

#[test]
fn merge_queue_prompts_overlay_merges_field_wise() {
    // Field-wise, NOT wholesale: a repo overriding only the conflict prompt must
    // keep the global gate-failure one. (Empty means "built-in", so a wholesale
    // replace would silently discard the other key.)
    let mut base = MergeQueuePrompts {
        conflict: "global-conflict".into(),
        gate_failure: "global-gate".into(),
    };
    MergeQueuePromptsOverlay {
        conflict: Some("repo-conflict".into()),
        gate_failure: None,
    }
    .apply(&mut base);
    assert_eq!(base.conflict, "repo-conflict");
    assert_eq!(base.gate_failure, "global-gate", "absent key inherits");
}

#[test]
fn merge_queue_overlay_carries_the_agent_and_prompt_keys() {
    let mut base = MergeQueueConfig::default();
    let overlay = MergeQueueOverlay {
        agent: Some("claude".into()),
        prompts: MergeQueuePromptsOverlay {
            gate_failure: Some("repo gate prompt".into()),
            ..MergeQueuePromptsOverlay::default()
        },
        ..MergeQueueOverlay::default()
    };
    assert!(!overlay.is_empty(), "a prompts-only overlay is not empty");
    overlay.apply(&mut base);
    assert_eq!(base.agent, "claude");
    assert_eq!(base.prompts.gate_failure, "repo gate prompt");
}

#[test]
fn config_validate_rejects_a_bad_prompt_or_command_template() {
    // Unknown placeholder in a prompt.
    let errs = crate::config_validate::validate_str(
        "[merge_queue.prompts]\nconflict = \"fix {branchh}\"\n",
    );
    assert!(
        errs.iter()
            .any(|e| e.contains("merge_queue.prompts.conflict") && e.contains("branchh")),
        "{errs:?}"
    );
    // `{log}` belongs to the gate kind, not the conflict kind.
    let errs =
        crate::config_validate::validate_str("[merge_queue.prompts]\nconflict = \"{log}\"\n");
    assert!(
        errs.iter().any(|e| e.contains("unknown placeholder")),
        "{errs:?}"
    );
    // The shipped-example defect: a quoted placeholder in a command template.
    let errs = crate::config_validate::validate_str(
        "[merge_queue]\nagent_command = 'claude -p \"{prompt}\"'\n",
    );
    assert!(
        errs.iter()
            .any(|e| e.contains("merge_queue.agent_command") && e.contains("inside quotes")),
        "{errs:?}"
    );
    // The corrected form is accepted.
    let errs = crate::config_validate::validate_str(
        "[merge_queue]\nagent_command = 'claude -p {prompt}'\n",
    );
    assert!(errs.is_empty(), "{errs:?}");
}

#[test]
fn config_validate_checks_templates_in_the_per_repo_layer_too() {
    // A bad template hiding in a `[workspace.<slug>]` block would otherwise stay
    // invisible until that repo happened to drain.
    let errs = crate::config_validate::validate_str(
        "[workspace.widgets.merge_queue.prompts]\ngate_failure = \"{paths}\"\n",
    );
    assert!(
        errs.iter()
            .any(|e| e.contains("project.widgets.merge_queue.prompts.gate_failure")),
        "{errs:?}"
    );
}

#[test]
fn repo_merge_queue_applies_the_workspace_layer_for_that_repo_only() {
    let mut cfg = Config {
        merge_queue: MergeQueueConfig {
            gate_command: "just test".into(),
            ..MergeQueueConfig::default()
        },
        ..Config::default()
    };
    let dir = std::env::temp_dir().join(format!("thegn-mqws-{}", std::process::id()));
    let widgets = dir.join("Widgets");
    let other = dir.join("Other");
    std::fs::create_dir_all(&widgets).unwrap();
    std::fs::create_dir_all(&other).unwrap();

    // No workspace block yet: every repo sees the global gate.
    assert_eq!(cfg.repo_merge_queue(&widgets).gate_command, "just test");
    assert_eq!(cfg.repo_merge_queue(&other).gate_command, "just test");

    cfg.workspace.insert(
        workspace_slug(&widgets),
        WorkspaceConfig {
            repo_path: Some(widgets.to_string_lossy().into_owned()),
            merge_queue: MergeQueueOverlay {
                gate_command: Some("pnpm install && pnpm test".into()),
                target_branch: Some("ba/rearch".into()),
                ..MergeQueueOverlay::default()
            },
            ..WorkspaceConfig::default()
        },
    );

    // The named repo is refined...
    let mq = cfg.repo_merge_queue(&widgets);
    assert_eq!(mq.gate_command, "pnpm install && pnpm test");
    assert_eq!(mq.target_branch, "ba/rearch");
    // ...and no other repo is disturbed. Pinning `target_branch` globally would
    // point every repo's fold at a branch that exists in exactly one of them,
    // which is the reason this has to be per-repo rather than a global default.
    let mq = cfg.repo_merge_queue(&other);
    assert_eq!(mq.gate_command, "just test");
    assert_eq!(mq.target_branch, "auto");

    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn repo_git_applies_the_workspace_git_overlay_for_that_repo_only() {
    let mut cfg = Config {
        git: GitConfig {
            structural_diff: StructuralDiff::Off,
            auto_fetch: true,
            ..GitConfig::default()
        },
        ..Config::default()
    };
    let dir = std::env::temp_dir().join(format!("thegn-gitws-{}", std::process::id()));
    let acme = dir.join("acme");
    let other = dir.join("other");
    std::fs::create_dir_all(&acme).unwrap();
    std::fs::create_dir_all(&other).unwrap();

    // No workspace block yet: every repo sees the global git policy.
    assert_eq!(cfg.repo_git(&acme).structural_diff, StructuralDiff::Off);
    assert!(cfg.repo_git(&acme).auto_fetch);

    cfg.workspace.insert(
        workspace_slug(&acme),
        WorkspaceConfig {
            repo_path: Some(acme.to_string_lossy().into_owned()),
            git: GitOverlay {
                structural_diff: Some(StructuralDiff::Difft),
                auto_fetch: Some(false),
                ..GitOverlay::default()
            },
            ..WorkspaceConfig::default()
        },
    );

    // The named repo is refined...
    let g = cfg.repo_git(&acme);
    assert_eq!(g.structural_diff, StructuralDiff::Difft);
    assert!(!g.auto_fetch);
    // ...and other repos keep the global policy.
    let g = cfg.repo_git(&other);
    assert_eq!(g.structural_diff, StructuralDiff::Off);
    assert!(g.auto_fetch);

    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn workspace_slug_is_the_repo_directory_name_slugified() {
    let dir = std::env::temp_dir().join(format!("thegn-slug-{}", std::process::id()));
    let repo = dir.join("Sage.Widgets");
    std::fs::create_dir_all(&repo).unwrap();
    assert_eq!(workspace_slug(&repo), "sage-widgets");
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn repo_job_route_is_opt_in_per_project() {
    let a = tmpdir("route-a");
    let b = tmpdir("route-b");
    let mut cfg = Config::default();
    assert_eq!(cfg.repo_job_route(&a), RouteMode::Off);
    cfg.workspace.insert(
        workspace_slug(&a),
        WorkspaceConfig {
            repo_path: Some(a.to_string_lossy().into_owned()),
            jobs: JobsOverlay {
                runner: Some("sprite-a".into()),
                route: Some("auto".into()),
            },
            ..WorkspaceConfig::default()
        },
    );
    assert_eq!(cfg.repo_job_route(&a), RouteMode::Auto);
    // A second project on the same config stays off.
    assert_eq!(cfg.repo_job_route(&b), RouteMode::Off);
    let _ = std::fs::remove_dir_all(&a);
    let _ = std::fs::remove_dir_all(&b);
}

#[test]
fn repo_job_runner_prefers_the_project_binding_over_the_global_key() {
    let a = tmpdir("jobs-a");
    let b = tmpdir("jobs-b");
    let mut cfg = Config::default();
    assert_eq!(cfg.repo_job_runner(&a).source, RunnerSource::Unset);
    cfg.jobs.runner = "global-env".into();
    let c = cfg.repo_job_runner(&a);
    assert_eq!(
        (c.env.as_str(), c.source),
        ("global-env", RunnerSource::Global)
    );
    cfg.workspace.insert(
        workspace_slug(&a),
        WorkspaceConfig {
            repo_path: Some(a.to_string_lossy().into_owned()),
            jobs: JobsOverlay {
                runner: Some(" sprite-a ".into()),
                ..Default::default()
            },
            ..WorkspaceConfig::default()
        },
    );
    let c = cfg.repo_job_runner(&a);
    assert_eq!(
        (c.env.as_str(), c.source),
        ("sprite-a", RunnerSource::Project)
    );
    // A second project on the same config keeps the global fallback.
    let c = cfg.repo_job_runner(&b);
    assert_eq!(
        (c.env.as_str(), c.source),
        ("global-env", RunnerSource::Global)
    );
    let _ = std::fs::remove_dir_all(&a);
    let _ = std::fs::remove_dir_all(&b);
}

#[test]
fn repo_ci_uses_only_the_trusted_workspace_overlay() {
    let dir = tmpdir("ci-overlay");
    let mut cfg = Config::default();
    assert_eq!(cfg.repo_ci(&dir).autofix.mode, CiAutofixMode::Off);
    cfg.ci.autofix.mode = CiAutofixMode::Suggest;
    cfg.workspace.insert(
        workspace_slug(&dir),
        WorkspaceConfig {
            repo_path: Some(dir.to_string_lossy().into_owned()),
            ci: CiAutofixOverlay {
                mode: Some(CiAutofixMode::Auto),
            },
            ..WorkspaceConfig::default()
        },
    );
    assert_eq!(cfg.repo_ci(&dir).autofix.mode, CiAutofixMode::Auto);
    // The repo file shape deliberately has no `ci` field, so deserializing a
    // repo overlay cannot change this trusted setting.
    let parsed: Config = toml::from_str("[ci.autofix]\nmode = \"suggest\"\n").unwrap();
    assert_eq!(parsed.ci.autofix.mode, CiAutofixMode::Suggest);
    let _ = std::fs::remove_dir_all(&dir);
}

// --- THE-515: trusted overlay selection is unambiguous or refused ----------

fn overlay_with_everything() -> WorkspaceConfig {
    let mut ws = WorkspaceConfig {
        merge_queue: MergeQueueOverlay {
            gate_command: Some("overlay-gate".into()),
            ..MergeQueueOverlay::default()
        },
        git: GitOverlay {
            structural_diff: Some(StructuralDiff::Difft),
            ..GitOverlay::default()
        },
        ci: CiAutofixOverlay {
            mode: Some(CiAutofixMode::Auto),
        },
        sandbox_mounts: vec!["/overlay/mount".into()],
        env_bundle: Some("overlay-bundle".into()),
        ..WorkspaceConfig::default()
    };
    ws.pr_queue.enabled = Some(true);
    ws.autopilot.enabled = Some(true);
    ws.accounts
        .insert("claude".into(), "overlay-account".into());
    ws
}

#[test]
fn explicit_path_binding_selects_root_without_git_identity() {
    // No git, no filesystem: an explicit path binding still selects a root
    // that does not exist.
    let root = std::path::Path::new("/nonexistent/thegn-515/Sage.Widgets");
    let mut cfg = Config::default();
    cfg.workspace
        .insert("sage-widgets".into(), overlay_with_everything());
    cfg.workspace.get_mut("sage-widgets").unwrap().repo_path = Some(root.display().to_string());
    assert_eq!(cfg.repo_merge_queue(root).gate_command, "overlay-gate");
    assert_eq!(cfg.repo_git(root).structural_diff, StructuralDiff::Difft);
    // A bare repository's `.git` suffix is not part of the key.
    let bare = std::path::Path::new("/nonexistent/thegn-515/sage.widgets.git");
    assert_eq!(
        cfg.repo_merge_queue(bare).gate_command,
        cfg.merge_queue.gate_command
    );
    assert!(matches!(
        cfg.workspace_overlay(bare),
        crate::workspace_overlay::WorkspaceOverlay::Refused(
            crate::workspace_overlay::OverlayRefusal::BoundToOtherCheckout { .. }
        )
    ));
}

#[test]
fn same_basename_roots_do_not_share_an_unbound_or_other_path_policy() {
    let first = std::path::Path::new("/repos/org-a/shared");
    let second = std::path::Path::new("/repos/org-b/shared");
    let mut cfg = Config::default();
    cfg.merge_queue.enabled = true;
    cfg.workspace.insert(
        "shared".into(),
        WorkspaceConfig {
            repo_path: Some(first.display().to_string()),
            merge_queue: MergeQueueOverlay {
                enabled: Some(true),
                gate_command: Some("trusted-gate".into()),
                ..MergeQueueOverlay::default()
            },
            ..WorkspaceConfig::default()
        },
    );

    assert!(matches!(
        cfg.workspace_overlay(first),
        crate::workspace_overlay::WorkspaceOverlay::Selected { key: "shared", .. }
    ));
    assert!(matches!(
        cfg.workspace_overlay(second),
        crate::workspace_overlay::WorkspaceOverlay::Refused(
            crate::workspace_overlay::OverlayRefusal::BoundToOtherCheckout { .. }
        )
    ));
    assert_eq!(cfg.repo_merge_queue(first).gate_command, "trusted-gate");
    assert_ne!(
        cfg.repo_merge_queue(first).gate_command,
        cfg.repo_merge_queue(second).gate_command
    );
}

#[test]
fn empty_repository_slug_no_longer_falls_back_to_the_repo_block() {
    let mut cfg = Config::default();
    cfg.workspace
        .insert("repo".into(), overlay_with_everything());
    cfg.workspace.get_mut("repo").unwrap().repo_path = Some("/nonexistent/thegn-515/repo".into());
    for name in ["___", "日本語", ".git"] {
        let root = std::path::Path::new("/nonexistent/thegn-515").join(name);
        assert_eq!(
            cfg.repo_merge_queue(&root).gate_command,
            cfg.merge_queue.gate_command,
            "{name} must not inherit [workspace.repo]"
        );
        assert!(cfg.workspace_overlay(&root).is_unconfigured(), "{name}");
    }
    // A repository literally named `repo` keeps its own block.
    let repo = std::path::Path::new("/nonexistent/thegn-515/repo");
    assert_eq!(cfg.repo_merge_queue(repo).gate_command, "overlay-gate");
}

#[test]
fn ambiguous_overlay_keys_fail_closed_for_every_authority() {
    let root = std::path::Path::new("/nonexistent/thegn-515/acme");
    let mut cfg = Config::default();
    cfg.merge_queue.enabled = true;
    cfg.merge_queue.auto_land = true;
    cfg.pr_queue.enabled = true;
    cfg.autopilot.enabled = true;
    cfg.ci.autofix.mode = CiAutofixMode::Suggest;
    cfg.workspace
        .insert("acme".into(), overlay_with_everything());
    cfg.workspace
        .insert("ACME".into(), overlay_with_everything());

    let refusal = cfg.workspace_overlay_refusal(root).expect("ambiguous");
    assert!(refusal.to_string().contains("`ACME`"), "{refusal}");

    // Nothing from either block applies...
    let mq = cfg.repo_merge_queue(root);
    assert_eq!(mq.gate_command, cfg.merge_queue.gate_command);
    assert_eq!(
        cfg.repo_git(root).structural_diff,
        cfg.git.structural_diff,
        "presentation knobs stay global"
    );
    // Security-relevant git knobs clamp to strictest instead of loosening.
    cfg.git.submodules = crate::config_git::SubmoduleMode::Auto;
    cfg.git.merge_guard = false;
    cfg.git.override_gpg = true;
    cfg.git.auto_fetch = true;
    let git = cfg.repo_git(root);
    assert_eq!(git.submodules, crate::config_git::SubmoduleMode::Off);
    assert!(git.merge_guard && !git.override_gpg && !git.auto_fetch);
    let approvals = crate::config_resolve::Approvals::deny_all();
    assert!(
        !cfg.repo_sandbox_resolved(root, &approvals)
            .sandbox
            .mounts
            .iter()
            .any(|m| m.contains("/overlay/mount")),
        "a refused overlay adds no ungated mounts"
    );
    assert!(cfg.workspace_overlay_for_key("acme").overlay().is_none());
    // ...and no supervisor runs under the weaker global policy instead.
    assert!(!mq.enabled && !mq.auto_land);
    assert!(!cfg.repo_pr_queue(root).enabled);
    assert!(!cfg.repo_autopilot(root).enabled);
    assert_eq!(cfg.repo_ci(root).autofix.mode, CiAutofixMode::Off);

    // Unrelated repositories are not affected by the collision.
    let other = std::path::Path::new("/nonexistent/thegn-515/other");
    assert!(cfg.repo_merge_queue(other).enabled);
}

#[test]
fn non_canonical_and_colliding_overlay_keys_are_validation_errors() {
    let errors = crate::config_validate::validate_str(
        "[workspace.acme]\n[workspace.ACME]\n[workspace.my_repo]\n[workspace.ok]\n",
    );
    assert!(
        errors
            .iter()
            .any(|e| e.starts_with("project.acme:") && e.contains("`ACME`")),
        "{errors:#?}"
    );
    assert!(
        errors
            .iter()
            .any(|e| e.starts_with("project.my-repo:") && e.contains("rename")),
        "{errors:#?}"
    );
    assert!(!errors.iter().any(|e| e.starts_with("project.ok")));
    assert!(
        crate::config_validate::validate_str("[workspace.acme]\n[workspace.ok-2]\n")
            .iter()
            .all(|e| !e.starts_with("project.")),
    );
}

// --- strftime validation (the render-path panic guard) ---------------------

#[test]
fn validate_strftime_accepts_the_shipped_defaults() {
    let d = BarsConfig::default();
    assert!(validate_strftime(&d.date_format).is_ok());
    assert!(validate_strftime(&d.clock_format).is_ok());
    // The two hard-coded formats the date/clock detail popup uses.
    assert!(validate_strftime("%A %B %-d, %Y").is_ok());
    assert!(validate_strftime("%H:%M:%S %Z").is_ok());
}

#[test]
fn validate_strftime_rejects_a_bad_specifier() {
    // `%Q` is not a chrono specifier; before this guard it panicked at Display
    // time inside `masthead_widget`, i.e. on the render path.
    assert!(validate_strftime("%Q").is_err());
    assert!(validate_strftime("%H:%M %Q").is_err());
}

#[test]
fn post_process_resets_an_invalid_clock_format_to_the_default() {
    let mut cfg = Config {
        bars: BarsConfig {
            date_format: "%Q".into(),
            clock_format: "%H:%M".into(),
            ..BarsConfig::default()
        },
        ..Config::default()
    };
    cfg.post_process();
    // Only the bad field is reset; the good one is left exactly as configured.
    assert_eq!(cfg.bars.date_format, BarsConfig::default().date_format);
    assert_eq!(cfg.bars.clock_format, "%H:%M");
}

#[test]
fn strftime_needs_seconds_distinguishes_minute_from_second_clocks() {
    // Minute-resolution: a 60s tick is enough.
    assert!(!strftime_needs_seconds("%H:%M"));
    assert!(!strftime_needs_seconds("%a %b %-d"));
    // `%p` alone must NOT force a 1s tick.
    assert!(!strftime_needs_seconds("%I:%M %p"));
    // An escaped literal percent-S is not a seconds field.
    assert!(!strftime_needs_seconds("%%S"));
    // Second-resolution, spelled several ways.
    assert!(strftime_needs_seconds("%H:%M:%S"));
    assert!(strftime_needs_seconds("%T"));
    assert!(strftime_needs_seconds("%r"));
    assert!(strftime_needs_seconds("%X"));
    assert!(strftime_needs_seconds("%s"));
    // Offset rendering is timezone-aware data, not sub-minute clock data.
    assert!(!strftime_needs_seconds("%H:%M %z"));
}

#[test]
fn post_process_keeps_timezone_offset_in_a_world_clock_format() {
    let mut cfg = Config {
        calendar: CalendarConfig {
            clocks: vec![WorldClock {
                zone: "Europe/Rome".into(),
                format: "%H:%M %z".into(),
                ..Default::default()
            }],
            ..CalendarConfig::default()
        },
        ..Config::default()
    };
    cfg.post_process();
    assert_eq!(cfg.calendar.clocks[0].format, "%H:%M %z");
}

#[test]
fn post_process_resets_unsafe_calendar_row_formats_to_inheritance() {
    let mut cfg = Config {
        calendar: CalendarConfig {
            clocks: vec![
                WorldClock {
                    zone: "UTC".into(),
                    format: "%H:%M:%S".into(),
                    ..Default::default()
                },
                WorldClock {
                    zone: "UTC".into(),
                    format: "%Q".into(),
                    ..Default::default()
                },
                WorldClock {
                    zone: "UTC".into(),
                    format: "%%S".into(),
                    ..Default::default()
                },
                WorldClock {
                    zone: "UTC".into(),
                    format: "%3f".into(),
                    ..Default::default()
                },
            ],
            ..CalendarConfig::default()
        },
        ..Config::default()
    };
    cfg.post_process();
    assert!(cfg.calendar.clocks[0].format.is_empty());
    assert!(cfg.calendar.clocks[1].format.is_empty());
    assert_eq!(cfg.calendar.clocks[2].format, "%%S");
    assert!(cfg.calendar.clocks[3].format.is_empty());
}

#[test]
fn post_process_pure_resets_calendar_row_formats_without_warning() {
    let mut cfg = Config {
        calendar: CalendarConfig {
            clocks: vec![
                WorldClock {
                    zone: "UTC".into(),
                    format: "%H:%M:%S".into(),
                    ..Default::default()
                },
                WorldClock {
                    zone: "UTC".into(),
                    format: "%Q".into(),
                    ..Default::default()
                },
            ],
            ..CalendarConfig::default()
        },
        ..Config::default()
    };
    let paths = PathExpansionContext::from_home(PathBuf::from("/home/build-host-1"));
    let ((), warnings, _) =
        crate::config_diagnostics::capture_quiet(|| cfg.post_process_pure(&paths));
    assert!(
        !warnings.iter().any(|w| w.contains("calendar.clocks")),
        "pure normalization must not emit diagnostics: {warnings:?}"
    );
    assert!(cfg.calendar.clocks[0].format.is_empty());
    assert!(cfg.calendar.clocks[1].format.is_empty());
}

#[path = "config_tests_coverage.rs"]
mod coverage;

#[test]
fn config_enum_reserved_marker_emits_kind_and_lenient_keeps_reserved() {
    use crate::config_ci::CiProviderKind;
    use crate::seam::Kind;
    assert_eq!(CiProviderKind::ALL.len(), 8);
    let reserved: Vec<&str> = CiProviderKind::ALL
        .iter()
        .filter(|k| k.is_reserved())
        .map(|k| Kind::as_str(*k))
        .collect();
    assert_eq!(reserved, ["drone", "woodpecker", "jenkins", "argo"]);
    let implemented: Vec<CiProviderKind> = CiProviderKind::implemented().collect();
    assert_eq!(
        implemented,
        [
            CiProviderKind::Auto,
            CiProviderKind::None,
            CiProviderKind::Github,
            CiProviderKind::Gitlab
        ]
    );
    // Strict parse rejects by name…
    let e = CiProviderKind::from_str_validated("jenkins").unwrap_err();
    assert!(e.contains("\"jenkins\" is reserved"), "{e}");
    // …but the lenient loader warns and keeps the reserved kind, so a launch
    // is never blocked and runtime `is_reserved()` guards can diagnose or
    // skip it (THE-3351: it used to silently become the default kind).
    let cfg: Config = toml::from_str("[ci]\nprovider = \"jenkins\"\n").unwrap();
    assert_eq!(cfg.ci.provider, CiProviderKind::Jenkins);
    // Only an unknown spelling falls back to the default.
    let cfg: Config = toml::from_str("[ci]\nprovider = \"no-such-ci\"\n").unwrap();
    assert_eq!(cfg.ci.provider, CiProviderKind::Auto);
    // Serialization of an implemented kind is unchanged.
    assert_eq!(CiProviderKind::Gitlab.as_str(), "gitlab");
}

#[test]
fn sandbox_inject_devshell_defaults_off() {
    assert!(!Config::default().sandbox.inject_devshell);

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("empty.toml");
    std::fs::write(&path, "").unwrap();
    let empty = Config::load_layered(&MapEnv::default(), &[], Some(path));
    assert!(!empty.sandbox.inject_devshell);
}

#[test]
fn sandbox_default_is_fail_closed_and_online() {
    use crate::config::{IsolationFloor, Network, OnFloorMiss, SandboxBackend};

    let defaults = Config::default();
    assert_eq!(defaults.sandbox.isolation_floor, None);
    assert!(
        !toml::to_string(&defaults.sandbox)
            .unwrap()
            .contains("isolation_floor")
    );
    assert_eq!(defaults.sandbox.on_floor_miss, OnFloorMiss::Fail);
    assert_eq!(defaults.sandbox.network, Network::Nat);
    assert!(defaults.sandbox.backend_chain.iter().all(|name| {
        SandboxBackend::from_str_validated(name)
            .is_ok_and(|backend| backend != SandboxBackend::None)
    }));
    assert!(
        !defaults
            .sandbox
            .backend_chain
            .iter()
            .any(|name| name == "host")
    );

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("empty.toml");
    std::fs::write(&path, "").unwrap();
    let empty = Config::load_layered(&MapEnv::default(), &[], Some(path.clone()));
    assert_eq!(empty.sandbox.isolation_floor, None);
    assert_eq!(empty.sandbox.on_floor_miss, OnFloorMiss::Fail);

    let env = map_env(&[("THEGN_SANDBOX_ISOLATION_FLOOR", "off")]);
    let from_env = Config::load_layered(&env, &[], Some(path.clone()));
    assert_eq!(from_env.sandbox.isolation_floor, Some(IsolationFloor::Off));

    std::fs::write(&path, "[sandbox]\nisolation_floor = \"\"\n").unwrap();
    let from_file = Config::load_layered(&MapEnv::default(), &[], Some(path));
    assert_eq!(from_file.sandbox.isolation_floor, Some(IsolationFloor::Off));
}

#[test]
fn stats_net_icons_default_empty_and_parse() {
    let defaults = StatsConfig::default().net_icons;
    assert_eq!(defaults, NetIconsConfig::default());
    assert!(defaults.wifi.is_empty());
    assert!(defaults.ethernet.is_empty());
    assert!(defaults.generic.is_empty());

    let cfg: Config = toml::from_str("[stats.net_icons]\nethernet = \"ETH\"\n").unwrap();
    assert_eq!(cfg.stats.net_icons.ethernet, "ETH");
    assert!(cfg.stats.net_icons.wifi.is_empty());
    assert!(cfg.stats.net_icons.generic.is_empty());
}

mod apps_tests {
    use crate::config::AppsConfig;

    #[test]
    fn plugin_tab_ids_require_three_valid_namespaced_parts() {
        for id in ["plugin:a:b", "plugin:plugin.name_1:contribution-x"] {
            assert!(
                AppsConfig::is_plugin_tab_id(id),
                "expected {id:?} to be valid"
            );
        }
        for id in [
            "plugin:a",
            "plugin::b",
            "plugin:a:b/c",
            "plugin:a:b:c",
            "Plugin:a:b",
        ] {
            assert!(
                !AppsConfig::is_plugin_tab_id(id),
                "expected {id:?} to be rejected"
            );
        }
    }
}

#[test]
fn network_allowlist_parses_with_aliases_and_fails_closed() {
    for spelling in ["allowlist", "filtered", "egress-proxy"] {
        let cfg: Config =
            toml::from_str(&format!("[sandbox]\nnetwork = \"{spelling}\"\n")).unwrap();
        assert_eq!(cfg.sandbox.network, Network::Allowlist, "{spelling}");
        assert_eq!(cfg.sandbox.network.resolved(), Network::None, "{spelling}");
    }
    assert_eq!(Network::Nat.resolved(), Network::Nat);
    assert_eq!(Network::Host.resolved(), Network::Host);
    assert_eq!(Network::None.resolved(), Network::None);
    assert_eq!(
        crate::sandbox::lower_universal_deny(Network::Allowlist, &[]),
        Network::None
    );
}

/// HUNT-core-14: `--set` on a float field (`metrics.interval_secs`) used to
/// coerce `2.5` to the string `"2.5"` and fail with a type error, and a
/// string field given a numeric/boolean-looking value (`base_branch=2024`)
/// was coerced to a number/bool and rejected the same way.
#[test]
fn apply_override_str_coerces_floats_and_keeps_string_fields_strings() {
    let mut cfg = Config::default();
    Config::apply_override_str(&mut cfg, "metrics.interval_secs", "2.5").unwrap();
    assert_eq!(cfg.metrics.interval_secs, 2.5);

    Config::apply_override_str(&mut cfg, "base_branch", "2024").unwrap();
    assert_eq!(cfg.base_branch, "2024");
    Config::apply_override_str(&mut cfg, "branch_prefix", "true").unwrap();
    assert_eq!(cfg.branch_prefix, "true");
    Config::apply_override_str(&mut cfg, "default_folder", "1.5").unwrap();
    assert_eq!(cfg.default_folder.as_deref(), Some("1.5"));
    Config::apply_override_str(&mut cfg, "default_folder", "-1").unwrap();
    assert_eq!(cfg.default_folder.as_deref(), Some("-1"));

    // Typed fields keep their established inference and rejection.
    Config::apply_override_str(&mut cfg, "repo_scan_depth", "7").unwrap();
    assert_eq!(cfg.repo_scan_depth, 7);
    assert!(Config::apply_override_str(&mut cfg, "repo_scan_depth", "1.5").is_err());
    assert!(Config::apply_override_str(&mut cfg, "metrics.interval_secs", "nan").is_err());
}

#[test]
fn tolerant_loader_keeps_optional_string_override_and_continues_after_float_overflow() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("config.toml");
    std::fs::write(&base, "").unwrap();
    let env = map_env(&[]);
    let overrides = vec![
        "default_folder=1.5".to_string(),
        "strip.ratio=1e100".to_string(),
        "base_branch=release".to_string(),
    ];
    let (cfg, _, _) = crate::config_diagnostics::capture_quiet(|| {
        Config::load_layered(&env, &overrides, Some(base))
    });
    assert_eq!(cfg.default_folder.as_deref(), Some("1.5"));
    assert_eq!(cfg.base_branch, "release");
    assert_eq!(cfg.strip.ratio, Config::default().strip.ratio);
}

/// HUNT-core-14: an existing but unreadable profile overlay (here a
/// directory at the profile's `config.toml` path) was silently skipped by the
/// legacy loader, so the launch ran without the profile and with no signal.
#[test]
fn unreadable_profile_overlay_warns_instead_of_vanishing() {
    let _state = crate::testenv::IsolatedState::new();
    let env = map_env(&[("THEGN_PROFILE", "work")]);
    let profile = Config::profile_overlay_path(&env).unwrap();
    std::fs::create_dir_all(&profile).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("config.toml");
    std::fs::write(&base, "").unwrap();

    let (_cfg, warnings, _) =
        crate::config_diagnostics::capture_quiet(|| Config::load_layered(&env, &[], Some(base)));
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("profile config") && w.contains("not a regular file")),
        "{warnings:?}"
    );
}
