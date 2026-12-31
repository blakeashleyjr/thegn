//! The `THEGN_*` environment contract: every variable name thegn reads or
//! sets, and the generic `THEGN__SECTION__KEY` config layer.
//!
//! [`REGISTRY`] is the reviewed list of names. `tests/env_contract_coverage.rs`
//! fails when a `"THEGN_*"` literal in the tree is not in it, and when a name
//! in it is no longer used. The `environment-variables` help page is generated
//! from it.
//!
//! The generic layer lets one environment variable set one config key without
//! a hand-written line in [`crate::config::env_overlay`]: `theme.accent` is
//! `THEGN__THEME__ACCENT`. It goes through the same code as `--set`, applies
//! after the hand-written overlay and before `--set`, and never reaches the
//! keys in [`GENERIC_DENY`].

use std::sync::OnceLock;

/// Who a variable is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvClass {
    /// A user or launcher may set it.
    Public,
    /// thegn sets it on the processes it starts.
    Child,
    /// A hand-written config override in [`crate::config::env_overlay`]. Frozen:
    /// new config overrides come from the generic layer.
    Overlay,
    /// Used only by tests, benchmarks and repository tooling.
    Test,
}

/// One registered variable.
#[derive(Clone, Copy, Debug)]
pub struct EnvVar {
    pub name: &'static str,
    pub class: EnvClass,
    /// One line, shown on the generated help page.
    pub doc: &'static str,
}

/// Tells a child process which version of the environment contract it runs
/// under, so an agent extension can detect thegn and its variables.
pub const CONTRACT_ENV: &str = "THEGN_CONTRACT";

/// The current [`CONTRACT_ENV`] value. Bump it when a [`EnvClass::Child`]
/// variable that extensions read is renamed, removed or changes meaning.
pub const CONTRACT_VERSION: &str = "1";

/// The registry entry for `name`.
pub fn lookup(name: &str) -> Option<&'static EnvVar> {
    REGISTRY
        .binary_search_by(|var| var.name.cmp(name))
        .ok()
        .map(|index| &REGISTRY[index])
}

/// Config keys the generic layer never sets. An entry covers the key itself
/// and everything below it. These are reviewed file settings (or an explicit
/// `--set`): an environment variable is ambient state that a repository shell
/// or direnv can widen without the owner seeing it.
///
/// Add a key here, with the reason, when it decides trust, isolation or
/// spending, holds credentials or the endpoint they are sent to, or is a list
/// of entries that carry commands.
pub const GENERIC_DENY: &[&str] = &[
    // Credential homes and logins.
    "accounts",
    // Entries carry commands, providers and permissions.
    "agents",
    "tools",
    "actions",
    "git_commands",
    "pins",
    "presets",
    "tasks",
    "worktree_templates",
    // Trusted automation policy: these run commands and make forge writes.
    "automations",
    "autopilot",
    // Trusted agent handoff behavior must come from reviewed configuration.
    "ci.autofix.mode",
    // Lifecycle hooks run commands.
    "hooks",
    // Which SSH keys thegn manages, and how widely they are shared.
    "credentials",
    // Consent, identity and placement of client operations.
    "client",
    // Tokens, and the servers they are sent to.
    "calendar.accounts",
    "ci.gitlab",
    // Whether a pane may write the clipboard is a local safety choice.
    "clipboard.allow_pane_writes",
    // Explicit global-only command collector configuration.
    "metrics.targets",
    // Reserved for a crash forwarder that is not implemented.
    "diagnostics.crash_sink",
    // Whether the drawer program runs contained.
    "drawer.contain",
    // Forge hosts and their tokens.
    "forges",
    // Opens forwarded ports beyond this machine.
    "forward.allow_external_bind",
    // Lets the daemon poll third-party accounts; holds tokens and allowlists.
    "inbox",
    // Tracker tokens, and the servers they are sent to.
    "issues.issue_accounts",
    "issues.jira",
    "issues.kaneo",
    "issues.linear",
    // Which environment runs builds, and how long they wait for it.
    "jobs.admission_timeout_secs",
    "jobs.runner",
    // The Lead's authority, credentials and network are set per machine.
    "lead",
    // Spending limit for warm environments.
    "lifecycle.cost_ceiling_per_hour",
    // Snapshot store credentials, endpoint and compatibility policy.
    "lifecycle.snapshot",
    // Language server commands, and whether they must run contained.
    "lsp.require_containment",
    "lsp.servers",
    // What MCP clients may do, where their work may run, and whether they can
    // read private terminal text.
    "mcp.serve",
    "mcp.terminal_search",
    // The MPD server and its password.
    "media.mpd",
    // Queue policy, including the agent commands and their isolation, is
    // config-only. The two gate deadlines keep their compat variables.
    "merge_queue",
    "pr_queue",
    // Listen socket, routing and credentials of the model proxy.
    "model_proxy",
    // Push credentials, servers and the scopes a reply may use.
    "notifications.push",
    // A saved runtime choice; an inherited value would override it.
    "panel.plain_terminal",
    // Stage commands, where they run and what may land unattended.
    "pipeline",
    // Where work runs and what it may spend.
    "placement",
    // Plugin trust and permissions.
    "plugins",
    // Guards against leaking private text.
    "privacy",
    // The profile is chosen before any config is read: use `THEGN_PROFILE`.
    "profile",
    // The isolation boundary. The older `THEGN_SANDBOX_*` variables still work.
    "sandbox",
    // Credential custody.
    "secrets",
    // The remote-control trust boundary.
    "serve",
    // Publishing a local port to other people.
    "share",
    // Per-user visual and account choices, not launcher settings.
    "sidebar.emphasize",
    "sidebar.harness_worktrees",
    "usage.statusbar_account",
    "usage.statusbar_window",
    // Which accounts and credential homes are read.
    "usage.accounts",
    // Explicit consent for network access to usage providers.
    "usage.allow_network",
    "usage.codex_homes",
    "usage.profile_roots",
    // Microphone consent and transcription commands.
    "voice",
    // Credential reference used by weather integrations.
    "weather.api_key",
    // Routing, spend limits and model defaults for workers.
    "workers",
    // Workflow policy and definitions.
    "workflow",
    "workflows",
];

/// Whether [`GENERIC_DENY`] covers `key`.
pub fn generic_denied(key: &str) -> bool {
    GENERIC_DENY.iter().any(|prefix| {
        key.strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    })
}

/// The generic variable for a config key: `theme.accent` →
/// `THEGN__THEME__ACCENT`.
pub fn generic_env_name(key: &str) -> String {
    format!("THEGN__{}", key.replace('.', "__").to_ascii_uppercase())
}

/// Settable keys that the default config tree omits because they are unset by
/// default. `tests/env_overlay_coverage.rs` compares this list with the config
/// schema and names a missing or stale key.
const UNSET_BY_DEFAULT: &[&str] = &[
    "drawer.kind",
    "keymap_preset",
    "notifications.active_mode",
    "notifications.dnd.windows",
    "notifications.rules",
    "notifications.sound.chime_file",
    "notifications.sound.command",
    "notifications.sound.suppress_focused",
    "notifications.surface_self_log_errors",
    "profile_order",
    "theme.colors.activity_active",
    "theme.colors.activity_done",
    "theme.colors.activity_waiting",
    "theme.colors.bg0",
    "theme.colors.bg1",
    "theme.colors.border",
    "theme.colors.chip_fg",
    "theme.colors.dim",
    "theme.colors.faint",
    "theme.colors.ghost",
    "theme.colors.ghost2",
    "theme.colors.ghost3",
    "theme.colors.panel",
    "theme.colors.panel2",
    "theme.colors.panel_alt",
    "theme.colors.raise",
    "theme.colors.shadow_bg",
    "theme.colors.shadow_fg",
    "theme.colors.text",
    "theme.hues.amber",
    "theme.hues.blue",
    "theme.hues.green",
    "theme.hues.magenta",
    "theme.hues.orange",
    "theme.hues.purple",
    "theme.hues.red",
    "theme.hues.teal",
];

/// Every `(key, variable)` the generic layer may set, in key order: the leaves
/// of the default config tree (the tree `--set` resolves against), plus the
/// keys that tree omits, less those [`GENERIC_DENY`] covers.
pub fn generic_overlay_keys() -> &'static [(String, String)] {
    static KEYS: OnceLock<Vec<(String, String)>> = OnceLock::new();
    KEYS.get_or_init(|| {
        let tree = serde_json::to_value(crate::config::Config::default()).unwrap_or_default();
        let mut keys = Vec::new();
        collect_leaves(&tree, "", &mut keys);
        keys.extend(UNSET_BY_DEFAULT.iter().map(|key| (*key).to_string()));
        keys.retain(|key| !generic_denied(key));
        keys.sort();
        keys.into_iter()
            .map(|key| {
                let name = generic_env_name(&key);
                (key, name)
            })
            .collect()
    })
}

/// Leaf paths of `node`. Only objects have children; an empty map has no
/// keys to name, so it contributes nothing.
fn collect_leaves(node: &serde_json::Value, path: &str, out: &mut Vec<String>) {
    let Some(map) = node.as_object() else {
        out.push(path.to_string());
        return;
    };
    for (segment, child) in map {
        let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_';
        if segment.is_empty() || !segment.chars().all(plain) {
            continue;
        }
        let child_path = if path.is_empty() {
            segment.clone()
        } else {
            format!("{path}.{segment}")
        };
        collect_leaves(child, &child_path, out);
    }
}

/// `key=value` for every generic variable set in `env`, in key order: the
/// form `--set` takes.
pub fn generic_env_pairs(env: &dyn crate::config::EnvSource) -> Vec<String> {
    generic_overlay_keys()
        .iter()
        .filter_map(|(key, name)| env.get(name).map(|value| format!("{key}={value}")))
        .collect()
}

const fn var(name: &'static str, class: EnvClass, doc: &'static str) -> EnvVar {
    EnvVar { name, class, doc }
}

use EnvClass::{Child, Overlay, Public, Test};

/// Every `THEGN_*` name in the tree, sorted by name.
#[rustfmt::skip]
pub const REGISTRY: &[EnvVar] = &[
    var("THEGN_ACTIVE_GLYPH_FLOOR_MS", Public, "Minimum age in milliseconds before the active worktree's git glyphs are rescanned (default 300; 0 always rescans)."),
    var("THEGN_ACTIVITY_RUNAWAY_CORE_FRACTION", Overlay, "Sets `activity.runaway_core_fraction`."),
    var("THEGN_ACTIVITY_RUNAWAY_SECS", Overlay, "Sets `activity.runaway_secs`."),
    var("THEGN_ADMIN_WRAPPER", Public, "Command name or path of the admin entrypoint that printed admin commands use; set by the server image."),
    var("THEGN_ALACRITTY_CONFIG", Public, "Absolute path of the Alacritty config the font picker writes to."),
    var("THEGN_ALLOW_PLAINTEXT_REMOTE", Public, "Set to 1 to let a client send its token over plain http to a non-loopback daemon."),
    var("THEGN_ALLOW_SCHEMA_DOWNGRADE", Public, "Set to 1 to open, read-only, a state database written by a newer build."),
    var("THEGN_API_KEY", Test, "Fixture for the tests in `host/src/hook_run.rs`."),
    var("THEGN_API_TOKEN", Test, "Fixture for the tests in `core/src/util.rs`."),
    var("THEGN_APPS_DEFAULT_TAB", Overlay, "Sets `apps.default_tab`."),
    var("THEGN_APPS_TAB_ORDER", Overlay, "Sets `apps.tab_order`."),
    var("THEGN_AUDIT_BYTES", Test, "Input or fixture for the performance and sandbox audit workloads."),
    var("THEGN_AUDIT_FACTORS", Test, "Input or fixture for the performance and sandbox audit workloads."),
    var("THEGN_AUDIT_GIT_REV", Test, "Input or fixture for the performance and sandbox audit workloads."),
    var("THEGN_AUDIT_HOST_CANARY", Test, "Input or fixture for the performance and sandbox audit workloads."),
    var("THEGN_AUDIT_LOOPBACK_LISTENER", Test, "Input or fixture for the performance and sandbox audit workloads."),
    var("THEGN_AUDIT_PHASE_SECONDS", Test, "Input or fixture for the performance and sandbox audit workloads."),
    var("THEGN_AUDIT_PROBE_LOG", Test, "Input or fixture for the performance and sandbox audit workloads."),
    var("THEGN_AUDIT_SEED", Test, "Input or fixture for the performance and sandbox audit workloads."),
    var("THEGN_AUDIT_SOCKET", Test, "Input or fixture for the performance and sandbox audit workloads."),
    var("THEGN_AUDIT_WORKTREES", Test, "Input or fixture for the performance and sandbox audit workloads."),
    var("THEGN_AUTO_REMOVE_WORKTREE", Overlay, "Sets `auto_remove_worktree`."),
    var("THEGN_B42_PLUGIN_ENV_FIXTURE", Test, "Plugin and config environment test fixture."),
    var("THEGN_B42_PLUGIN_SECRET", Test, "Plugin and config environment test fixture."),
    var("THEGN_B42_SHOW_FIXTURE", Test, "Plugin and config environment test fixture."),
    var("THEGN_B53_PLUGIN_GH_TOKEN", Test, "Plugin environment test fixture."),
    var("THEGN_B53_PLUGIN_OVERRIDE", Test, "Plugin environment test fixture."),
    var("THEGN_B53_PLUGIN_SECRET", Test, "Plugin environment test fixture."),
    var("THEGN_BACKGROUND_COMMIT_TIMEOUT_SECS", Public, "Deadline in seconds for a background commit (default 120)."),
    var("THEGN_BASE_BRANCH", Overlay, "Sets `base_branch`."),
    var("THEGN_BATTERIES_ALACRITTY", Public, "Path of the bundled Alacritty that `thegn doctor` checks; set by the batteries package."),
    var("THEGN_BATTERIES_FONT_PACKAGE", Public, "Path of the bundled font package that `thegn doctor` checks; set by the batteries package."),
    var("THEGN_BENCH_FIRST_FRAME_EXIT", Public, "Exit after the first rendered frame, for startup benchmarks; also keeps panes in-process."),
    var("THEGN_BENCH_RUN_MS", Public, "Run the event loop for this many milliseconds, then exit; used by the idle benchmark."),
    var("THEGN_BG_IDLE_GLYPH_TTL_MS", Public, "Older name for `THEGN_BG_SAFETY_GLYPH_TTL_MS`, read only when that one is unset."),
    var("THEGN_BG_MODEL_REFRESH_MS", Public, "Rescan window in milliseconds for busy background worktrees (default 30000; 0 always rescans)."),
    var("THEGN_BG_SAFETY_GLYPH_TTL_MS", Public, "Safety rescan interval in milliseconds for quiet background worktrees (default 600000)."),
    var("THEGN_BIN", Child, "Path of the thegn binary that launched this process."),
    var("THEGN_BLESS", Test, "Set to 1 to rewrite the expected frames of the host frame tests."),
    var("THEGN_BRANCH", Child, "Branch of the worktree the process belongs to."),
    var("THEGN_BRANCH_PREFIX", Overlay, "Sets `branch_prefix`."),
    var("THEGN_BRIDGE_BINARY", Public, "Path of the static thegn binary pushed into remote environments; used only where its CPU matches."),
    var("THEGN_BRIDGE_EXEC_DEADLINE_SECS", Public, "Deadline in seconds for one command run through the remote bridge (default 90)."),
    var("THEGN_BRIDGE_READ_TIMEOUT_SECS", Public, "Timeout in seconds for a remote bridge read (default 20)."),
    var("THEGN_BRIDGE_TIMEOUT_SECS", Public, "Timeout in seconds for a remote bridge request (default 120)."),
    var("THEGN_BUILD_TIME", Public, "Read when thegn is compiled: the build time shown in diagnostics."),
    var("THEGN_BUNDLE_HOME_UMASK_CHILD", Test, "Marks the child process of a test in `host/src/agent_tests.rs`."),
    var("THEGN_BUNDLE_TEST", Test, "Fixture for the tests in `core/src/bundle.rs`."),
    var("THEGN_CACHE_DIR", Public, "Absolute path of the instance's cache root; wins over the XDG location."),
    var("THEGN_CALENDAR_PROXY_CHILD", Test, "Marks the child process of a test in `svc/src/http.rs`."),
    var("THEGN_CALLER", Public, "Label that identifies the caller of a thegn command or MCP server."),
    var("THEGN_CAL_FROM", Child, "Calendar command: start of the requested range."),
    var("THEGN_CAL_HOME_ZONE", Child, "Calendar command: name of the home time zone."),
    var("THEGN_CAL_MAX_EVENTS", Child, "Calendar command: most events to return."),
    var("THEGN_CAL_SYNC_TOKEN", Child, "Calendar command: sync token from the previous run, when there is one."),
    var("THEGN_CAL_TO", Child, "Calendar command: end of the requested range."),
    var("THEGN_CANARY_TOKEN", Test, "Fixture for the tests in `host/src/managed_tool.rs`."),
    var("THEGN_CAPACITY_RACE_ACCOUNT", Test, "Child-process input for the provider capacity race test."),
    var("THEGN_CAPACITY_RACE_CAP", Test, "Child-process input for the provider capacity race test."),
    var("THEGN_CAPACITY_RACE_DIR", Test, "Child-process input for the provider capacity race test."),
    var("THEGN_CAPACITY_RACE_GO", Test, "Child-process input for the provider capacity race test."),
    var("THEGN_CAPACITY_RACE_NAME", Test, "Child-process input for the provider capacity race test."),
    var("THEGN_CAPACITY_RACE_REPORT", Test, "Child-process input for the provider capacity race test."),
    var("THEGN_CAPACITY_RACE_RESOURCE", Test, "Child-process input for the provider capacity race test."),
    var("THEGN_CAPACITY_RACE_SCOPE", Test, "Child-process input for the provider capacity race test."),
    var("THEGN_CHANNEL", Public, "Release channel for this run: `stable`, `dev` or `experimental`."),
    var("THEGN_CLEAN_TARGET_RELATIVE_CHILD", Test, "Child-process input for the target clean tests."),
    var("THEGN_CLEAN_TARGET_RELATIVE_RECORD", Test, "Child-process input for the target clean tests."),
    var("THEGN_CLEAN_TARGET_STDIO_CHILD", Test, "Child-process input for the target clean tests."),
    var("THEGN_CLEAN_TARGET_STDIO_PROJECT", Test, "Child-process input for the target clean tests."),
    var("THEGN_CLIENT_SECRET", Test, "Fixture for the tests in `svc/src/vercel/provider_tests.rs`."),
    var("THEGN_COMPLETE_BUDGET_MS", Public, "Time budget in milliseconds for one shell-completion request."),
    var("THEGN_COMPOSE_POLICY_CHILD", Test, "Marks the child process of a test in `host/src/agent_tests.rs`."),
    var("THEGN_CONFIG_DIR", Public, "Directory that holds `config.toml` and `profiles/`, in place of the XDG location."),
    var("THEGN_CONFIG_LOADERS_CASE", Test, "Marks the child process of a test in `host/src/hydrate_tests.rs`."),
    var("THEGN_CONNECT", Public, "Daemon to connect to when `--connect` is not given."),
    var("THEGN_CONNECTIVITY_RELOAD_TEST", Test, "Fixture for the tests in `core/src/connectivity.rs`."),
    var("THEGN_CONNECTIVITY_TEST_CHILD", Test, "Marks the child process of a test in `host/src/daemon/producers/mod.rs`."),
    var("THEGN_CONNECT_TOKEN", Public, "Token for the daemon that `THEGN_CONNECT` or `--connect` names."),
    var("THEGN_CONNECT_TOKEN_FILE", Public, "File that holds the connection token, read when `THEGN_CONNECT_TOKEN` is unset."),
    var("THEGN_CONTAINED_UI_CHILD", Test, "Marks the child process of a test in `host/src/platform/unix.rs`."),
    var("THEGN_CONTRACT", Child, "Version of the agent environment contract; currently 1."),
    var("THEGN_CONTROL_ADDR", Child, "Control address of a remote thegn, read by the thegn commands."),
    var("THEGN_CONTROL_SOCKET", Child, "Control socket of the daemon that owns this session."),
    var("THEGN_CONTROL_TOKEN", Child, "Token for the control API at `THEGN_CONTROL_ADDR` or `THEGN_CONTROL_URL`."),
    var("THEGN_CONTROL_URL", Child, "Host control endpoint, set in a remote environment so merges can be queued on the host."),
    var("THEGN_CREDENTIAL_FREE_ENV_CHILD", Test, "Marks the child process of a test in `host/src/agent_run.rs`."),
    var("THEGN_DAEMON_SOCKET", Child, "Daemon socket path; removed from the environment of credential-free agents."),
    var("THEGN_DATABASE_MIGRATION_AUTHORITY", Overlay, "Sets `database.migration_authority`."),
    var("THEGN_DATABASE_MIGRATION_EXECUTABLE", Overlay, "Sets `database.migration_executable`."),
    var("THEGN_DATA_DIR", Public, "Absolute path of the instance's data root; wins over `XDG_DATA_HOME`."),
    var("THEGN_DEFAULT_FOLDER", Overlay, "Sets `default_folder`."),
    var("THEGN_DEFAULT_STATE_HOME", Child, "State home from before a named profile moved it."),
    var("THEGN_DEVEL_BIN", Child, "Path of the development build of thegn."),
    var("THEGN_DEVSHELL", Child, "Name of the flake dev shell a sandbox enters."),
    var("THEGN_DIAGNOSTICS_CRASH_REPORTS", Overlay, "Sets `diagnostics.crash_reports`."),
    var("THEGN_DIAGNOSTICS_CRASH_RETENTION", Overlay, "Sets `diagnostics.crash_retention`."),
    var("THEGN_DIAGNOSTICS_RING_SIZE", Overlay, "Sets `diagnostics.ring_size`."),
    var("THEGN_DIR", Public, "thegn's own root directory (default `~/.thegn`)."),
    var("THEGN_DISK_AUTO_CLEAN_ON_MERGE", Overlay, "Sets `disk.auto_clean_on_merge`."),
    var("THEGN_DISK_CLEAN_ON_PR_CLOSED", Overlay, "Sets `disk.clean_on_pr_closed`."),
    var("THEGN_DISK_GENERATION_MIN_AGE_DAYS", Overlay, "Sets `disk.generation_min_age_days`."),
    var("THEGN_DISK_IDLE_CLEAN_DAYS", Overlay, "Sets `disk.idle_clean_days`."),
    var("THEGN_DISK_MAX_SCAN_PER_ROUND", Overlay, "Sets `disk.max_scan_per_round`."),
    var("THEGN_DISK_RECLAIM_ON_LOW_DISK", Overlay, "Sets `disk.reclaim_on_low_disk`."),
    var("THEGN_DISK_SCAN_INTERVAL_SECS", Overlay, "Sets `disk.scan_interval_secs`."),
    var("THEGN_DISK_SCAN_THREADS", Public, "Threads used for the worktree size walk (default 4)."),
    var("THEGN_DISK_SCCACHE", Overlay, "Sets `disk.sccache`."),
    var("THEGN_DISK_SCCACHE_DIR", Overlay, "Sets `disk.sccache_dir`."),
    var("THEGN_DISK_SHARED_TARGET_DIR", Overlay, "Sets `disk.shared_target_dir`."),
    var("THEGN_DISK_SHOW_SIZES", Overlay, "Sets `disk.show_sizes`."),
    var("THEGN_DISK_WARN_THRESHOLD_GB", Overlay, "Sets `disk.warn_threshold_gb`."),
    var("THEGN_DISPATCH_CAPABILITY", Child, "Capability that lets a dispatched worker report on its own row."),
    var("THEGN_DISPATCH_ROW", Child, "Dispatch row that a tracker launch binds its agent session to."),
    var("THEGN_E2E", Test, "Set by the end-to-end tests to freeze clocks and animation."),
    var("THEGN_E2E_PROXY_ENV_CHILD", Test, "Marks the child process of a test in `proxy/tests/e2e.rs`."),
    var("THEGN_EDITOR_COMMAND", Overlay, "Sets `editor.command`."),
    var("THEGN_EDITOR_OPEN_IN", Overlay, "Sets `editor.open_in`."),
    var("THEGN_EDITOR_PROVIDER", Overlay, "Sets `editor.provider`."),
    var("THEGN_ENV_DETAIL_TEST_TOKEN_2747", Test, "Missing-credential fixture for the environment detail tests."),
    var("THEGN_ENV_DETAIL_TEST_TOKEN_810", Test, "Missing-credential fixture for the environment detail tests."),
    var("THEGN_ENV_HANDOFF_FD", Child, "Number of the inherited descriptor that carries secrets handed over by the launcher."),
    var("THEGN_ENV_REASSERT", Child, "Shell snippet that restores the instance variables after shell startup files run."),
    var("THEGN_EVENT", Child, "Name of the hook event that is running."),
    var("THEGN_EXPECTED_DEFAULT_STATE", Test, "Expected path for the profile reroot tests."),
    var("THEGN_EXPECTED_ROOT", Test, "Expected path for the profile reroot tests."),
    var("THEGN_FAKE_GH_TEST_CHILD", Test, "Marks the child process of a test in `host/src/daemon/service_tests/ci_tests.rs`."),
    var("THEGN_FAKE_SCCACHE_ENDPOINT", Test, "Fixture for the tests in `host/src/build_cache.rs`."),
    var("THEGN_FATAL_UI_CHILD", Test, "Marks the child process of a test in `host/src/platform/unix.rs`."),
    var("THEGN_FIFO_PROBE_PATH", Test, "Fixture for the tests in `host/src/platform/unix.rs`."),
    var("THEGN_FORKED_FROM", Child, "Session this one was forked from."),
    var("THEGN_FORK_SCROLLBACK", Child, "File that holds the scrollback of the session this one was forked from."),
    var("THEGN_FRAME_BUDGET_US", Public, "Median frame time in microseconds above which the perf summary warns (default 16000)."),
    var("THEGN_FSPERM_PATH", Test, "Child-process input for the file permission tests."),
    var("THEGN_FSPERM_PUBLISH_STAGE_UMASK_CHILD", Test, "Child-process input for the file permission tests."),
    var("THEGN_GATE", Child, "Set for a merge gate command."),
    var("THEGN_GATE_CHILD_READY", Test, "Child-process input for the gate path tests."),
    var("THEGN_GATE_CHILD_RESULT", Test, "Child-process input for the gate path tests."),
    var("THEGN_GATE_CHILD_ROOT", Test, "Child-process input for the gate path tests."),
    var("THEGN_GATE_OID", Child, "Commit that the merge gate command is testing."),
    var("THEGN_GATE_REQUIRE_SEALED", Child, "Tells an unattended merge run that its gate must be sandboxed."),
    var("THEGN_GIT_BACKEND", Overlay, "Sets `git.backend`."),
    var("THEGN_GIT_EMAIL", Child, "Host git email, passed to a remote environment for its commits."),
    var("THEGN_GIT_NAME", Child, "Host git name, passed to a remote environment for its commits."),
    var("THEGN_GIT_READ_TIMEOUT_SECS", Public, "Deadline in seconds for a git read; 0 disables it."),
    var("THEGN_GIT_SHA", Public, "Read when thegn is compiled: the commit shown in diagnostics."),
    var("THEGN_GIT_STRUCTURAL_DIFF", Overlay, "Sets `git.structural_diff`."),
    var("THEGN_GIT_SUBMODULES", Overlay, "Sets `git.submodules`."),
    var("THEGN_GIT_WRITE_TIMEOUT_SECS", Public, "Deadline in seconds for a git write (default one hour for network commands, 15 minutes otherwise); 0 disables it."),
    var("THEGN_HANDOFF_STATE_HOME", Child, "State directory under which issue handoff notes are written."),
    var("THEGN_HELP_RATCHET_UPDATE", Test, "Set to 1 to rewrite the help ratchet lists."),
    var("THEGN_HOLD_SOCK", Test, "Overrides the sprite API socket in the hold script tests."),
    var("THEGN_HOME_NODE", Child, "Iroh address of the host, for the agent in a sandbox."),
    var("THEGN_HOST_LOG_TEST_DIR", Test, "Fixture for the tests in `host/src/run_tests.rs`."),
    var("THEGN_HOST_PROVISION_OCI_CHILD", Test, "Child-process input for the host provisioning tests."),
    var("THEGN_HOST_PROVISION_OCI_IMAGE", Test, "Child-process input for the host provisioning tests."),
    var("THEGN_HOST_PROVISION_UMASK_CHILD", Test, "Child-process input for the host provisioning tests."),
    var("THEGN_HUNT_HOST_26_MISSING_TOKEN", Test, "Fixture for the tests in `host/src/cmd/env.rs`."),
    var("THEGN_INBOX_ACCOUNT", Child, "Inbox command: account to read."),
    var("THEGN_INBOX_CURSOR", Child, "Inbox command: cursor from the previous run."),
    var("THEGN_INBOX_MAX_ITEMS", Child, "Inbox command: most items to return."),
    var("THEGN_INBOX_SECRET", Test, "Fixture for the tests in `core/src/lead_sandbox.rs`."),
    var("THEGN_INPUT_BUDGET_US", Public, "Median input latency in microseconds above which the perf summary warns (default 50000)."),
    var("THEGN_INSTANCE", Child, "Name of the thegn instance the process belongs to."),
    var("THEGN_INSTANCE_SELECTED", Child, "Marks a process already started for a selected instance."),
    var("THEGN_IROH", Public, "Set to 1 to enable the iroh call-home connection."),
    var("THEGN_ISSUE_BODY", Child, "Body of the issue an agent was launched for."),
    var("THEGN_ISSUE_ID", Child, "Id of the issue an agent was launched for."),
    var("THEGN_ISSUE_TITLE", Child, "Title of the issue an agent was launched for."),
    var("THEGN_ISSUE_URL", Child, "URL of the issue an agent was launched for."),
    var("THEGN_JOB_LOCAL", Public, "Set to 1 to run a routed build or test on this machine instead of its runner."),
    var("THEGN_JOB_SHIM_DIR", Child, "Directory of the build wrapper, so the real tool is looked up outside it."),
    var("THEGN_LEAD_MCP_HOME", Child, "Directory for the Lead's MCP server state."),
    var("THEGN_LOC_ENABLED", Overlay, "Sets `loc.enabled`."),
    var("THEGN_LOC_MAX_SCAN_PER_ROUND", Overlay, "Sets `loc.max_scan_per_round`."),
    var("THEGN_LOC_SCAN_INTERVAL_SECS", Overlay, "Sets `loc.scan_interval_secs`."),
    var("THEGN_LOC_WATCH_INVALIDATE_SECS", Overlay, "Sets `loc.watch_invalidate_secs`."),
    var("THEGN_LOG", Public, "Tracing filter directives; wins over the configured log level."),
    var("THEGN_LOGIN_SHELL", Public, "Set to 1 to start pane shells as login shells."),
    var("THEGN_LOG_DIR", Overlay, "Sets `log.dir`."),
    var("THEGN_LOG_FILE", Overlay, "Sets `log.file`."),
    var("THEGN_LOG_FORMAT", Overlay, "Sets `log.format`."),
    var("THEGN_LOG_LEVEL", Overlay, "Sets `log.level`."),
    var("THEGN_LOG_MAX_FILES", Overlay, "Sets `log.max_files`."),
    var("THEGN_LOG_ROTATION_SIZE_MB", Overlay, "Sets `log.rotation_size_mb`."),
    var("THEGN_LOG_STDERR_CAP_MB", Overlay, "Sets `log.stderr_cap_mb`."),
    var("THEGN_LOG_TRACE_INSTALL_CASE", Test, "Child-process input for the log setup tests."),
    var("THEGN_LOG_TRACE_TEST_DIR", Test, "Child-process input for the log setup tests."),
    var("THEGN_M0_ADMISSION_INDEX", Test, "Child-process input for the Machine0 admission test."),
    var("THEGN_M0_ADMISSION_WORKER", Test, "Child-process input for the Machine0 admission test."),
    var("THEGN_MALLOC_ARENA_MAX", Public, "Cap on the number of glibc malloc arenas; negative values count as 0."),
    var("THEGN_MCP_PROXY_TEST_SERVER", Test, "Fixture for the tests in `host/src/mcp_proxy/upstream.rs`."),
    var("THEGN_MEDIAREMOTE_ADAPTER", Public, "Command for the macOS now-playing adapter (default `mediaremote-adapter` on `PATH`)."),
    var("THEGN_MERGE_GUARD_OFF", Public, "Set it to let one merge past the merge guard hook."),
    var("THEGN_MERGE_PROMPT", Child, "Prompt for a merge conflict or gate failure agent."),
    var("THEGN_MERGE_QUEUE_GATE_SETUP_TIMEOUT_SECS", Overlay, "Sets `merge_queue.gate_setup_timeout_secs`."),
    var("THEGN_MERGE_QUEUE_GATE_TIMEOUT_SECS", Overlay, "Sets `merge_queue.gate_timeout_secs`."),
    var("THEGN_MERGE_TARGET", Child, "Target branch for a merge conflict or gate failure agent."),
    var("THEGN_METRICS_INTERVAL_SECS", Overlay, "Sets `metrics.interval_secs`."),
    var("THEGN_METRICS_MAX_BODY_BYTES", Overlay, "Sets `metrics.max_body_bytes`."),
    var("THEGN_METRICS_PRIVATE_FIXTURE_UMASK_CHILD", Test, "Marks the child process of a test in `metrics/src/collect/linux/mod.rs`."),
    var("THEGN_METRICS_TIMEOUT_MS", Overlay, "Sets `metrics.timeout_ms`."),
    var("THEGN_MIGRATE_WITHOUT_BACKUP", Public, "Set to 1 to migrate the state database even when its backup fails."),
    var("THEGN_MODEL_PROXY_CONFIG", Child, "Config file for the model proxy process."),
    var("THEGN_MODEL_PROXY_SECRET_FILE", Child, "File that holds the model proxy's host secret."),
    var("THEGN_MODEL_REFRESH_MS", Public, "Interval in milliseconds between background refreshes of the sidebar model (minimum 500)."),
    var("THEGN_MUSL", Test, "Static thegn binary for the live Sprites test."),
    var("THEGN_NAME_SCHEME", Overlay, "Sets `name_scheme`."),
    var("THEGN_NOPE_UNSET_TIMEOUT", Test, "Fixture for the tests in `svc/src/bridge/mod.rs`."),
    var("THEGN_NOTIFICATIONS_AGENT_ATTENTION_INBOX", Overlay, "Sets `notifications.agent_attention_inbox`."),
    var("THEGN_NOTIFICATIONS_MERGE_QUEUE_HOLD_DESKTOP", Overlay, "Sets `notifications.merge_queue_hold_desktop`."),
    var("THEGN_NOT_AN_OBJECT", Test, "Not a variable: an error marker in the theme importer."),
    var("THEGN_NO_DAEMON", Public, "Keep panes in-process instead of using the daemon."),
    var("THEGN_NO_MIGRATE", Public, "Set it to skip the startup migration of files from older thegn names."),
    var("THEGN_NPM_MARKER", Test, "Fixture for the tests in `core/src/envplan.rs`."),
    var("THEGN_NTFY_TOKEN_UNSET_6291", Test, "Fixture for the tests in `svc/src/push/ntfy.rs`."),
    var("THEGN_PALETTE_ATUIN_HISTORY", Overlay, "Sets `palette.atuin_history`."),
    var("THEGN_PANIC_EIO_CHILD", Test, "Marks the child process of a test in `host/src/platform/unix.rs`."),
    var("THEGN_PANIC_TEST", Test, "Makes thegn panic at startup to test crash reports."),
    var("THEGN_PERF", Public, "Set to 1 to turn on performance accounting."),
    var("THEGN_PERF_INTERVAL_MS", Public, "Interval in milliseconds between perf summaries (default 10000, minimum 250)."),
    var("THEGN_PERF_PTY_LIMIT", Public, "Pane output chunks per second that count as a runaway pane (default 50)."),
    var("THEGN_PERF_WAKE_LIMIT", Public, "Idle wakeups per second that count as a wake storm (default 20)."),
    var("THEGN_PICKER", Overlay, "Sets `picker`."),
    var("THEGN_PLUGIN_API", Child, "Plugin API version offered to a plugin command."),
    var("THEGN_PLUGIN_STATE_DIR", Child, "Private state directory of a plugin."),
    var("THEGN_PLUGIN_TEST_ECHO", Test, "Child-process input for the plugin handler tests."),
    var("THEGN_PLUGIN_TEST_HOLD", Test, "Child-process input for the plugin handler tests."),
    var("THEGN_POOL_LEASE_FIXTURE_DIR", Test, "Child-process input for the pool lease tests."),
    var("THEGN_POOL_LEASE_FIXTURE_ID", Test, "Child-process input for the pool lease tests."),
    var("THEGN_POOL_LEASE_FIXTURE_KEY", Test, "Child-process input for the pool lease tests."),
    var("THEGN_POOL_LEASE_FIXTURE_KIND", Test, "Child-process input for the pool lease tests."),
    var("THEGN_POOL_LEASE_FIXTURE_REPORT", Test, "Child-process input for the pool lease tests."),
    var("THEGN_PREVIEW_ALLOW_EXTERNAL_URLS", Overlay, "Sets `preview.allow_external_urls`."),
    var("THEGN_PREVIEW_ENABLED", Overlay, "Sets `preview.enabled`."),
    var("THEGN_PREVIEW_FETCH_TIMEOUT_MS", Overlay, "Sets `preview.fetch_timeout_ms`."),
    var("THEGN_PREVIEW_MAX_BODY_BYTES", Overlay, "Sets `preview.max_body_bytes`."),
    var("THEGN_PREVIEW_PORTS", Overlay, "Sets `preview.ports`."),
    var("THEGN_PROBE_MS", Public, "Time in milliseconds to wait for the terminal capability probe (default 80); 0 disables it."),
    var("THEGN_PROC_DETACH_MARKER", Test, "Fixture for the tests in `proc/src/fallback.rs`."),
    var("THEGN_PROFILE", Overlay, "Named profile to use, like `--profile`."),
    var("THEGN_PROFILE_REROOT_CHILD", Test, "Child-process input for the profile reroot tests."),
    var("THEGN_PROFILE_REROOT_TEST_BASE", Test, "Child-process input for the profile reroot tests."),
    var("THEGN_PROFILE_REROOT_TEST_CHILD", Test, "Child-process input for the profile reroot tests."),
    var("THEGN_PROJECTS_DIR", Overlay, "Sets `projects_dir`."),
    var("THEGN_PROMPT", Child, "Prompt the agent was launched with."),
    var("THEGN_PROVIDER_HOME_UMASK_CHILD", Test, "Marks the child process of a test in `host/src/agent_tests.rs`."),
    var("THEGN_PROXY_TEST_HANG_ADDR", Test, "Fixture for the tests in `host/src/model_proxy_daemon.rs`."),
    var("THEGN_PR_TTL", Overlay, "Sets `pr.ttl_secs`."),
    var("THEGN_PSEUDOLOCALE", Public, "Debug builds only: show the interface in a pseudolocale."),
    var("THEGN_PUSH_PROBE_MISSING_437", Test, "Fixture for the tests in `svc/src/push/mod.rs`."),
    var("THEGN_RATCHET_UPDATE", Test, "Set to 1 to rewrite the architecture ratchet lists."),
    var("THEGN_REAP_WORKTREE", Child, "Worktree path passed to the remote session cleanup script."),
    var("THEGN_REGENERATE_PATHS", Child, "Newline-separated repo-relative paths that `merge_queue.regenerate_command` must rebuild."),
    var("THEGN_RELEASE_BUILD", Test, "Set to 1 when compiling thegn to stamp a release build; read by the build script."),
    var("THEGN_RELEASE_STAMPED", Test, "Compile-time record of `THEGN_RELEASE_BUILD`, set by the build script; not read at run time."),
    var("THEGN_REMOTE_ENV", Child, "Set to 1 inside a remote environment that thegn opened."),
    var("THEGN_RENDERER", Public, "Set to `termwiz` to use the stock termwiz renderer."),
    var("THEGN_REPO_ROOT", Child, "Root of the repository a hook runs for."),
    var("THEGN_REPO_SCAN_DEPTH", Overlay, "Sets `repo_scan_depth`."),
    var("THEGN_REQUIRE_SECURITY_TESTS", Test, "Set to 1 to fail, not skip, security tests whose tools are missing."),
    var("THEGN_RESYNC_MS", Public, "Interval in milliseconds between full-screen repaints that heal terminal drift (default 3000); 0 disables them."),
    var("THEGN_ROUTE_AUTH", Test, "Fixture for the tests in `svc/src/vercel/provider_tests.rs`."),
    var("THEGN_ROUTE_ORIGIN", Child, "Host endpoint used while the merge credential is installed in a remote environment."),
    var("THEGN_ROUTE_TOKEN", Child, "Token used while the merge credential is installed in a remote environment."),
    var("THEGN_RUNTIME_DIR", Child, "Runtime directory; removed from the environment of credential-free agents."),
    var("THEGN_RUN_GIT_BUDGET_PERF", Test, "Set to 1 to run the git budget performance test."),
    var("THEGN_SAFE_MARKER", Test, "Fixture for the tests in `host/src/hook_run.rs`."),
    var("THEGN_SANDBOX", Child, "Set when the process runs inside a thegn sandbox."),
    var("THEGN_SANDBOX_AUDIT_PAYLOAD", Test, "Fixture for the tests in `core/tests/sandbox_audit.rs`."),
    var("THEGN_SANDBOX_AUTH", Child, "Short-lived token for the agent in a sandbox."),
    var("THEGN_SANDBOX_BACKEND", Overlay, "Sets `sandbox.backend`."),
    var("THEGN_SANDBOX_COMPILER_CACHE", Overlay, "Sets `sandbox.compiler_cache`."),
    var("THEGN_SANDBOX_ENABLED", Overlay, "Sets `sandbox.enabled`."),
    var("THEGN_SANDBOX_ENV_PASSTHROUGH", Test, "Fixture for the tests in `host/src/pane_pty.rs`."),
    var("THEGN_SANDBOX_FAIL_CHILD_TEST", Test, "Marks the child process of a test in `core/src/sandbox_tests.rs`."),
    var("THEGN_SANDBOX_ID", Child, "Id of the sandbox that the agent serves."),
    var("THEGN_SANDBOX_IMAGE", Overlay, "Sets `sandbox.image`."),
    var("THEGN_SANDBOX_INJECT_DEVSHELL", Overlay, "Sets `sandbox.inject_devshell`."),
    var("THEGN_SANDBOX_ISOLATION_FLOOR", Overlay, "Sets `sandbox.isolation_floor`."),
    var("THEGN_SANDBOX_MOUNTS", Test, "Fixture for the tests in `host/src/pane_pty.rs`."),
    var("THEGN_SANDBOX_NETWORK", Overlay, "Sets `sandbox.network`."),
    var("THEGN_SANDBOX_NIX_DAEMON", Overlay, "Sets `sandbox.nix_daemon`."),
    var("THEGN_SANDBOX_ON_DORMANT", Overlay, "Sets `sandbox.on_dormant`."),
    var("THEGN_SANDBOX_ON_FLOOR_MISS", Overlay, "Sets `sandbox.on_floor_miss`."),
    var("THEGN_SANDBOX_ON_MISSING", Overlay, "Sets `sandbox.on_missing`."),
    var("THEGN_SANDBOX_PROFILE", Overlay, "Sets `sandbox.profile`."),
    var("THEGN_SANDBOX_REDTEAM", Test, "Turns on the sandbox red-team tests."),
    var("THEGN_SANDBOX_REDTEAM_COLIMA_SOCKET", Test, "Colima socket for the sandbox red-team tests."),
    var("THEGN_SANDBOX_REMOTE_HOST", Overlay, "Sets `sandbox.remote.host`."),
    var("THEGN_SANDBOX_WARM_DIRENV", Overlay, "Sets `sandbox.warm_direnv`."),
    var("THEGN_SEALED_ENV_PROBE", Test, "Fixture for the tests in `host/src/gate_sandbox.rs`."),
    var("THEGN_SEAL_KEY", Public, "Key that seals stored secrets when `secrets.key_source` is `env:THEGN_SEAL_KEY`."),
    var("THEGN_SELECTED_JOB", Child, "Set to 1 while a routed build or test job runs."),
    var("THEGN_SERVE_BROWSER_BUNDLE_DIR", Overlay, "Sets `serve.browser_bundle_dir`."),
    var("THEGN_SERVE_PACKAGED_BROWSER_BUNDLE_DIR", Public, "Browser bundle packaged in the server image, used only when `serve.browser_bundle_dir` is empty."),
    var("THEGN_SESSION", Public, "Name of the thegn session to use."),
    var("THEGN_SESSION_ID", Child, "Id of the daemon session the process runs in."),
    var("THEGN_SESSION_SECRET", Test, "Fixture for the tests in `svc/src/vercel/provider_tests.rs`."),
    var("THEGN_SIDEBAR_INACTIVE_WORKSPACES", Overlay, "Sets `sidebar.inactive_workspaces`."),
    var("THEGN_SIGNAL_IDENTITY_FIXTURE", Test, "Fixture for the tests in `host/src/monitor_tests.rs`."),
    var("THEGN_SIGNING_KEY", Test, "Fixture for the tests in `core/src/util.rs`."),
    var("THEGN_SKILLS_ENABLED", Overlay, "Sets `skills.enabled`."),
    var("THEGN_SKILLS_EXCLUDE", Overlay, "Sets `skills.exclude`."),
    var("THEGN_SKILLS_USER_DIRS", Overlay, "Sets `skills.user_dirs`."),
    var("THEGN_SKIP_ONBOARDING", Public, "Set it to skip the first-run setup."),
    var("THEGN_SOAK_CHILD", Test, "Marks the child process of a test in `host/src/plugins/soak_tests.rs`."),
    var("THEGN_SOUND_PATH", Child, "Sound file passed to the Windows sound player."),
    var("THEGN_SPRITES_RACE_ACCOUNT", Test, "Child-process input for the Sprites capacity race test."),
    var("THEGN_SPRITES_RACE_CAP", Test, "Child-process input for the Sprites capacity race test."),
    var("THEGN_SPRITES_RACE_DIR", Test, "Child-process input for the Sprites capacity race test."),
    var("THEGN_SPRITES_RACE_GO", Test, "Child-process input for the Sprites capacity race test."),
    var("THEGN_SPRITES_RACE_MODE", Test, "Child-process input for the Sprites capacity race test."),
    var("THEGN_SPRITES_RACE_NAME", Test, "Child-process input for the Sprites capacity race test."),
    var("THEGN_SPRITES_RACE_OWNER", Test, "Child-process input for the Sprites capacity race test."),
    var("THEGN_SPRITES_RACE_REPORT", Test, "Child-process input for the Sprites capacity race test."),
    var("THEGN_SPRITE_HOLD_SECS", Child, "Seconds that `sprite-exec` keeps a sprite awake."),
    var("THEGN_SSH_PROBE", Test, "Not a variable: an output marker for the SSH probe."),
    var("THEGN_STAGE_CONFIG_DIGEST", Child, "Digest of a pipeline stage's config; for the daemon only, never passed to a session."),
    var("THEGN_STAGE_LAUNCH", Child, "Id of a pipeline stage launch; for the daemon only, never passed to a session."),
    var("THEGN_STAGE_RUN_GEN", Child, "Run number of a pipeline stage; for the daemon only, never passed to a session."),
    var("THEGN_STATE_DIR", Public, "Absolute path of the state root; wins over `XDG_STATE_HOME`."),
    var("THEGN_SWITCH_FULL_REBUILD", Public, "Set to 1 to rebuild the whole sidebar model on every worktree switch."),
    var("THEGN_SYNC_WRITER", Public, "Set to 1 to write frames to the terminal synchronously."),
    var("THEGN_SYNTH_MARKER", Test, "Fixture for the tests in `core/src/sandbox_tests.rs`."),
    var("THEGN_TASK_KIND", Child, "Kind of the background agent task."),
    var("THEGN_TASK_PROMPT", Child, "Prompt of the background agent task."),
    var("THEGN_TESTENV_BAD_VALUE", Test, "Fixture for the environment guard tests."),
    var("THEGN_TESTENV_INVALID_KEY_RESTORE", Test, "Fixture for the environment guard tests."),
    var("THEGN_TESTENV_PANIC_RESTORE", Test, "Fixture for the environment guard tests."),
    var("THEGN_TESTENV_PREPEND_BAD_VALUE", Test, "Fixture for the environment guard tests."),
    var("THEGN_TESTENV_REPEATED_KEY", Test, "Fixture for the environment guard tests."),
    var("THEGN_TESTENV_SET_OS_BAD_VALUE", Test, "Fixture for the environment guard tests."),
    var("THEGN_TESTENV_SET_OS_PANIC_RESTORE", Test, "Fixture for the environment guard tests."),
    var("THEGN_TEST_4634_ABSENT_TOKEN", Test, "Fixture for the tests in `core/src/secret_env.rs`."),
    var("THEGN_TEST_4634_LOOKUP_TOKEN", Test, "Fixture for the tests in `core/src/secret_env.rs`."),
    var("THEGN_TEST_4634_OTHER_TOKEN", Test, "Fixture for the tests in `core/src/secret_env.rs`."),
    var("THEGN_TEST_4634_WANTED_TOKEN", Test, "Fixture for the tests in `core/src/secret_env.rs`."),
    var("THEGN_TEST_CANARY_SECRET", Test, "Test fixture."),
    var("THEGN_TEST_CLOUD_TOKEN", Test, "Credential fixture for the cloud host tests."),
    var("THEGN_TEST_CLOUD_TOKEN_DEFINITELY_UNSET_7Q", Test, "Credential fixture for the cloud host tests."),
    var("THEGN_TEST_COMPATIBILITY_LEASE_CHILD", Test, "Test fixture."),
    var("THEGN_TEST_DETACH_MARKER", Test, "Test fixture."),
    var("THEGN_TEST_DOCTOR_VERCEL_TOKEN", Test, "Credential fixture for the doctor tests."),
    var("THEGN_TEST_DOCTOR_VERCEL_TOKEN2", Test, "Credential fixture for the doctor tests."),
    var("THEGN_TEST_ENV_GUARD_REPEAT", Test, "Fixture for the environment guard tests."),
    var("THEGN_TEST_EXPAND_MISSING", Test, "Fixture for the config expansion tests."),
    var("THEGN_TEST_EXPAND_TOKEN", Test, "Fixture for the config expansion tests."),
    var("THEGN_TEST_FORGE_CONNECTIVITY_CHILD", Test, "Test fixture."),
    var("THEGN_TEST_FORK_AGENT_ENV", Test, "Test fixture."),
    var("THEGN_TEST_IROH_BAD_FLAG", Test, "Fixture for the iroh host config tests."),
    var("THEGN_TEST_IROH_BAD_WS", Test, "Fixture for the iroh host config tests."),
    var("THEGN_TEST_IROH_GOOD", Test, "Fixture for the iroh host config tests."),
    var("THEGN_TEST_ISOLATED_EXTRA", Test, "Test fixture."),
    var("THEGN_TEST_JOBS_TOKEN", Test, "Credential fixture for the selected runner tests."),
    var("THEGN_TEST_JOBS_TOKEN_NEVER_SET", Test, "Credential fixture for the selected runner tests."),
    var("THEGN_TEST_KANEO_BLANK_KEY", Test, "Credential fixture for the Kaneo tests."),
    var("THEGN_TEST_KANEO_SET_KEY", Test, "Credential fixture for the Kaneo tests."),
    var("THEGN_TEST_KANEO_UNSET_KEY", Test, "Credential fixture for the Kaneo tests."),
    var("THEGN_TEST_LAUNCH_COUNT", Test, "Test fixture."),
    var("THEGN_TEST_MANAGED_SSH_RACE_DIR", Test, "Child-process input for the managed SSH race tests."),
    var("THEGN_TEST_MANAGED_SSH_RACE_GATE", Test, "Child-process input for the managed SSH race tests."),
    var("THEGN_TEST_MANAGED_SSH_RACE_OUT", Test, "Child-process input for the managed SSH race tests."),
    var("THEGN_TEST_MANAGED_SSH_RACE_ROLE", Test, "Child-process input for the managed SSH race tests."),
    var("THEGN_TEST_MANAGED_SSH_RACE_SNAPSHOT", Test, "Child-process input for the managed SSH race tests."),
    var("THEGN_TEST_MANAGED_SSH_SCOPE_RACE_GATE", Test, "Child-process input for the managed SSH race tests."),
    var("THEGN_TEST_MANAGED_SSH_SCOPE_RACE_HOMES", Test, "Child-process input for the managed SSH race tests."),
    var("THEGN_TEST_MANAGED_SSH_SCOPE_RACE_KEY", Test, "Child-process input for the managed SSH race tests."),
    var("THEGN_TEST_MANAGED_SSH_SCOPE_RACE_LOCK_DIR", Test, "Child-process input for the managed SSH race tests."),
    var("THEGN_TEST_MANAGED_SSH_SCOPE_RACE_OUT", Test, "Child-process input for the managed SSH race tests."),
    var("THEGN_TEST_MANAGED_SSH_SCOPE_RACE_ROLE", Test, "Child-process input for the managed SSH race tests."),
    var("THEGN_TEST_MIGRATION_POLICY_CHILD_CASE", Test, "Test fixture."),
    var("THEGN_TEST_OUTAGE_NETNS", Test, "Marks the network-namespace child of `host/tests/remote_tui_outage_process.rs`."),
    var("THEGN_TEST_PROFILE_MARKER", Test, "Test fixture."),
    var("THEGN_TEST_REMOTE_HOME", Test, "Test fixture."),
    var("THEGN_TEST_RESIDENT_NATIVE_CHILD", Test, "Test fixture."),
    var("THEGN_TEST_SIGNER_STARTED", Test, "Child-process input for the background commit tests."),
    var("THEGN_TEST_STDIN_HOLDER_CLEANUP", Test, "Child-process input for the background commit tests."),
    var("THEGN_TEST_STDIN_HOLDER_EXE", Test, "Child-process input for the background commit tests."),
    var("THEGN_TEST_STDIN_HOLDER_EXITED", Test, "Child-process input for the background commit tests."),
    var("THEGN_TEST_STDIN_HOLDER_READY", Test, "Child-process input for the background commit tests."),
    var("THEGN_TEST_THE3516_UNSET_PUSH_URL", Test, "Test fixture."),
    var("THEGN_TEST_UNSET_CALENDAR_TOKEN_486", Test, "Test fixture."),
    var("THEGN_TEST_VALUE", Test, "Test fixture."),
    var("THEGN_THEME_ACCENT", Overlay, "Sets `theme.accent`."),
    var("THEGN_THEME_AGENT_GLYPHS", Overlay, "Sets `theme.agent_glyphs`."),
    var("THEGN_THEME_BORDER", Overlay, "Sets `theme.colors.border`."),
    var("THEGN_THEME_COLOR", Overlay, "Sets `theme.color`."),
    var("THEGN_THEME_FOCUS_BORDER", Overlay, "Sets `theme.focus_border`."),
    var("THEGN_THEME_GLYPHS", Overlay, "Sets `theme.glyphs`."),
    var("THEGN_TRACE_FILE", Public, "Absolute path of the trace file for the stdio bridge commands."),
    var("THEGN_UPDATE_CHECK", Overlay, "Sets `update.check`."),
    var("THEGN_UPDATE_RATCHETS", Test, "Set to 1 to rewrite the protocol API ratchet lists."),
    var("THEGN_UPDATE_SNAPSHOTS", Test, "Set to rewrite the wire snapshots."),
    var("THEGN_VERCEL_REF", Test, "Fixture for the tests in `svc/src/vercel/provider_tests.rs`."),
    var("THEGN_VPS_LIVE_ACCOUNT_LABEL", Test, "Input for the live VPS test."),
    var("THEGN_VPS_LIVE_EVIDENCE", Test, "Input for the live VPS test."),
    var("THEGN_WATCH_PR_INTERVAL", Overlay, "Sets `watch.pr_interval_secs`."),
    var("THEGN_WEATHER_ENABLED", Overlay, "Sets `weather.enabled`."),
    var("THEGN_WITH_PROGRAM_SET", Test, "Fixture for the tests in `core/src/util.rs`."),
    var("THEGN_WORKERS_IDLE_ARCHIVE_AFTER_SECS", Overlay, "Sets `workers.idle_archive_after_secs`."),
    var("THEGN_WORKSPACE", Child, "Project (workspace) that a hook runs for."),
    var("THEGN_WORKSPACES_DIR", Overlay, "Deprecated name for `THEGN_PROJECTS_DIR`."),
    var("THEGN_WORKTREE", Child, "Path of the worktree the process belongs to."),
    var("THEGN_WORKTREES_DIR", Overlay, "Sets `worktrees_dir`."),
    var("THEGN_WORKTREE_AUTO_SUSPEND_SECS", Overlay, "Sets `worktree.auto_suspend_secs`."),
    var("THEGN_WORKTREE_MODE", Overlay, "Sets `worktree_mode`."),
    var("THEGN_WRAP_TERMINATION_CHILD", Test, "Marks the child process of a test in `host/src/seg.rs`."),
    var("THEGN_WS_CLEAR", Public, "Set it to clear the whole screen on a project switch."),
    var("THEGN_YAZI_BIN", Public, "Path of the pinned yazi used when `drawer.command` is empty."),
    var("THEGN_ZDOTDIR_USER", Child, "The user's own `ZDOTDIR`, kept while zsh loads thegn's integration."),
];

#[cfg(test)]
#[path = "env_contract_tests.rs"]
mod tests;
