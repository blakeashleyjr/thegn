//! thegn-host — the native terminal compositor.
//!
//! Phase 1 (the GO/NO-GO spike): a tokio event loop driving a single
//! portable-pty pane through a `PaneEmulator` grid, composited into a termwiz
//! `Surface` that diff-flushes to the outer terminal (the "no-flash" mechanism).

// doctor's JSON report is one large serde_json::json! literal.
#![recursion_limit = "256"]

mod actions;
mod agent;
mod agent_configs;
mod agent_exec_config;
mod agent_home;
mod agent_integrate;
mod agent_output;
mod agent_run;
mod agent_ssh;
mod agent_teardown;
mod alerts;
mod apps;
mod attention_status;
mod atuin_history;
mod automation_arming;
mod automation_budget;
mod automation_events;
mod automation_executor;
mod automation_issue;
mod automation_pipeline;
mod automation_proposal;
mod automation_runtime;
mod automation_schedule;
mod autopilot_driver;
mod autoscale;
mod bar_nav;
mod blast_radius;
mod borders;
mod bounded_git_probe;
mod branch_cache;
mod bridge_sup;
mod build_cache;
mod calendar_docs;
mod canonical_history;
mod caps;
mod caret;
#[cfg(test)]
mod caret_ratchet_tests;
use thegn_ui_core::center;
mod channel_state;
mod chrome;
mod chrome_text;
mod ci_flight;
mod ci_refresh;
mod cli_help;
mod client_caps;
mod client_prefs;
mod clipboard;
mod close_teardown;
mod cmd;
#[cfg(test)]
mod command_discoverability;
mod command_intent;
mod compat;
mod complete;
mod completions_health;
mod compositor;
mod fold_cancel;
mod gate_capture;
mod gate_sandbox;
mod heavy_slot;
#[cfg(test)]
mod session_structural_ratchet_tests;
#[cfg(test)]
mod tmp_root_ratchet_tests;
// THE-505 process-source capture, wired through `config_startup`.
mod config_capture;
mod config_source;
mod config_startup;
mod connectivity_gate;
mod control_handle;
mod copymode;
mod cpu_attrib_index;
mod daemon;
mod db_maintain;
mod db_task;
mod desktop_notify;
mod detail;
mod devcontainer_provider;
mod diag;
mod diff_view;
mod diff_watch;
mod direnv_warm;
mod drag_hit;
mod dragdrop;
mod drawer_state;
mod e2e_freeze;
mod egress_admit;
mod element;
// Moved to `thegn-term`; the import keeps every `crate::emulator::…` path.
use thegn_term::emulator;
mod env_halt;
mod env_ui;
mod env_wizard;
mod escape;
mod fd_limit;
mod fff_backend;
mod fleet_read;
#[cfg(test)]
mod flood_sched_tests;
mod fly_reaper;
mod focus;
mod font;
mod forge_handle;
mod forward;
mod frame_write;
mod frame_writer;
mod git_audit;
mod git_handle;
mod git_watch;
mod git_worktree;
mod gitmut;
mod glyph_refresh;
mod glyph_types;
mod graphics;
mod handlers;
mod help;
mod hibernator;
mod hook_run;
mod host_flow;
mod host_provision;
mod host_ui;
mod hover;
mod hydrate;
mod hydrate_calendar;
mod hydrate_feed;
mod hydrate_fleet;
mod hydrate_schedule;
mod hydrate_semantic;
mod hydrate_terminal;
mod hydrate_tracker;
mod hydrate_tuning;
mod i18n_surface;
mod ide_handoff;
#[allow(dead_code)] // Consumed by the comparison preview integration follow-up.
mod image_baseline;
use thegn_ui_core::idle_poll;
mod ingress_budget;
mod input;
mod integrate;
mod iroh_home;
mod keyhint;
mod keymap;
mod keymap_merge;
mod keymap_specs;
mod kitty_relay;
mod launch_notice;
mod layer;
mod layout;
mod layout_spec;
mod lead;
mod lifecycle;
mod loading;
mod loc_scan;
mod logotype;
mod loop_policy;
mod lsp;
mod lsp_admission;
mod machine0_bridge;
mod maintenance_status;
mod managed_ssh_rotation;
mod managed_tool;
mod mascot;
mod masthead;
mod mcp_proxy;
mod measure;
mod media_art;
mod media_ctl;
#[path = "handlers/media_panel.rs"]
mod media_panel;
mod media_secret;
mod media_watch;
mod mem;
mod mem_watch;
mod menu;
mod merge_driver;
mod merge_lifecycle;
mod merge_notify;
mod merge_ops;
mod merge_remote;
mod merge_sweep;
mod metrics;
mod mise_provider;
mod model_credential_prompt;
mod model_eq;
mod model_proxy_daemon;
mod monitor;
mod monitor_action;
mod monitor_pipeline;
mod monitor_sampler;
mod mousefilter;
mod naming;
mod nav;
mod nix_signing;
mod nixcache;
mod notification_delivery;
mod notification_sound;
mod notify;
mod onboarding;
mod owl;
mod palette;
mod pane;
mod pane_drag;
mod pane_pty;
mod pane_recovery;
mod pane_source;
mod pane_writer;
mod panel;
mod panel_git_cache;
mod panel_header_cache;
mod panel_util;
mod panes;
mod parity;
mod perf;
mod perf_log;
mod perf_lsp;
mod perf_rt;
mod perf_timing;
#[cfg(test)]
mod perf_workloads;
#[cfg(test)]
mod perf_workloads_pty;
mod pins;
mod pipeline_board;
mod placement_flow;
mod platform;
#[cfg(test)]
mod platform_ratchet_tests;
mod plugin_damage;
mod plugin_providers;
mod plugin_row_sync;
mod plugin_stats;
mod plugins;
mod pool_lease;
mod pr_agent_lease;
mod pr_authorship;
mod pr_driver;
mod pr_head_outcome;
mod pr_view;
use thegn_ui_core::predict;
mod preview;
mod preview_fetch;
mod preview_forward;
mod preview_gfx;
mod preview_jobs;
mod preview_pane;
mod preview_render;
mod preview_retry;
mod preview_watch;
#[allow(dead_code)] // Consumed by the private-workspace importer integration follow-up.
mod private_workspace_candidate;
mod probe;
mod proc_worker;
#[cfg(test)]
mod proc_workload;
#[cfg(test)]
mod proc_workload_alloc;
mod producer_yield;
mod profile;
mod provider_factory;
mod provider_git;
mod provider_identity_marker;
mod provider_route;
mod provider_workdir;
mod provision_bg;
mod provision_gate;
mod provision_overlap;
mod provision_recover;
mod pty_drain;
mod push_notify;
#[cfg(feature = "iroh")]
mod qr;
mod queries;
mod quit_cancel;
mod rasterize;
mod reaper_policy;
mod recorder;
mod refresh_schedule;
mod remote_enqueue_auth;
mod remote_health_sampler;
mod remote_mode;
mod remote_poll;
mod remote_session_reaper;
mod remote_sync;
mod remote_term;
use thegn_ui_core::render_plan;
mod replay;
mod replay_overlay;
mod repo_index;
mod repo_issues;
mod resource_reader;
mod review_handoff;
mod review_rows;
mod review_task_handoff;
mod revtunnel;
mod run;
mod sandbox_admission;
mod sandbox_events;
mod sandbox_failure;
mod sandbox_fallback_memo;
mod sandbox_gc_gate;
mod sandbox_profile_ui;
mod sandbox_start;
mod scan_pool;
mod sched;
mod search;
mod search_apply;
mod search_everywhere;
mod search_overlay;
mod search_sources;
mod search_worker;
mod secret;
mod secret_seal;
mod sections;
mod seg;
mod selected_runner;
mod sequence;
mod session;
mod session_handle;
mod share;
mod shell_snippet;
mod sidebar;
mod sidebar_detail;
mod sidebar_freeze;
mod sidebar_help;
mod sidebar_keytable;
mod sidebar_mq;
mod sidebar_order;
mod sidebar_pipeline;
mod sidebar_view;
mod skill_seed;
mod snapshot;
mod snapshot_slot;
mod spawn_progress;
#[cfg(test)]
mod spawn_ratchet_tests;
mod sprite_bridge;
mod sprites_reaper;
mod ssh_probe;
mod ssh_seed;
mod ssh_shim;
mod stage_prompt;
mod stage_worker_hold;
mod stale_daemon;
mod startup_heal;
mod state_gc;
#[cfg(target_os = "linux")]
mod systemd_secret_exec;
mod tab_titles;
mod worktree_discovery;
// THE-603 is an unwired capture primitive; THE-592 owns future startup admission.
#[allow(dead_code)]
mod state_host_capture;
mod statusbar_badges;
mod statusbar_fit;
mod statusbar_left;
mod structural;
mod structural_diff;
mod subsystem;
mod tabbar_env;
mod task;
mod telemetry;
mod terminal_search_worker;
mod terminal_wizard;
#[cfg(test)]
mod testenv;
mod testkit;
mod theme_builder;
mod theme_rename;
mod theme_store;
mod toast;
mod toolchain_ui;
mod ui_waker;
mod update_notice;
mod usage_budget;
mod vercel_bridge;
mod vercel_login;
mod vercel_pull_marker;
mod vercel_reaper;
mod view_feed;
mod voice;
mod voice_worker;
mod vps_bridge;
mod vps_reaper;
mod warmcache;
mod welcome;
mod wire;
mod wizard;
mod worker_failure;
mod worker_reaper;
#[allow(dead_code)] // Consumed by the cloud-worker sidebar/fleet/inbox wiring follow-up (THE-2880).
mod worker_ui;
mod workspace_create;
mod workspace_identity;
mod workspace_picker;
mod workspace_pool;
mod workspace_switch_prep;
mod worktree_admission;
mod worktree_lifecycle;
mod worktree_snapshot;
mod zone_ui;

use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser, Clone)]
#[command(
    name = "thegn",
    version,
    about = "thegn — terminal-native worktree IDE"
)]
pub struct Cli {
    /// Select an installation before any other arguments.
    #[arg(long, value_enum)]
    instance: Option<cmd::instance::Instance>,

    #[arg(long, global = true)]
    pub config: Option<PathBuf>,

    #[arg(long, global = true)]
    pub log_level: Option<String>,

    /// Override a config value (e.g. `--set theme.accent=cyan --set drawer.height=15`)
    #[arg(long = "set", global = true, value_name = "KEY=VALUE")]
    pub overrides: Vec<String>,

    /// Run under a named **profile** — a whole-process firewall (separate
    /// state/DB, config overlay, credentials): e.g. `--profile work`. Falls back
    /// to `THEGN_PROFILE`; absent / `default` keeps today's shared paths.
    #[arg(long, global = true, value_name = "NAME")]
    pub profile: Option<String>,

    /// Connect the interactive TUI to a remote daemon: an origin
    /// (`https://host`, `host:port`, token from `THEGN_CONNECT_TOKEN`) or a
    /// saved direct peer (`peer:NAME`). Falls back to `THEGN_CONNECT`.
    #[arg(long, global = true, value_name = "ORIGIN|peer:NAME")]
    pub connect: Option<String>,

    /// A non-interactive subcommand. With none, launch the compositor.
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// The non-interactive CLI verbs the single binary still exposes. Bare
/// `thegn` (no subcommand) launches the interactive compositor.
#[derive(Subcommand, Clone)]
pub enum Command {
    /// Resolve and select a stable or dev installation.
    Instance {
        #[command(subcommand)]
        action: cmd::instance::Action,
    },
    /// Experimental microphone dictation setup, status, and model store.
    Voice {
        #[command(subcommand)]
        action: cmd::voice::Action,
    },
    /// Inspect trusted automation rules or dry-run an event fixture.
    Automations {
        #[command(subcommand)]
        action: cmd::automations::Action,
    },
    /// The automations kill switch (pause, resume), and the Lead's status.
    Lead {
        #[command(subcommand)]
        action: cmd::lead::Action,
    },
    /// Drive cloud workers: agents on a provider thegn cannot shell into.
    Worker {
        // Boxed: `worker spawn` carries a dozen flags, and an unboxed payload
        // grows every `Command` value parser tests keep on the stack.
        #[command(subcommand)]
        action: Box<cmd::worker::Action>,
    },
    /// The native inbox (mail, Todoist, any command)
    Inbox {
        #[command(subcommand)]
        action: cmd::inbox::Action,
    },
    /// GitHub PR data + actions for a worktree.
    Pr {
        #[command(subcommand)]
        action: cmd::pr::Action,
    },
    /// GitHub Issue data + actions for a worktree.
    Issue {
        #[command(subcommand)]
        action: cmd::issue::Action,
    },
    /// Kaneo project-management: login, projects, board, task actions.
    Kaneo {
        #[command(subcommand)]
        action: cmd::kaneo::Action,
    },
    /// Agent-dispatch roster (THE-57): list / advance the durable orchestration
    /// ledger a supervisor resumes from.
    Dispatch {
        #[command(subcommand)]
        action: cmd::dispatch::Action,
    },
    /// Plan a stop for work owned by a registered project or worktree.
    Stop {
        #[command(flatten)]
        args: cmd::stop::Args,
    },
    /// Pipeline supervisor: the mechanical half of a `[[pipeline.stages]]` chart
    /// — what it would validate, advance or land, and why. Read-only.
    Supervise {
        #[command(subcommand)]
        action: cmd::supervise::Action,
    },
    /// Opt-in issue-to-PR supervisor; `status` is read-only and never starts work.
    Autopilot {
        #[command(subcommand)]
        action: cmd::autopilot::Action,
    },
    /// Cross-provider CI/CD inspection: runs, jobs, logs, trigger/rerun/cancel.
    Ci {
        #[command(subcommand)]
        action: cmd::ci::Action,
    },
    /// Workspace-wide search & replace (textual + structural; `--replace`
    /// prints a plan, `--apply` writes through the guarded path).
    Search(cmd::search::Args),
    /// Check or rewrite private strings in worktree files.
    Scrub(cmd::scrub::ScrubArgs),
    /// Theme interactive switcher.
    Theme {
        #[command(subcommand)]
        action: cmd::theme::Action,
    },
    /// Expose a worktree-local port at a public URL (`[share]`).
    Share {
        #[command(subcommand)]
        action: cmd::share::Action,
    },
    /// Inspect auto port forwards / browser previews (`[forward]`).
    Forward {
        #[command(subcommand)]
        action: cmd::forward::Action,
    },
    /// Release tooling (`release prepare`).
    Release {
        #[command(subcommand)]
        action: cmd::release::Action,
    },
    /// Worktree lifecycle + inspection (`wt list|diff|disk|clean`).
    Wt {
        #[command(subcommand)]
        action: cmd::wt::Action,
    },
    /// Repo discovery, history, trust and offline registry pruning
    /// (`repo list|recent|trust|provenance|forget`).
    Repo {
        #[command(subcommand)]
        action: cmd::repos::Action,
    },
    /// Focus a repo in the running instance (DB-mailbox intent, ~1s pickup),
    /// or launch the compositor onto it when none is running.
    Open {
        /// Repo path (any dir inside it) or a unique repo basename.
        repo: String,
        /// Only record the pointer / intent; never launch the compositor.
        #[arg(long)]
        no_launch: bool,
        /// Apply a configured `[[presets]]` shape to the focused worktree on
        /// arrival (name only; an unknown name exits 3).
        #[arg(long)]
        preset: Option<String>,
    },
    /// Hidden legacy spelling of `wt diff` (kept working forever).
    #[command(hide = true)]
    Diff {
        #[command(flatten)]
        args: cmd::wt::DiffArgs,
    },
    /// Hidden legacy spelling of `wt list` (kept working forever).
    #[command(hide = true)]
    List {
        #[command(flatten)]
        args: cmd::wt::ListArgs,
    },
    /// Ranked, budgeted repo map of a worktree's indexed entities (functions,
    /// types, …) grouped by file — the outline coding agents inject for context.
    /// Reads the tree-sitter entity index (no language server needed), building
    /// it inline and capped on first use.
    Map {
        /// Worktree to map (default: the current worktree).
        #[arg(long)]
        worktree: Option<String>,
        /// Line budget for the map (default: `[semantic] map_budget_lines`).
        #[arg(long)]
        budget: Option<usize>,
        /// Narrow to one file's outline (path relative to the worktree).
        #[arg(long)]
        file: Option<String>,
        /// Emit one JSON document instead of the human-readable map.
        #[arg(long)]
        json: bool,
    },
    /// Batch-fold queued branches into the repo's target branch, landing clean
    /// ones and deferring conflicts (`[merge_queue]`, the fold-actor).
    ///
    /// Folds the branches you enqueued with `thegn merge add`. `--all` widens it
    /// to every *eligible* worktree branch — meaning every clean one not already
    /// on the target, which includes work still in progress, so it lands branches
    /// nobody nominated. Prints its plan and confirms first; `--dry-run` shows the
    /// plan and stops.
    Integrate {
        #[command(flatten)]
        args: cmd::integrate::IntegrateArgs,
    },
    /// Land the current worktree's branch onto the repo's target branch (`main`)
    /// via the fold-actor: fold in the object DB, gate, then advance the target
    /// ref by compare-and-swap — no target checkout needed, so it works even when
    /// the main checkout is read-only. The blessed one-shot alternative to
    /// `git checkout main && git merge`.
    Land {
        #[command(flatten)]
        target: cmd::target::WorktreeTarget,
        #[command(flatten)]
        trust_gate: cmd::target::TrustGateArgs,
        /// Destroy a provider worktree's sandbox after landing (once its commits
        /// are local). By default the sandbox is kept: it may hold state that
        /// exists nowhere else.
        #[arg(long)]
        release_sandbox: bool,
    },
    /// Agent-driven merge queue: assign branches (`merge add`) and drain them one
    /// by one (`merge drain`), dispatching a headless CLI agent to resolve
    /// conflicts / fix the build (`[merge_queue]`).
    Merge {
        #[command(subcommand)]
        action: cmd::merge::Action,
    },
    /// Hidden legacy spelling of `wt disk` (kept working forever).
    #[command(hide = true)]
    Disk {
        #[command(flatten)]
        args: cmd::wt::DiskArgs,
    },
    /// Hidden legacy spelling of `wt clean` (kept working forever).
    #[command(hide = true)]
    Clean {
        #[command(flatten)]
        args: cmd::wt::CleanArgs,
    },
    /// Hidden legacy spelling of `repo list` (kept working forever).
    #[command(hide = true)]
    Repos {
        /// Emit one JSON array of paths instead of plain lines.
        #[arg(long)]
        json: bool,
    },
    /// Hidden legacy spelling of `repo recent` (kept working forever).
    #[command(hide = true)]
    Recent {
        /// How many repos to list (default 20).
        count: Option<u32>,
        /// Emit one JSON array of paths instead of plain lines.
        #[arg(long)]
        json: bool,
    },
    /// Hidden legacy spelling of `repo trust` (kept working forever).
    #[command(hide = true)]
    RepoTrust {
        /// Repo path (default: current directory).
        path: Option<String>,
        /// Approve a pending request by its id.
        #[arg(long)]
        approve: Option<String>,
        /// Revoke a recorded decision by its id.
        #[arg(long)]
        revoke: Option<String>,
    },
    /// Inspect the effective (layered) configuration.
    Config {
        #[command(subcommand)]
        action: cmd::config::Action,
    },
    /// Credential broker: store/remove/list/migrate/seal/audit secrets, rotate SSH keys.
    Secret {
        #[command(subcommand)]
        action: cmd::secret::Action,
    },
    /// Inventory configured credential sources and inspect their audit history.
    Creds {
        #[command(subcommand)]
        action: Option<cmd::creds::Action>,
    },
    /// Model proxy: status/stats (read), start/stop (admin) — tier routing,
    /// failover, cost accounting. Opt-in via `[model_proxy]`.
    Proxy {
        #[command(subcommand)]
        action: cmd::proxy::Action,
    },
    /// Inspect and select named execution environments (`[env.<name>]`).
    Env {
        #[command(subcommand)]
        action: cmd::env::Action,
    },
    /// Manage zones (workspace groups with credential/egress/budget sub-scoping).
    Zone {
        #[command(subcommand)]
        action: cmd::zone::Action,
    },
    /// Manage programs (multi-repo groups — grouping only, no policy; distinct
    /// from the one-repo project UI and tracker `[issues] project_key`).
    #[command(name = "program", visible_alias = "project")]
    Project {
        #[command(subcommand)]
        action: cmd::project::Action,
    },
    /// Inspect the placement engine: per-host resources (declared / reserved /
    /// measured), decision dry-runs, and recorded decision traces.
    Placement {
        #[command(subcommand)]
        action: cmd::placement::Action,
    },
    /// Provider sandbox inventory and the durable agent lane queue.
    Fleet {
        #[command(subcommand)]
        action: cmd::fleet::Action,
    },
    /// Run a typed build/test/lint recipe on the project's selected runner
    /// (`[jobs] runner`) and exit with its exit code.
    Job {
        #[command(subcommand)]
        action: cmd::job::Action,
    },
    /// Per-account AI usage (rate-limit windows) as a table or JSON.
    Usage(cmd::usage::Args),
    /// What is in effect for this workspace or worktree, and why (settings with their layer, stats).
    Info(cmd::info::Args),
    /// Inspect and provision `[host.<name>]` machines (the once-per-host
    /// lifecycle behind fast remote OCI sandboxes).
    Host {
        #[command(subcommand)]
        action: cmd::host::Action,
    },
    /// Inspect configured SSH builders and decide whether they can take work.
    Builder {
        #[command(subcommand)]
        action: cmd::builder::Action,
    },
    /// BugStalker debugger: list adapters, install/pin `bs`, inspect its path,
    /// or start a session (`debug run <program>` / `debug attach <pid>`).
    Debug {
        #[command(subcommand)]
        action: cmd::debug::Action,
    },
    /// User-declared MCP servers (`[mcp_servers.<name>]`): list, emit the
    /// `mcpServers` settings block, or install a server's binary (grant-checked).
    Mcp {
        #[command(subcommand)]
        action: cmd::mcp::Action,
    },
    /// Install the pinned native agent-browser CLI; Chrome remains explicit.
    Browser {
        #[command(subcommand)]
        action: cmd::browser::Action,
    },
    /// Coding-agent introspection: `sessions` lists the sessions each configured
    /// harness recorded locally (the `agent.sessions` capability).
    Agent {
        #[command(subcommand)]
        action: cmd::agent::Action,
    },
    /// Embedded and configured agent skills: list, show, and seed worktrees.
    Skills {
        #[command(subcommand)]
        action: cmd::skills::Action,
    },
    /// The capability catalog as a generic client: `list`, `schema`,
    /// `call <cap>` (catalog-driven HTTP over the control socket).
    Api {
        #[command(subcommand)]
        action: cmd::api::Action,
    },
    /// Inspect and validate configured plugins: `list`, `check`.
    Plugin {
        #[command(subcommand)]
        action: cmd::plugin::Action,
    },
    /// Print the exact sandbox argv for a worktree (for debugging).
    SandboxArgv {
        #[command(flatten)]
        target: cmd::target::WorktreeTarget,
    },
    /// Inspect and control the local container estate: `ls`, `ctl`, `logs`,
    /// `gc` (orphan sweep), and `prune` (thegn-owned stopped containers plus
    /// `thegn.managed` images/volumes, local or `--host`). Owned-only writes;
    /// cleanup never runs on a schedule.
    Sandbox {
        #[command(subcommand)]
        action: cmd::sandbox::Action,
    },
    /// Push, list, dismiss, or read notifications (plugin/script API).
    Notify {
        #[command(subcommand)]
        action: cmd::notify::Action,
    },
    /// Tail or query the thegn log file (plugin/script API).
    Logs {
        #[command(subcommand)]
        action: cmd::logs::Action,
    },
    /// Inspect and check keybindings: `list`, `validate`, `hints`.
    Keys {
        #[command(subcommand)]
        action: cmd::keys::Action,
    },
    /// Report detected terminal capabilities and the resulting feature
    /// degradation (color depth, glyphs, undercurl, mouse) — plus thegn's own
    /// version/channel/build, the daemon's reachability, and the log sinks.
    /// `doctor bundle` writes a redacted support archive.
    Doctor {
        /// Emit machine-readable JSON instead of the text report.
        #[arg(long)]
        json: bool,
        /// Exit nonzero when a launch-claim precondition is false.
        #[arg(long)]
        strict: bool,
        /// Remove registry rows proven stale after showing the dry-run plan by default.
        #[arg(long)]
        fix: bool,
        /// Repair the detected terminal's Ctrl+Shift+C copy binding after confirmation.
        #[arg(long)]
        fix_terminal: bool,
        /// Print the tailnet name and control URL verbatim. Doctor redacts them
        /// by default (`***redacted***`) because its output gets pasted into
        /// issues; this flag (alias `--unredacted`) opts into identifying detail.
        #[arg(long, alias = "unredacted")]
        full: bool,
        /// A doctor sub-verb (e.g. `bundle`). With none, print the report.
        #[command(subcommand)]
        action: Option<cmd::doctor::Action>,
    },
    /// Inspect or tidy the state database and its recovery copies.
    Db {
        #[command(subcommand)]
        action: cmd::db::Action,
    },
    /// Launch the compositor straight into the onboarding wizard (forge auth,
    /// issue trackers, hosts, sandbox, appearance). Re-runnable any time.
    Setup,
    /// Emit the shell-completion registration shim (bash/zsh/fish/elvish/
    /// powershell) for the invoked binary name — `thegn completions zsh >
    /// …/_thegn`. The shim asks this binary on every `<TAB>`, so command
    /// structure can never go stale and worktree/repo/session names complete
    /// live. `--static` emits the old self-contained script instead.
    Completions {
        shell: clap_complete::Shell,
        /// Emit a self-contained script (structure only, no live values)
        /// instead of the shim. The documented degradation path.
        #[arg(long = "static")]
        static_: bool,
    },
    /// Serve this machine's thegn to remote thin clients: runs the pane
    /// daemon in the foreground with a TCP control listener (HTTP/WS,
    /// scoped bearer tokens) and prints a single-use pairing URL. The backend
    /// is loopback-only unless a strict terminator/tunnel topology or the
    /// explicitly unsafe plaintext escape hatch is selected.
    Serve {
        /// TCP bind address (defaults to `[serve] bind`, e.g. 127.0.0.1:5380).
        #[arg(long)]
        bind: Option<String>,
        /// Skip minting + printing the startup pairing URL.
        #[arg(long)]
        no_pair_url: bool,
        /// Permit plaintext on a non-loopback bind. Exposes bearer credentials,
        /// terminal contents, and commands to network interception.
        #[arg(long)]
        unsafe_allow_plaintext_non_loopback: bool,
        /// Host clients dial; overrides `[serve] advertise_host`.
        #[arg(long)]
        advertise_host: Option<String>,
        /// Port clients dial; overrides `[serve] advertise_port`.
        #[arg(long)]
        advertise_port: Option<u16>,
        /// Enable a separate direct-only Iroh control listener; never uses relays or lookup.
        #[cfg(feature = "iroh")]
        #[arg(long)]
        iroh_direct: bool,
        /// Enable the Iroh control listener with the `[serve.iroh]` relay policy (dev channel).
        #[cfg(feature = "iroh")]
        #[arg(long, conflicts_with = "iroh_direct")]
        iroh_relay: bool,
    },
    /// Drive a running pane daemon: list sessions, send input, dump
    /// snapshots, stream output, inspect relay leases.
    Session {
        #[command(subcommand)]
        action: cmd::session::SessionAction,
    },
    /// Stream the daemon's filtered live event feed (`events tail`).
    Events {
        #[command(subcommand)]
        action: cmd::events::Action,
    },
    /// Follow the daemon's view topics: sessions, worktrees, panels, status
    /// (`views tail`).
    Views {
        #[command(subcommand)]
        action: cmd::views::Action,
    },
    /// Attach to a running local session over the pane daemon's unix socket —
    /// the local thin client. With no argument, lists live sessions to pick
    /// from; with a session id, grabs it interactively (raw keystrokes in, PTY
    /// bytes out). Detach with Ctrl-\ — the work keeps running under the
    /// daemon. Local-only: never dials the TCP `serve` listener.
    Attach {
        /// Session id to attach to (see `thegn attach` with no argument).
        session: Option<String>,
    },
    /// Manage pairing credentials for thin clients (mint codes, list,
    /// approve, revoke). Works with or without a running daemon.
    Pair {
        #[command(subcommand)]
        action: cmd::pair::PairAction,
    },
    /// Hidden: run the pane daemon — the control-plane process that owns
    /// portable-pty sessions so they survive UI clients detaching. Spawned
    /// lazily by the first attach (`[daemon] enabled`, `thegn serve`, or the
    /// `session` verbs); the unix socket is the single-instance lock. Bare
    /// `thegn daemon` runs it in the foreground; `thegn daemon
    /// start|status|restart|stop` control the background one.
    #[command(hide = true)]
    Daemon {
        /// Control-socket override (defaults per `[daemon] socket`).
        #[arg(long)]
        socket: Option<std::path::PathBuf>,
        /// A daemon control verb; omit to RUN the daemon in the foreground.
        #[command(subcommand)]
        action: Option<cmd::daemon::DaemonAction>,
    },
    /// Hidden: run the resident bridge agent over stdio. The host spawns this
    /// *inside* a remote env (`ssh … thegn bridge`, `sprite exec … thegn
    /// bridge`); it speaks the framed bridge protocol (git/fs/proc) on stdin/
    /// stdout. Not for interactive use — stdout is the protocol channel.
    #[command(hide = true)]
    Bridge,
    /// Hidden: run the reverse-tunnel agent over stdio. The host spawns this
    /// *inside* a remote env; it binds `127.0.0.1:<port>` in the sandbox and
    /// multiplexes every connection to that port back to the host (which dials the
    /// real target, e.g. the host nix cache) over this stdio channel. stdout is
    /// the protocol channel — not for interactive use.
    #[command(hide = true)]
    BridgeRevtunnel {
        /// Loopback port to listen on inside the sandbox.
        port: u16,
        /// Write-stall deadline in seconds; 0 runs as 60 seconds.
        #[arg(long)]
        write_stall_secs: Option<u64>,
        /// Idle deadline in seconds; 0 disables it.
        #[arg(long)]
        idle_secs: Option<u64>,
        /// Total lifetime deadline in seconds; 0 disables it.
        #[arg(long)]
        lifetime_secs: Option<u64>,
        /// Per-run connection cap (`forward.reverse_max_connections`); 0
        /// rejects every connection. Defaults to 256.
        #[arg(long)]
        max_connections: Option<usize>,
    },
    /// Hidden: ssh `ProxyCommand` for a provider env with `connect = "ssh"`. Opens
    /// the provider's TCP-over-WebSocket proxy to the in-sandbox `sshd`
    /// (`127.0.0.1:22`) and relays it on stdin/stdout, so a local `ssh` client
    /// gets a native session over the WSS. stdout is the ssh transport — not for
    /// interactive use.
    #[command(hide = true)]
    SpriteProxy {
        /// Worktree path (defaults to the current dir) — selects the env/sandbox.
        worktree: Option<String>,
        /// Rotation-only custody proof: expected provider kind.
        #[arg(long, hide = true)]
        expected_provider: Option<String>,
        /// Rotation-only custody proof: expected value-free account namespace.
        #[arg(long, hide = true)]
        expected_account: Option<String>,
        /// Rotation-only custody proof: expected sandbox id.
        #[arg(long, hide = true)]
        expected_instance: Option<String>,
    },
    /// Hidden: the VPS exec bridge (`vps-ssh [--provider-env <env>] <name> -- cmd…`) —
    /// the CLI prefix a VPS provider env's panes and control-plane reads run through. Resolves
    /// the instance IP (registry, then API) and execs `ssh` with the managed
    /// key + per-instance known_hosts.
    #[command(hide = true)]
    VpsSsh {
        /// Configured provider environment that owns this instance.
        #[arg(long, hide = true)]
        provider_env: Option<String>,
        /// The managed instance name (the resolved sandbox id).
        name: String,
        /// Command to run (empty ⇒ a login shell).
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        cmd: Vec<String>,
    },
    /// Hidden: the machine0 exec bridge (`machine0-ssh <name> -- cmd…`) — the CLI
    /// prefix a machine0 provider env's panes and control-plane reads run through.
    /// Resolves the VM IP + ssh user via the machine0 provider (`vm_get`; wakes a
    /// suspended VM only for an interactive pane) and execs `ssh`/`mosh`.
    #[command(hide = true)]
    Machine0Ssh {
        /// The machine0 VM name (the resolved sandbox id).
        name: String,
        /// Command to run (empty ⇒ a login shell).
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        cmd: Vec<String>,
    },
    /// Hidden: the sprites exec bridge (`sprite-exec <id> -- cmd…`) — the
    /// sprites (WSS-native) exec prefix, with no vendor `sprite` CLI. With a
    /// non-tty stdin it is the control-plane prefix (chrome git/gh/fs reads,
    /// the persisted worktree location): runs the command over the sprite's
    /// native exec API and relays its stdout. With a tty stdin it streams a
    /// PTY session (raw mode, resize, reattach across network drops) and exits
    /// with the remote code — or 75 when the stream is lost for good
    /// (`session list`: `cause:remote-exec-lost`).
    #[command(hide = true)]
    SpriteExec {
        /// The sprite sandbox id (the resolved provider id).
        id: String,
        /// Keep the sprite awake while the command runs, for at most this long
        /// (`90s`, `30m`, `4h`, or bare seconds; capped at 24h). Off by default.
        #[arg(long, value_name = "DUR", value_parser = parse_hold_duration)]
        hold: Option<std::time::Duration>,
        /// Start the command as a server-side session that outlives this
        /// client, print its session id and return. The sprite stays awake
        /// while it runs, for at most `--max`. Background work started with a
        /// plain exec (`nohup … &`) does not survive its session.
        #[arg(long, conflicts_with_all = ["hold", "attach", "status"])]
        detach: bool,
        /// With `--detach`: the longest the command may keep the sprite awake
        /// and run after this client leaves (default 4h; capped at 24h).
        #[arg(long, value_name = "DUR", value_parser = parse_hold_duration, requires = "detach")]
        max: Option<std::time::Duration>,
        /// Reattach to a detached session: stream its output from the start
        /// and exit with its code. A lost pane's session is attached
        /// interactively when stdin and stdout are terminals.
        #[arg(long, value_name = "SESSION", conflicts_with_all = ["hold", "status"])]
        attach: Option<String>,
        /// Print whether a detached session is running or its exit code.
        #[arg(long, value_name = "SESSION", conflicts_with = "hold")]
        status: Option<String>,
        /// Command to run (empty ⇒ a login shell).
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        cmd: Vec<String>,
    },
    /// Hidden: the Vercel Sandbox exec bridge (`vercel-exec <id> -- cmd…`) —
    /// the exec prefix of a vercel provider env, with no vendor CLI and no
    /// ssh. With a non-tty stdin it is the control-plane prefix (chrome
    /// git/gh/fs reads, the persisted worktree location): runs the command
    /// over the sandbox command API and relays its output, and never resumes
    /// a stopped sandbox (exits 75). With a tty stdin it resumes if needed and
    /// streams the `/interactive` PTY, falling back to stream mode. Resolves
    /// the API token itself, in-process.
    #[command(hide = true)]
    VercelExec {
        /// The Vercel sandbox name (the resolved provider id).
        id: String,
        /// Command to run (empty ⇒ a login shell).
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        cmd: Vec<String>,
    },
}

/// Relay a local `ssh` client's stdin/stdout to an in-sandbox `sshd` over the
/// provider's TCP-over-WebSocket proxy (the `sprite-proxy` ProxyCommand). Pumps
/// until either side closes; stdout carries the ssh transport verbatim. The
/// ProxyCommand exits nonzero when the remote stream drops, fails, or rejects it.
async fn sprite_proxy_relay(
    provider: thegn_svc::provider::Provider,
    id: String,
) -> anyhow::Result<()> {
    // Ensure the in-sandbox sshd is listening (idempotent; survives restarts).
    let _ = provider // best-effort: warm-up: open_proxy below reports the real failure
        .run_exec(
            &id,
            &[
                "/bin/sh".to_string(),
                "-lc".to_string(),
                agent::sprite_sshd_start_script(),
            ],
            None,
            &[],
        )
        .await;
    let stream = provider
        .open_proxy(&id, "127.0.0.1", agent::SPRITE_SSHD_PORT)
        .await?;
    pump_proxy(tokio::io::stdin(), tokio::io::stdout(), stream).await
}

/// Pump `input` → proxy and proxy → `output` until either side closes. When the
/// proxy ends (its server→client channel closes, or it stops accepting
/// client→server bytes) the driver's terminal state decides the result, so a
/// dropped or rejected stream exits nonzero.
async fn pump_proxy<R, W>(
    mut input: R,
    mut output: W,
    stream: thegn_svc::provider::ProxyStream,
) -> anyhow::Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let thegn_svc::provider::ProxyStream { mut rx, tx, end } = stream;
    let mut tx = Some(tx);
    let mut buf = vec![0u8; 32 * 1024];
    let mut server_ended = false;
    loop {
        tokio::select! {
            n = input.read(&mut buf), if tx.is_some() => match n {
                Ok(0) | Err(_) => break, // client EOF / error
                Ok(n) => {
                    let sent = match &tx {
                        Some(sender) => sender.send(buf[..n].to_vec()).await.is_ok(),
                        None => false,
                    };
                    if !sent {
                        // The driver stopped taking client bytes: stop reading,
                        // drain what the server already sent, then report the
                        // driver's terminal state instead of exiting 0.
                        tx = None;
                    }
                }
            },
            msg = rx.recv() => match msg {
                Some(b) => {
                    output.write_all(&b).await?;
                    output.flush().await?;
                }
                None => {
                    server_ended = true;
                    break; // server closed
                }
            },
        }
    }
    if server_ended {
        let end = end
            .await
            .map_err(|_| anyhow::anyhow!("provider proxy driver ended without a terminal state"))?;
        end.into_result()
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod sprite_proxy_relay_tests {
    use thegn_svc::provider::{ProxyEnd, ProxyStream};

    #[tokio::test]
    async fn a_relay_closed_by_the_driver_reports_its_terminal_state() {
        let (client_tx, client_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(1);
        let (server_tx, server_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(1);
        let (end_tx, end_rx) = tokio::sync::oneshot::channel();
        // The driver has stopped accepting client bytes (transport gone) but
        // has not yet closed its server→client side.
        drop(client_rx);
        let stream = ProxyStream {
            rx: server_rx,
            tx: client_tx,
            end: end_rx,
        };
        let driver = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            server_tx.send(b"tail".to_vec()).await.unwrap();
            drop(server_tx);
            end_tx.send(ProxyEnd::TransportDropped).unwrap();
        });
        let (mut client, input) = tokio::io::duplex(64);
        tokio::io::AsyncWriteExt::write_all(&mut client, b"ssh bytes")
            .await
            .unwrap();
        let mut output = Vec::new();
        let result = super::pump_proxy(input, &mut output, stream).await;
        driver.await.unwrap();
        assert!(
            result.is_err(),
            "a dropped proxy must not exit 0: {result:?}"
        );
        assert_eq!(output, b"tail", "server bytes are drained before exit");
        drop(client);
    }
}

/// `sprite-exec --hold`: a cy-style duration (`90s`, `30m`, `1h30m`) or bare
/// seconds, through the same parser the replay search uses. Zero is refused;
/// the 24h cap is applied where the ceiling is computed.
fn parse_hold_duration(raw: &str) -> Result<std::time::Duration, String> {
    match replay::parse_duration(raw) {
        Some(duration) if !duration.is_zero() => Ok(duration),
        Some(_) => Err("the hold must be longer than zero".to_string()),
        None => Err(format!(
            "invalid duration {raw:?}: use e.g. 90s, 30m, 4h, or bare seconds"
        )),
    }
}

/// The quit-detached exit line. Printed AFTER the compositor tore down the
/// alt screen (a raw-mode UI can't print an exit line) — stderr is the only
/// sink that reaches the user. Daemon-backed panes live in the daemon's process
/// group, so the process::exit doesn't touch them. Non-panicking: if the
/// terminal has already hung up, the line is dropped rather than crashing.
fn report_kept_sessions(kept: usize) {
    if kept > 0 {
        thegn_core::msg::write_stderr_line(&format!(
            "kept {kept} session{} running — run `thegn` to reattach, `thegn session list` to inspect",
            if kept == 1 { "" } else { "s" }
        ));
    }
}

/// Report DB writes still pending or dropped at shutdown after the compositor
/// has restored the terminal. Non-panicking: the terminal may already be gone.
fn report_db_shutdown(notice: &str) {
    thegn_core::msg::write_stderr_line(notice);
}

/// Report the one-time brand migration. Runs before any tracing subscriber
/// exists (and before the compositor takes the terminal), so stderr is the
/// only sink that reaches the user. Non-panicking, like the other reporters.
fn report_migration(migration: &thegn_core::migrate_brand::MigrationReport) {
    for w in &migration.warnings {
        thegn_core::msg::write_stderr_line(&format!("thegn migrate: {w}"));
    }
    if migration.migrated_anything() {
        thegn_core::msg::write_stderr_line(&format!(
            "thegn: migrated superzej state to its new home ({} path(s) renamed)",
            migration.moved.len()
        ));
    }
}

struct CliProfileEnv<'a> {
    cli_profile: Option<&'a str>,
}

/// The `THEGN_PROFILE` value the pre-reroot config loads see. A blank
/// `--profile` falls back to the environment, as `profile::resolve_selector`
/// (and so the reroot itself) does; otherwise the startup secret/MCP config
/// would load the default profile's overlay while the process runs another.
fn cli_profile_value(
    cli_profile: Option<&str>,
    env: impl FnOnce() -> Option<String>,
) -> Option<String> {
    cli_profile
        .filter(|profile| !profile.trim().is_empty())
        .map(str::to_owned)
        .or_else(env)
}

impl thegn_core::config::EnvSource for CliProfileEnv<'_> {
    fn get(&self, key: &str) -> Option<String> {
        if key == "THEGN_PROFILE" {
            cli_profile_value(self.cli_profile, || {
                <thegn_core::config::ProcessEnv as thegn_core::config::EnvSource>::get(
                    &thegn_core::config::ProcessEnv,
                    key,
                )
            })
        } else {
            <thegn_core::config::ProcessEnv as thegn_core::config::EnvSource>::get(
                &thegn_core::config::ProcessEnv,
                key,
            )
        }
    }
}

/// True when the error chain bottoms out in a terminal hangup (`EIO` from a
/// torn-down tty, or a broken pipe). That is the user closing the terminal
/// that hosts thegn, not a failure to report.
fn is_terminal_hangup(error: &anyhow::Error) -> bool {
    if error
        .downcast_ref::<cmd::session_fork::ForkControlRequest>()
        .is_some()
    {
        return false;
    }
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(thegn_core::msg::is_hangup)
    })
}

/// A command refusal whose text is deliberately safe to show to the user.
/// Callers must pass only fixed wording and validated identifiers, never
/// implementation diagnostics or arbitrary error chains.
#[derive(Debug)]
pub(crate) struct PublicRefusal(String);

impl std::fmt::Display for PublicRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for PublicRefusal {}

pub(crate) fn public_refusal(message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(PublicRefusal(message.into()))
}

/// Keep implementation details from an error chain out of the terminal while
/// preserving only refusals identified by fixed contexts or typed causes.
fn user_error_message(error: &anyhow::Error) -> String {
    if let Some(message) = sandbox_state_error_message(error) {
        return message;
    }
    if let Some(refusal) = error.downcast_ref::<PublicRefusal>() {
        return refusal.to_string();
    }
    if let Some(refusal) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<PublicRefusal>())
    {
        return refusal.to_string();
    }
    // `Retryable` keeps its error out of the source chain, so look inside it.
    if let Some(cmd::Retryable(inner)) = error.downcast_ref::<cmd::Retryable>()
        && let Some(refusal) = inner
            .chain()
            .find_map(|cause| cause.downcast_ref::<PublicRefusal>())
    {
        return refusal.to_string();
    }
    if crate::cmd::session::is_public_request_error(error) {
        return error.to_string();
    }
    if is_control_endpoint_unavailable(error) {
        return notification_endpoint_message(std::env::var_os("THEGN_SANDBOX").is_some());
    }
    if let Some(request) = error.downcast_ref::<thegn_svc::control::client::ControlRequestError>() {
        if let Some(message) = crate::cmd::session::configured_tool_refusal(request) {
            return message;
        }
        if let Some(message) = crate::cmd::session::no_local_backend_refusal(request) {
            return message;
        }
        match request.code() {
            Some(thegn_svc::control::ControlErrorCode::NoScope) => {
                return "The daemon refused this request because the client lacks the required authorization scope.".to_string();
            }
            Some(thegn_svc::control::ControlErrorCode::Unauthorized) => {
                return "The daemon rejected this request's credentials; reconnect with an authorized client.".to_string();
            }
            _ => {}
        }
        if request.code() == Some(thegn_svc::control::ControlErrorCode::Internal) {
            let request_id = request
                .request_id()
                .filter(|id| crate::cmd::session::valid_control_request_id(id));
            return match request_id {
                Some(id) => format!(
                    "The daemon could not complete the request. Check daemon health with thegn doctor and retry. [request id: {id}]"
                ),
                None => {
                    "The daemon could not complete the request. Check daemon health with thegn doctor and retry.".to_string()
                }
            };
        }
    }
    if error
        .chain()
        .any(|cause| cause.is::<crate::merge_ops::InvalidTargetLocation>())
    {
        return "The target repository has an invalid location descriptor; repair its registered location and retry.".to_string();
    }
    if let Some(diagnostic) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<crate::ssh_seed::SshHomeDiagnostic>())
    {
        return format!("SSH setup failed: {diagnostic}");
    }
    let chain = error.chain().map(ToString::to_string).collect::<Vec<_>>();
    if chain
        .iter()
        .any(|cause| cause == "thegn-refusal:browser-bundle-open")
    {
        return concat!(
            "serve.browser_bundle_dir cannot be opened; check the configured ",
            "browser bundle directory and retry."
        )
        .to_string();
    }
    if chain
        .iter()
        .any(|cause| cause == "thegn-refusal:browser-bundle-not-directory")
    {
        return concat!(
            "serve.browser_bundle_dir must name an existing directory; check the ",
            "configured browser bundle directory and retry."
        )
        .to_string();
    }
    if chain
        .iter()
        .any(|cause| cause == "thegn-refusal:iroh-relay-off")
    {
        return concat!(
            "thegn serve --iroh-relay needs a relay policy, but `serve.iroh.relay` is \"off\"; ",
            "set `serve.iroh.relay` to \"custom\" (with `serve.iroh.relay_urls`) or \"n0\", ",
            "or use `--iroh-direct` for direct-only"
        )
        .to_string();
    }
    if chain
        .iter()
        .any(|cause| cause == "thegn-refusal:pair-no-iroh-server")
    {
        return concat!(
            "no running `thegn serve` with an Iroh listener; start `thegn serve --iroh-direct`, ",
            "or give --endpoint-id with --address or --relay-url"
        )
        .to_string();
    }
    if chain
        .iter()
        .any(|cause| cause == "thegn-refusal:foreign-daemon-scope")
    {
        return "The pane daemon belongs to a different state directory; select the matching state directory and retry.".to_string();
    }
    if chain
        .iter()
        .any(|cause| cause == "thegn-refusal:merge-remove-claimed")
    {
        return "The merge-queue row is being worked by a drain; remove it after the drain finishes.".to_string();
    }
    if chain
        .iter()
        .any(|cause| cause == "thegn-refusal:merge-retry-claimed")
    {
        return "The merge-queue row is being worked by a drain; retry it after the drain finishes.".to_string();
    }
    if error
        .downcast_ref::<crate::merge_ops::ClearKeptClaimed>()
        .is_some()
    {
        return "The merge queue kept rows claimed by an active drain. Clear again after the drain finishes.".to_string();
    }
    if let Some(partial) = error.downcast_ref::<crate::merge_ops::ClearPartialFailure>() {
        let kept = partial
            .kept
            .iter()
            .take(3)
            .map(|worktree| crate::merge_sweep::safe_display(worktree))
            .collect::<Vec<_>>()
            .join(", ");
        let mut message = format!(
            "Queue clear removed {} row(s) before a later queue operation failed",
            partial.removed
        );
        if !partial.kept.is_empty() {
            message.push_str(&format!(
                "; kept {} claimed row(s): {kept}",
                partial.kept.len()
            ));
            if partial.kept.len() > 3 {
                message.push_str(&format!(" (+{} more)", partial.kept.len() - 3));
            }
        }
        message.push_str(". Retry after checking the merge queue database.");
        return message;
    }
    if let Some(error) = error.downcast_ref::<crate::cmd::agent_spawn::SshAgentExecutableMissing>()
    {
        return error.to_string();
    }
    GENERIC_USER_ERROR.to_string()
}

/// Safe diagnostics for state and handoff failures caused by sandbox mounts.
/// Paths and lower-level storage details are deliberately omitted.
pub(crate) fn sandbox_state_error_message(error: &anyhow::Error) -> Option<String> {
    let read_only_state_failure = error
        .downcast_ref::<thegn_core::db::ReadOnlyOpenError>()
        .is_some()
        || error.downcast_ref::<ReadOnlyStateUnavailable>().is_some();
    if read_only_state_failure {
        return Some(if std::env::var_os("THEGN_SANDBOX").is_some() {
            "The state database has a read-only failure; the sandbox cannot recover it. Retry through the allowed host or daemon path.".to_string()
        } else {
            "The state database has a read-only failure; check host state directory access or retry through the configured host or daemon path.".to_string()
        });
    }
    if error
        .downcast_ref::<crate::cmd::issue::HandoffUnavailable>()
        .is_some()
    {
        return Some(if std::env::var_os("THEGN_SANDBOX").is_some() {
            "The issue handoff path is unavailable inside this sandbox. Retry through the allowed host path or restore the writable handoff mount.".to_string()
        } else {
            "The issue handoff path is unavailable; check the configured handoff state directory and retry through the host.".to_string()
        });
    }
    None
}

#[derive(Debug)]
pub(crate) struct ReadOnlyStateUnavailable;

impl std::fmt::Display for ReadOnlyStateUnavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("read-only state database access failed")
    }
}

impl std::error::Error for ReadOnlyStateUnavailable {}

pub(crate) fn classify_read_only_state_error(error: anyhow::Error) -> anyhow::Error {
    if error.chain().any(|cause| {
        cause
            .downcast_ref::<rusqlite::Error>()
            .is_some_and(|error| {
                matches!(error, rusqlite::Error::SqliteFailure(code, _)
                if code.code == rusqlite::ErrorCode::ReadOnly)
            })
    }) {
        error.context(ReadOnlyStateUnavailable)
    } else {
        error
    }
}

fn is_control_endpoint_unavailable(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<thegn_svc::control::client::ControlTransportError>()
        .is_some()
        || error
            .downcast_ref::<thegn_svc::control::client::ControlBoundError>()
            .is_some_and(|bound| {
                matches!(
                    bound,
                    thegn_svc::control::client::ControlBoundError::ConnectTimeout
                        | thegn_svc::control::client::ControlBoundError::RequestTimeout
                )
            })
}

fn notification_endpoint_message(in_sandbox: bool) -> String {
    let hint = crate::daemon::client::START_HINT;
    if in_sandbox {
        format!(
            "The sandbox cannot reach the daemon notification endpoint; retry through the allowed host path, or {hint} on the host."
        )
    } else {
        format!(
            "The daemon notification endpoint is unavailable; check daemon health and retry, or {hint}."
        )
    }
}

const GENERIC_USER_ERROR: &str = "The command could not complete. Check the command options and current daemon state, then retry.";

fn open_startup_log_dir(
    parent: &std::path::Path,
) -> std::io::Result<crate::platform::open_beneath::DirBeneath> {
    #[cfg(unix)]
    {
        let relative = match parent.strip_prefix(std::path::Path::new("/")) {
            Ok(relative) => relative,
            Err(error) => {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, error));
            }
        };
        crate::platform::open_beneath::open_dir_beneath(std::path::Path::new("/"), relative)
    }
    #[cfg(not(unix))]
    {
        crate::platform::open_beneath::open_dir_beneath(parent, std::path::Path::new(""))
    }
}

fn redacted_error_chain(error: &anyhow::Error) -> String {
    error
        .chain()
        .map(|cause| {
            let redacted = thegn_core::log_redact::redact_text(&cause.to_string());
            thegn_core::terminal_text::display_text(&redacted).into_owned()
        })
        .collect::<Vec<_>>()
        .join(": ")
}

fn write_startup_error_log(error: &anyhow::Error, path: &std::path::Path) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    // A failed command must not create state it would not otherwise touch:
    // record only into a log directory that already exists.
    if !parent.is_dir() {
        return false;
    }
    let cap =
        thegn_core::config::log_config_from_env(&thegn_core::config::ProcessEnv).stderr_cap_mb;
    thegn_core::log_trace::rotate_if_over(path, cap);
    if thegn_core::log_trace::over_cap(
        std::fs::metadata(path)
            .map(|metadata| metadata.len())
            .unwrap_or(0),
        cap,
    ) {
        return false;
    }
    let Some(name) = path.file_name() else {
        return false;
    };
    let Ok(dir) = open_startup_log_dir(parent) else {
        return false;
    };
    let Ok(mut file) = dir.open_append_private(name) else {
        return false;
    };
    use std::io::Write;
    file.write_all(format!("startup error:\n{}\n", redacted_error_chain(error)).as_bytes())
        .is_ok()
}

#[derive(Clone, Copy, Debug, Default)]
struct StartupErrorPolicy {
    record: bool,
    allow_chain_stderr: bool,
    stdio_bridge: bool,
}

fn startup_error_policy(
    is_stdio_bridge: bool,
    read_only_state_command: bool,
) -> StartupErrorPolicy {
    let reportable = !is_stdio_bridge && !read_only_state_command;
    StartupErrorPolicy {
        record: reportable,
        allow_chain_stderr: reportable,
        stdio_bridge: is_stdio_bridge,
    }
}

fn report_startup_error<W, F>(
    error: &anyhow::Error,
    path: &std::path::Path,
    policy: StartupErrorPolicy,
    tracing_enabled: bool,
    stderr: &mut W,
    write_log: F,
) where
    W: std::io::Write + ?Sized,
    F: FnOnce() -> bool,
{
    let message = GENERIC_USER_ERROR.to_string();
    if policy.allow_chain_stderr && tracing_enabled {
        let chain = redacted_error_chain(error);
        let detail =
            thegn_core::msg::terminal_safe(&format!("thegn startup error details:\n{chain}"))
                .into_owned();
        let _ = thegn_core::msg::write_line_to(stderr, &detail);
    }
    let notice = if write_log() {
        format!("{message} Diagnostic details: {:?}", path)
    } else {
        format!("{message} Diagnostic details could not be saved.")
    };
    let safe = thegn_core::msg::terminal_safe(&notice);
    let _ = thegn_core::msg::write_line_to(stderr, &safe);
}

fn main() -> std::process::ExitCode {
    thegn_svc::install_ring_crypto_provider();
    let mut error_policy = StartupErrorPolicy {
        record: true,
        allow_chain_stderr: true,
        stdio_bridge: false,
    };
    match run_main(&mut error_policy) {
        Ok(()) => std::process::ExitCode::from(cmd::EXIT_OK as u8),
        Err(error) => {
            let code = if error.downcast_ref::<cmd::NotFound>().is_some() {
                cmd::EXIT_NOT_FOUND
            } else if error.downcast_ref::<cmd::KillSwitchIncomplete>().is_some() {
                cmd::EXIT_KILL_SWITCH_INCOMPLETE
            } else if error.downcast_ref::<cmd::Retryable>().is_some() {
                cmd::EXIT_RETRYABLE
            } else {
                cmd::EXIT_ERROR
            };
            if let Some(stale) = stale_daemon::detect(&error) {
                return match stale_daemon::report(&stale) {
                    stale_daemon::Outcome::Reran(code) => std::process::ExitCode::from(code),
                    stale_daemon::Outcome::NotStopped => {
                        std::process::ExitCode::from(cmd::EXIT_ERROR as u8)
                    }
                };
            }
            if is_terminal_hangup(&error) {
                // The terminal is gone, so there is nobody to tell and no
                // crash to report: exit cleanly.
                return std::process::ExitCode::from(cmd::EXIT_OK as u8);
            }
            let message = user_error_message(&error);
            if message == GENERIC_USER_ERROR && error_policy.record {
                let log_path =
                    thegn_core::util::xdg_state_home().join("thegn/logs/thegn-stderr.log");
                let mut stderr = std::io::stderr().lock();
                report_startup_error(
                    &error,
                    &log_path,
                    error_policy,
                    std::env::var_os("THEGN_LOG").is_some(),
                    &mut stderr,
                    || write_startup_error_log(&error, &log_path),
                );
            } else if message == GENERIC_USER_ERROR {
                if !error_policy.stdio_bridge {
                    thegn_core::msg::write_stderr_line(&thegn_core::msg::terminal_safe(&message));
                }
            } else if !error_policy.stdio_bridge {
                thegn_core::msg::error(&message);
            }
            std::process::ExitCode::from(code as u8)
        }
    }
}

fn install_credential_audit_sink() {
    debug_assert!(
        secret_seal::installed(),
        "credential audit writer must start after the seal key source is installed"
    );
    let (sender, receiver) = std::sync::mpsc::sync_channel(512);
    if !thegn_core::secret_audit::install_persistence_sink(sender) {
        return;
    }
    if let Err(error) = thegn_core::thread_name::try_spawn_named("thegn-credaudit", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Utility);
        run_credential_audit_writer(receiver, thegn_core::db::Db::open)
    }) {
        tracing::warn!(%error, "could not start credential audit writer");
    }
}

/// Drain audit rows lazily. Remote clients skip local persistence, and a
/// process that resolves no local secret never opens the state database.
fn run_credential_audit_writer(
    receiver: std::sync::mpsc::Receiver<thegn_core::db_credentials::CredentialAuditRow>,
    open: impl FnOnce() -> anyhow::Result<thegn_core::db::Db>,
) {
    let mut open = Some(open);
    let mut db = None;
    while let Ok(row) = receiver.recv() {
        if remote_mode::active() {
            continue;
        }
        if db.is_none() {
            let Some(open) = open.take() else {
                return;
            };
            match open() {
                Ok(opened) => db = Some(opened),
                Err(error) => {
                    tracing::warn!(%error, "credential audit DB unavailable; audit rows will be dropped");
                    return;
                }
            }
        }
        if let Some(db) = &db
            && let Err(error) = db.record_credential_audit(&row)
        {
            tracing::warn!(%error, "could not persist credential audit row");
        }
    }
}

#[cfg(test)]
mod credential_audit_writer_tests {
    use super::run_credential_audit_writer;
    use std::cell::Cell;
    use thegn_core::db_credentials::CredentialAuditRow;

    fn row() -> CredentialAuditRow {
        CredentialAuditRow {
            at: thegn_core::util::now(),
            actor: "provider:fixture".into(),
            action: "resolve".into(),
            credential_id: Some("env:FIXTURE_TOKEN".into()),
            worktree: None,
            sandbox: None,
            outcome: "resolved".into(),
        }
    }

    #[test]
    fn credential_audit_writer_does_not_open_db_without_rows() {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        drop(sender);
        let opened = Cell::new(false);
        run_credential_audit_writer(receiver, || {
            opened.set(true);
            anyhow::bail!("must not open")
        });
        assert!(!opened.get());
    }

    #[test]
    fn credential_audit_writer_stops_when_the_db_cannot_open() {
        let (sender, receiver) = std::sync::mpsc::sync_channel(2);
        sender.send(row()).unwrap();
        let opened = Cell::new(false);
        run_credential_audit_writer(receiver, || {
            opened.set(true);
            anyhow::bail!("unavailable")
        });
        assert!(opened.get());
        assert!(sender.try_send(row()).is_err());
    }

    #[test]
    fn credential_audit_writer_persists_the_first_and_later_rows() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("thegn.db");
        let (sender, receiver) = std::sync::mpsc::sync_channel(2);
        sender.send(row()).unwrap();
        sender.send(row()).unwrap();
        drop(sender);
        run_credential_audit_writer(receiver, || thegn_core::db::Db::open_at(&path));
        let db = thegn_core::db::Db::open_at(&path).unwrap();
        assert_eq!(db.credential_audit(0, 10).unwrap().len(), 2);
    }

    /// Run the writer over `rows` to the end; returns how often it opened.
    fn opens_for(rows: usize, path: &std::path::Path) -> usize {
        let (sender, receiver) = std::sync::mpsc::channel();
        for _ in 0..rows {
            sender.send(row()).unwrap();
        }
        drop(sender);
        let opens = Cell::new(0);
        run_credential_audit_writer(receiver, || {
            opens.set(opens.get() + 1);
            thegn_core::db::Db::open_at(path)
        });
        opens.get()
    }

    #[test]
    fn the_database_opens_on_the_first_row_and_not_at_launch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.db");
        assert_eq!(opens_for(0, &path), 0);
        assert!(
            !path.exists(),
            "a launch with nothing to audit opens nothing"
        );
        assert_eq!(opens_for(2, &path), 1);
        let db = thegn_core::db::Db::open_at(&path).unwrap();
        assert_eq!(db.credential_audit(0, 10).unwrap().len(), 2);
    }

    #[test]
    fn a_remote_client_never_opens_the_audit_database() {
        let _remote = crate::remote_mode::set_for_test();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.db");
        let (sender, receiver) = std::sync::mpsc::sync_channel(2);
        sender.send(row()).unwrap();
        drop(sender);
        let opened = Cell::new(false);
        run_credential_audit_writer(receiver, || {
            opened.set(true);
            thegn_core::db::Db::open_at(&path)
        });
        assert!(!opened.get());
        assert!(!path.exists());
    }
}
#[cfg(test)]
mod user_error_tests {
    use super::{GENERIC_USER_ERROR, is_terminal_hangup, user_error_message};

    #[test]
    fn wt_rm_tty_refusal_reaches_the_user() {
        let error = crate::cmd::wt::require_rm_confirmation_tty(false, "remove worktree /w?")
            .expect_err("wt rm without --yes must refuse without a TTY");

        let message = user_error_message(&error);
        assert!(message.contains("pass --yes to confirm"));
        assert_ne!(message, GENERIC_USER_ERROR);
    }

    /// The instance refusal exits 2 through `Retryable`; the reason used to be
    /// replaced by the generic message.
    #[test]
    fn a_retryable_public_refusal_keeps_its_reason() {
        let error = super::instance_refusal("instance roots disagree: SENTINEL".into());
        assert_eq!(
            user_error_message(&error),
            "instance roots disagree: SENTINEL"
        );
        let private = anyhow::Error::new(crate::cmd::Retryable(anyhow::anyhow!("SENTINEL")));
        assert!(!user_error_message(&private).contains("SENTINEL"));
    }

    #[test]
    fn command_error_hides_internal_error_details() {
        let error = anyhow::anyhow!(
            "SQL failure for /home/foreign-user/state.db: rusqlite::Error {{ token: SENTINEL_TOKEN }}"
        );

        let message = user_error_message(&error);
        assert!(message.contains("Check the command options"));
        assert!(!message.contains("Error {"));
        assert!(!message.contains("rusqlite"));
        assert!(!message.contains("SENTINEL_TOKEN"));
        assert!(!message.contains("/home/foreign-user"));
    }

    #[test]
    fn queue_preparation_refusal_hides_database_cause_from_public_text() {
        let error = anyhow::anyhow!("SQLITE_SENTINEL: /private/state.db is corrupt").context(
            crate::PublicRefusal(
                "Merge queue database could not be read during preparation; integration held."
                    .into(),
            ),
        );

        let message = user_error_message(&error);
        assert_eq!(
            message,
            "Merge queue database could not be read during preparation; integration held."
        );
        assert!(!message.contains("SQLITE_SENTINEL"));
        assert!(!message.contains("/private/state.db"));
        assert!(format!("{error:#}").contains("SQLITE_SENTINEL"));
    }

    #[cfg(feature = "iroh")]
    #[test]
    fn iroh_relay_off_refusal_names_the_config_key() {
        let error =
            anyhow::anyhow!("serve.iroh.relay is off").context("thegn-refusal:iroh-relay-off");
        let message = user_error_message(&error);
        assert!(message.contains("serve.iroh.relay"), "{message}");
        assert!(message.contains("--iroh-direct"), "{message}");
        assert!(!message.contains("thegn-refusal:"), "{message}");
    }

    #[test]
    fn pair_without_an_iroh_server_names_the_way_forward() {
        let error = anyhow::anyhow!("thegn-refusal:pair-no-iroh-server").context("no server");
        let message = user_error_message(&error);
        assert!(message.contains("--iroh-direct"), "{message}");
        assert!(message.contains("--endpoint-id"), "{message}");
        assert!(!message.contains("thegn-refusal:"), "{message}");
    }

    #[test]
    fn unclassified_error_chain_is_redacted_and_written_to_stderr_log() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logs/thegn-stderr.log");
        let error = anyhow::anyhow!("request failed: TOKEN=live-secret\ncaused by: disk is full");

        assert!(!super::write_startup_error_log(&error, &path));
        assert!(!dir.path().join("logs").exists());
        std::fs::create_dir(dir.path().join("logs")).unwrap();
        assert!(super::write_startup_error_log(&error, &path));

        let contents = std::fs::read_to_string(path).unwrap();
        assert!(contents.contains("request failed"));
        assert!(contents.contains("disk is full"));
        assert!(!contents.contains("live-secret"));
    }

    #[test]
    fn multiline_private_key_inner_cause_is_redacted_before_chain_formatting() {
        let error = anyhow::anyhow!(
            "-----BEGIN PRIVATE KEY-----\nprivate-material\n-----END PRIVATE KEY-----\n"
        )
        .context("outer startup context");
        let chain = super::redacted_error_chain(&error);
        assert!(chain.contains("outer startup context"));
        assert!(chain.contains("***redacted***"));
        assert!(!chain.contains("private-material"));
    }

    #[test]
    fn startup_error_diagnostics_keep_hostile_causes_on_one_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logs/thegn-stderr.log");
        std::fs::create_dir(dir.path().join("logs")).unwrap();
        let error = anyhow::anyhow!(
            "listener refused\nstopped /run/user/1000/thegn/daemon.sock\u{1b}[2J\u{202e}"
        )
        .context("outer\nforged startup line");
        let mut stderr = Vec::new();
        super::report_startup_error(
            &error,
            &path,
            super::StartupErrorPolicy {
                record: true,
                allow_chain_stderr: true,
                stdio_bridge: false,
            },
            true,
            &mut stderr,
            || super::write_startup_error_log(&error, &path),
        );
        let stderr = String::from_utf8(stderr).unwrap();
        assert_eq!(stderr.lines().count(), 3, "{stderr:?}");
        assert!(
            !stderr
                .lines()
                .flat_map(str::chars)
                .any(thegn_core::terminal_text::is_terminal_sensitive),
            "{stderr:?}"
        );
        assert!(
            !stderr.lines().any(|line| {
                line.starts_with("stopped ") || line.starts_with("forged startup line")
            }),
            "{stderr:?}"
        );
        let logged = std::fs::read_to_string(&path).unwrap();
        let body = logged
            .strip_prefix("startup error:\n")
            .expect("startup log prefix")
            .trim_end_matches('\n');
        assert_eq!(body.lines().count(), 1, "{logged:?}");
        assert!(
            !body
                .chars()
                .any(thegn_core::terminal_text::is_terminal_sensitive),
            "{logged:?}"
        );
    }

    #[test]
    fn startup_error_writer_rejects_symlink_without_changing_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.log");
        let link = dir.path().join("thegn-stderr.log");
        std::fs::write(&target, "preserve me").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link).unwrap();
        #[cfg(windows)]
        return;
        let error = anyhow::anyhow!("symlink should be rejected");
        assert!(!super::write_startup_error_log(&error, &link));
        assert_eq!(std::fs::read_to_string(target).unwrap(), "preserve me");
    }

    #[test]
    fn startup_error_report_hides_default_chain_and_reports_successful_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("thegn-stderr.log");
        std::fs::write(&path, "prior entry\n").unwrap();
        let error = anyhow::anyhow!("inner cause: TOKEN=secret-value").context("outer cause");
        let mut stderr = Vec::new();
        super::report_startup_error(
            &error,
            &path,
            super::StartupErrorPolicy {
                record: true,
                allow_chain_stderr: true,
                stdio_bridge: false,
            },
            false,
            &mut stderr,
            || super::write_startup_error_log(&error, &path),
        );
        let stderr = String::from_utf8(stderr).unwrap();
        assert!(stderr.contains("Diagnostic details:"));
        assert!(!stderr.contains("inner cause"));
        let contents = std::fs::read_to_string(path).unwrap();
        assert!(contents.contains("prior entry"));
        assert!(contents.contains("outer cause"));
        assert!(contents.contains("inner cause"));
        assert!(!contents.contains("secret-value"));
    }

    #[test]
    fn startup_error_report_exposes_redacted_chain_when_logging_is_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("thegn-stderr.log");
        let error =
            anyhow::anyhow!("-----BEGIN PRIVATE KEY-----\nsecret-key\n-----END PRIVATE KEY-----")
                .context("outer context");
        let mut stderr = Vec::new();
        super::report_startup_error(
            &error,
            &path,
            super::StartupErrorPolicy {
                record: true,
                allow_chain_stderr: true,
                stdio_bridge: false,
            },
            true,
            &mut stderr,
            || super::write_startup_error_log(&error, &path),
        );
        let stderr = String::from_utf8(stderr).unwrap();
        assert!(stderr.contains("outer context"));
        assert!(stderr.contains("***redacted***"));
        assert!(!stderr.contains("secret-key"));
    }

    #[test]
    fn startup_error_report_notices_when_destination_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("not-a-directory");
        std::fs::write(&parent, "blocked").unwrap();
        let unavailable = parent.join("thegn-stderr.log");
        let error = anyhow::anyhow!("cause remains available to opt-in output");
        let mut stderr = Vec::new();
        super::report_startup_error(
            &error,
            &unavailable,
            super::StartupErrorPolicy {
                record: true,
                allow_chain_stderr: true,
                stdio_bridge: false,
            },
            true,
            &mut stderr,
            || super::write_startup_error_log(&error, &unavailable),
        );
        let stderr = String::from_utf8(stderr).unwrap();
        assert!(stderr.contains("could not be saved"));
        assert!(stderr.contains("cause remains available"));
    }

    #[test]
    fn read_only_startup_policy_disables_diagnostic_logging() {
        let policy = super::startup_error_policy(false, true);
        assert!(!policy.record);
        assert!(!policy.allow_chain_stderr);
        assert!(!policy.stdio_bridge);
    }

    #[test]
    fn stdio_bridge_startup_policy_disables_diagnostic_stderr() {
        let policy = super::startup_error_policy(true, false);
        assert!(!policy.record);
        assert!(!policy.allow_chain_stderr);
        assert!(policy.stdio_bridge);
    }

    #[test]
    fn early_startup_error_rotates_an_oversized_stderr_log() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("thegn-stderr.log");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(6 * 1024 * 1024).unwrap();
        let error = anyhow::anyhow!("early failure");
        assert!(super::write_startup_error_log(&error, &path));
        assert!(dir.path().join("thegn-stderr.log.1").exists());
        assert!(std::fs::metadata(&path).unwrap().len() < 1024);
    }

    #[test]
    fn dynamic_unknown_agent_detail_uses_the_generic_message() {
        let error = anyhow::anyhow!(
            "dispatch 42 failed: unknown configured agent `/home/foreign-user/SENTINEL_TOKEN`"
        );
        let message = user_error_message(&error);
        assert!(message.contains("Check the command options"));
        assert!(!message.contains("unknown configured agent"));
        assert!(!message.contains("foreign-user"));
        assert!(!message.contains("SENTINEL_TOKEN"));
    }

    #[test]
    fn safe_refusal_causes_are_preserved_without_paths() {
        for (marker, expected) in [
            (
                "thegn-refusal:foreign-daemon-scope",
                "belongs to a different state directory",
            ),
            (
                "thegn-refusal:merge-remove-claimed",
                "is being worked by a drain; remove it after the drain finishes",
            ),
        ] {
            let error = anyhow::anyhow!("dynamic detail for /private path").context(marker);
            let message = user_error_message(&error);
            assert!(message.contains(expected), "{message}");
            assert!(!message.contains("/private"), "{message}");
        }
    }

    #[test]
    fn dynamic_error_detail_cannot_select_a_special_refusal_message() {
        let error = anyhow::anyhow!(
            "remote diagnostic mentions unknown configured agent and /private/worktree"
        );
        let message = user_error_message(&error);
        assert!(message.contains("Check the command options"));
        assert!(!message.contains("unknown configured agent"));
        assert!(!message.contains("/private/worktree"));
    }

    #[test]
    fn typed_public_refusal_is_displayed_verbatim() {
        let error = super::public_refusal("the refusal names a validated row 42");
        let message = user_error_message(&error);
        assert_eq!(message, "the refusal names a validated row 42");
    }

    #[test]
    fn sandbox_wal_failure_gets_a_safe_recovery_message() {
        let _env = crate::testenv::EnvVarGuard::set(&[("THEGN_SANDBOX", "1")]);
        let error = anyhow::Error::new(thegn_core::db::ReadOnlyOpenError::WalWithoutIndex {
            path: std::path::PathBuf::from("/private/state/thegn.db"),
        });
        let message = user_error_message(&error);
        assert!(message.contains("sandbox cannot recover it"));
        assert!(message.contains("allowed host or daemon path"));
        assert!(!message.contains("/private/state"));
    }

    #[test]
    fn missing_handoff_path_gets_a_safe_recovery_message() {
        let _env = crate::testenv::EnvVarGuard::set(&[("THEGN_SANDBOX", "1")]);
        let error = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::NotFound))
            .context(crate::cmd::issue::HandoffUnavailable);
        let message = user_error_message(&error);
        assert!(message.contains("issue handoff path is unavailable"));
        assert!(message.contains("writable handoff mount"));
    }

    #[test]
    fn unrelated_storage_error_keeps_the_generic_cli_diagnostic() {
        let error = anyhow::anyhow!("database table is malformed");
        assert_eq!(user_error_message(&error), GENERIC_USER_ERROR);
    }

    #[test]
    fn read_only_io_without_a_sandbox_marker_is_not_labeled_as_sandbox_state() {
        let _env = crate::testenv::EnvVarGuard::set_and_unset(&[], &["THEGN_SANDBOX"]);
        let error =
            anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::ReadOnlyFilesystem));
        assert_eq!(user_error_message(&error), GENERIC_USER_ERROR);

        let state_error = anyhow::Error::new(thegn_core::db::ReadOnlyOpenError::WalWithoutIndex {
            path: std::path::PathBuf::from("/private/state/thegn.db"),
        });
        let message = user_error_message(&state_error);
        assert!(message.contains("check host state directory access"));
        assert!(!message.contains("sandbox"));
        assert!(!message.contains("/private/state"));
    }

    #[test]
    fn notification_transport_and_authorization_keep_distinct_cli_diagnostics() {
        let _env = crate::testenv::EnvVarGuard::set(&[("THEGN_SANDBOX", "1")]);
        let transport = anyhow::Error::new(thegn_svc::control::client::ControlTransportError);
        let message = user_error_message(&transport);
        assert!(message.contains("sandbox cannot reach the daemon notification endpoint"));
        assert!(message.contains("allowed host path") && message.contains("`thegn daemon start`"));

        let authorization = thegn_svc::control::client::ControlRequestError::with_code(
            403,
            "private auth detail",
            Some(thegn_svc::control::ControlErrorCode::NoScope),
        );
        let message = user_error_message(&anyhow::Error::new(authorization));
        assert!(message.contains("lacks the required authorization scope"));
        assert!(!message.contains("sandbox cannot reach"));
        assert!(!message.contains("private auth detail"));
    }

    #[test]
    fn partial_clear_progress_is_shown_with_a_safe_cause_summary() {
        let error = anyhow::Error::new(crate::merge_ops::ClearPartialFailure {
            removed: 2,
            kept: vec!["/repo/claimed".to_string()],
            cause: anyhow::anyhow!("SQL detail /private/state.db"),
        });
        let message = user_error_message(&error);
        assert!(message.contains("removed 2 row(s)"));
        assert!(message.contains("kept 1 claimed row(s)"));
        assert!(message.contains("later queue operation failed"));
        assert!(!message.contains("SQL detail"));
        assert!(!message.contains("/private"));
    }

    #[test]
    fn malformed_target_location_has_a_safe_cli_diagnostic() {
        let error = anyhow::Error::new(crate::merge_ops::InvalidTargetLocation);
        let message = user_error_message(&error);
        assert!(message.contains("invalid location descriptor"));
        assert!(message.contains("repair its registered location"));
        assert!(!message.contains("/repo"));
    }

    #[test]
    fn typed_not_found_is_displayed_at_the_cli_boundary() {
        let message = "no notification with id 999999";
        let error =
            super::public_refusal(message).context(crate::cmd::NotFound(message.to_string()));
        assert_eq!(user_error_message(&error), "no notification with id 999999");
        assert_eq!(
            error
                .downcast_ref::<crate::cmd::NotFound>()
                .map(|_| crate::cmd::EXIT_NOT_FOUND),
            Some(3)
        );
    }

    #[test]
    fn unrelated_not_found_details_remain_generic() {
        let error = anyhow::Error::new(crate::cmd::NotFound(
            "internal path /private/worktree".to_string(),
        ));
        let message = user_error_message(&error);
        assert!(message.contains("Check the command options"));
        assert!(!message.contains("/private/worktree"));
    }

    #[test]
    fn missing_open_worktree_keeps_its_typed_safe_cli_wording() {
        let error = crate::cmd::session::missing_open_worktree_error();
        assert_eq!(
            user_error_message(&error),
            "session open requires --worktree"
        );
    }

    #[test]
    fn configured_tool_control_refusal_is_rendered_safely() {
        let error = thegn_svc::control::client::ControlRequestError::with_code(
            400,
            "invalid argument: `lazygit` is configured as a tool; `--agent` accepts configured agents or provider ids",
            Some(thegn_svc::control::ControlErrorCode::BadRequest),
        );
        assert_eq!(
            user_error_message(&anyhow::Error::new(error)),
            "`lazygit` is configured as a tool; `--agent` accepts configured agents or provider ids"
        );
        let untrusted = thegn_svc::control::client::ControlRequestError::with_code(
            400,
            "remote panic /private/SENTINEL",
            Some(thegn_svc::control::ControlErrorCode::BadRequest),
        );
        let rendered = user_error_message(&anyhow::Error::new(untrusted));
        assert!(!rendered.contains("SENTINEL"));
    }

    #[test]
    fn missing_local_backend_refusal_keeps_its_reason() {
        let refusal = crate::agent::NO_LOCAL_BACKEND_REFUSAL;
        let render = |message: String| {
            user_error_message(&anyhow::Error::new(
                thegn_svc::control::client::ControlRequestError::with_code(
                    412,
                    message,
                    Some(thegn_svc::control::ControlErrorCode::FailedPrecondition),
                ),
            ))
        };
        // The daemon's own rendering is what the client must recognize.
        let sent = thegn_svc::control::ControlError::FailedPrecondition(refusal.into());
        assert_eq!(render(sent.to_string()), refusal);
        let extended = render(format!("{sent} /private/SENTINEL"));
        assert!(!extended.contains("SENTINEL"));
    }

    #[test]
    fn internal_control_error_shows_only_a_validated_request_id() {
        let error = thegn_svc::control::client::ControlRequestError::with_code_and_request_id(
            500,
            "remote panic /private/SENTINEL",
            Some(thegn_svc::control::ControlErrorCode::Internal),
            Some("19b2-1".into()),
        );
        let rendered = user_error_message(&anyhow::Error::new(error));
        assert!(rendered.contains("[request id: 19b2-1]"));
        assert!(!rendered.contains("SENTINEL"));
        let malformed = thegn_svc::control::client::ControlRequestError::with_code_and_request_id(
            500,
            "remote panic /private/SENTINEL",
            Some(thegn_svc::control::ControlErrorCode::Internal),
            Some("bad\nid".into()),
        );
        let rendered = user_error_message(&anyhow::Error::new(malformed));
        assert!(!rendered.contains("bad"));
        assert!(!rendered.contains("SENTINEL"));
    }

    #[test]
    fn unrelated_open_error_cannot_select_the_unknown_agent_public_refusal() {
        let actual_refusal = crate::cmd::session::stage_open_public_refusal(42);
        assert_eq!(
            user_error_message(&actual_refusal),
            "dispatch 42 session open did not complete; inspect the row status and daemon configuration"
        );
        let error = anyhow::anyhow!(
            "filesystem failure for /private/worktree mentioning unknown configured agent"
        );
        let message = user_error_message(&error);
        assert!(message.contains("Check the command options"));
        assert!(!message.contains("unknown configured agent"));
        assert!(!message.contains("/private/worktree"));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn hidden_lead_netbridge_entry_dispatches_to_the_platform_runner() {
        let error = super::dispatch_lead_netbridge(&[]).unwrap_err();
        assert!(error.to_string().contains("needs -- before its command"));
    }

    #[test]
    fn broken_pipe_from_fork_control_is_not_a_clean_terminal_hangup() {
        let error = anyhow::anyhow!(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
            .context(crate::cmd::session_fork::ForkControlRequest)
            .context(crate::PublicRefusal(
                "session fork failed; fork worktree survives at /wt/fork-s1".into(),
            ));
        assert!(!is_terminal_hangup(&error));
        assert!(user_error_message(&error).contains("/wt/fork-s1"));
    }

    #[test]
    fn broken_pipe_from_terminal_output_remains_a_clean_hangup() {
        let error = anyhow::anyhow!(std::io::Error::from(std::io::ErrorKind::BrokenPipe));
        assert!(is_terminal_hangup(&error));
    }

    #[cfg(unix)]
    #[test]
    fn ssh_seed_home_probe_stderr_survives_cli_error_rendering() {
        use std::os::unix::fs::PermissionsExt;
        let ssh_dir = tempfile::tempdir().unwrap();
        let fake_ssh = ssh_dir.path().join("ssh");
        std::fs::write(
            &fake_ssh,
            "#!/bin/sh\nprintf '%s\\n' 'proxyjump connection refused' >&2\nexit 255\n",
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&fake_ssh).unwrap().permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&fake_ssh, permissions).unwrap();
        let path = ssh_dir.path().to_string_lossy().into_owned();
        let _env = crate::testenv::EnvVarGuard::set(&[("PATH", &path)]);
        let mut target =
            thegn_core::remote::SshTarget::plain("user@build-host-1".into(), 22, false);
        target.jump_host = Some("user@mac".into());
        let error = crate::ssh_seed::remote_home_for_seed(&target).unwrap_err();
        let message = user_error_message(&error);
        assert!(
            message.contains("proxyjump connection refused"),
            "{message}"
        );
        assert!(message.contains("build-host-1"), "{message}");
    }

    #[test]
    fn missing_ssh_agent_executable_keeps_its_sanitized_text_diagnostic() {
        let error = crate::cmd::agent_spawn::SshAgentExecutableMissing {
            program: "codex".into(),
            env: "devvm-arm".into(),
        };
        let message = user_error_message(&anyhow::Error::new(error));
        assert!(message.contains("codex not found on SSH environment devvm-arm"));
        assert!(message.contains("install it on the remote host"));
    }
}

fn run_main(error_policy: &mut StartupErrorPolicy) -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("__systemd-secret-exec"))
    {
        return systemd_secret_exec::run(std::env::args_os().skip(2));
    }
    run::mark_process_start();
    // Unsets a variable, so it must precede every thread, and credential
    // lookups need the values it takes over.
    platform::secret_handoff::adopt_env_handoff()?;
    // Preflight both the active profile state and the saved default state
    // before selector errors, completion, diagnostics, or background workers
    // can write. The actual refusal waits until read-free help is dispatched.
    let mut protected_roots = vec![thegn_core::util::xdg_state_home()];
    if let Some(root) = std::env::var_os("THEGN_DEFAULT_STATE_HOME") {
        protected_roots.push(std::path::PathBuf::from(root));
    }
    let mut profile_hint = std::env::var("THEGN_PROFILE").unwrap_or_default();
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg.as_os_str() == std::ffi::OsStr::new("--") {
            break;
        } else if arg.as_os_str() == std::ffi::OsStr::new("--profile") {
            if let Some(value) = args.next().and_then(|value| value.into_string().ok()) {
                profile_hint = value;
            }
        } else if let Some(value) = arg
            .to_str()
            .and_then(|text| text.strip_prefix("--profile="))
        {
            profile_hint = value.to_owned();
        }
    }
    let profile_hint = thegn_core::profile::normalize_name(&profile_hint);
    let profile_base = thegn_core::util::thegn_dir();
    let profile_base = if std::env::var_os("THEGN_DEFAULT_STATE_HOME").is_some() {
        profile_base
            .parent()
            .and_then(std::path::Path::parent)
            .map(std::path::Path::to_path_buf)
            .unwrap_or(profile_base)
    } else {
        profile_base
    };
    if let Some(profile_root) = thegn_core::profile::profile_root(&profile_base, &profile_hint) {
        protected_roots.push(profile_root.join("state"));
    }
    let protected = thegn_core::instance::check_state_roots(
        protected_roots.iter().map(std::path::PathBuf::as_path),
        thegn_core::instance::RELEASE_STAMPED,
    );
    let mut protected_refusal = protected.err();
    if protected_refusal.is_some() {
        error_policy.record = false;
        thegn_core::diagnostics::configure_crash(
            false,
            thegn_core::diagnostics::DEFAULT_CRASH_RETENTION,
        );
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("__lead-netbridge")) {
        let args = std::env::args().skip(2).collect::<Vec<_>>();
        let code = dispatch_lead_netbridge(&args)?;
        std::process::exit(code.clamp(0, 255) as i32);
    }
    // Private worker bypasses normal config/channel/UI startup. Only an
    // explicit parent launch can feed the bounded request on stdin.
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--voice-worker")) {
        return voice_worker::run();
    }
    if let Some((instance, args)) = cmd::instance::take_selector(std::env::args_os())? {
        return cmd::instance::exec(instance, args);
    }
    // Cap glibc's per-thread arena count before the runtime spawns any threads,
    // so the host can't sprawl across dozens of never-trimmed arenas (an audit
    // traced ~2.5 GB RSS to ~131 of them). No-op off glibc. See `mem`.
    mem::tune_allocator();

    // Strip any inherited GIT_DIR/GIT_WORK_TREE/etc. before anything else (and
    // before the tokio runtime spawns threads — env mutation must be
    // single-threaded). thegn targets git explicitly with `-C <dir>`, so it
    // never needs an ambient GIT_DIR; leaving one in place would propagate to
    // every pane shell, agent, and sandbox we spawn and let a child `git
    // worktree add` leak `core.worktree` into the shared main `.git/config`.
    thegn_core::util::scrub_git_env();

    if let Some(message) = protected_refusal.as_ref()
        && std::env::var_os("COMPLETE").is_some_and(|value| !value.is_empty() && value != "0")
    {
        return Err(anyhow::anyhow!(message.clone()));
    }

    // Serve a shell `<TAB>` and exit, if that is what this process is. One
    // `env::var_os` otherwise. Position is load-bearing in both directions:
    // AFTER `scrub_git_env` because it reroots the profile via `set_var` and env
    // mutation must stay single-threaded and precede any thread; BEFORE
    // `install_panic_hook` (whose crash notice would paint over the user's
    // prompt — this path installs its own silent hook) and BEFORE
    // `report_migration` (a `<TAB>` must never create or migrate state).
    // See `crate::complete`.
    crate::complete::maybe_complete();

    // Parse through the grouped-help wrapper (cli_help) so top-level --help
    // renders commands under semantic headings; behavior is otherwise
    // identical to `Cli::parse()`.
    let native_argv: Vec<_> = std::env::args_os().collect();
    let display_argv: Vec<_> = native_argv
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    compat::warn_legacy_argv(&display_argv);
    let matches = cli_help::attach(<Cli as clap::CommandFactory>::command())
        .try_get_matches()
        .unwrap_or_else(|e| e.exit());
    let mut cli =
        <Cli as clap::FromArgMatches>::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    let selected_profile = cli
        .profile
        .as_deref()
        .map(str::trim)
        .filter(|profile| !profile.is_empty())
        .map(str::to_owned)
        .or_else(|| std::env::var("THEGN_PROFILE").ok())
        .unwrap_or_default();
    let profile_name = thegn_core::profile::normalize_name(&selected_profile);
    if let Some(profile_root) =
        thegn_core::profile::profile_root(&thegn_core::util::thegn_dir(), &profile_name)
        && let Err(message) = thegn_core::instance::check_state_root(
            &profile_root.join("state"),
            thegn_core::instance::RELEASE_STAMPED,
        )
    {
        protected_refusal.get_or_insert(message);
    }
    if protected_refusal.is_some() {
        error_policy.record = false;
        thegn_core::diagnostics::configure_crash(
            false,
            thegn_core::diagnostics::DEFAULT_CRASH_RETENTION,
        );
    }
    if let Some(lvl) = cli.log_level.as_deref() {
        cli.overrides.push(format!("log.level={lvl}"));
    }

    // Embedded output must precede both legacy migration and profile reroot.
    // Other intent tags retain the configured path below; they grant no exemption.
    if let command_intent::CommandIntent::Static(intent) =
        command_intent::classify(cli.command.as_ref())
    {
        return command_intent::dispatch_static(intent, cli.config.as_deref());
    }
    if let Some(message) = protected_refusal {
        return Err(public_refusal(message));
    }
    // Install diagnostics only after inherited and selected-profile roots have
    // passed the marked-root gate. The crash hook writes beneath state.
    thegn_core::log_trace::install_panic_hook();
    thegn_core::db::set_background_worker_hook(background_qos);

    // One-time superzej → thegn state migration (renames the old state/config/
    // app-home roots). MUST run before profile::reroot (profile roots live
    // under the app home being moved) and before the first Db::open (the WAL
    // sidecars move while no connection is open). No-op cost once migrated:
    // three stats. THEGN_NO_MIGRATE=1 (dev/bench recipes) skips it entirely.
    //
    // SKIP for the internal stdio/PTY bridges (machine0-ssh, vps-ssh, sprite-exec,
    // sprite-proxy, bridge, bridge-revtunnel): they stream straight into a pane or
    // a framed protocol channel, so the migration's stderr chatter corrupts that
    // stream (the `thegn migrate: …` line leaking into a machine0 pane). The host
    // that spawned them already ran the migration.
    let is_stdio_bridge = matches!(
        cli.command,
        Some(
            Command::Bridge
                | Command::BridgeRevtunnel { .. }
                | Command::SpriteProxy { .. }
                | Command::VpsSsh { .. }
                | Command::Machine0Ssh { .. }
                | Command::SpriteExec { .. }
                | Command::VercelExec { .. }
        )
    );
    // Resolve MCP's scope ceiling before migration and profile rerooting so
    // only an effective read grant takes the read-only startup path.
    let startup_secret_config = thegn_core::config::Config::load_layered(
        &CliProfileEnv {
            cli_profile: cli.profile.as_deref(),
        },
        &cli.overrides,
        cli.config.clone(),
    );
    secret_seal::install(startup_secret_config.secrets.key_source.as_deref());
    let startup_mcp_config = matches!(
        cli.command.as_ref(),
        Some(Command::Mcp {
            action: cmd::mcp::Action::Serve { .. }
        })
    )
    .then(|| {
        cmd::mcp::load_scope_config(
            &CliProfileEnv {
                cli_profile: cli.profile.as_deref(),
            },
            &cli.overrides,
            cli.config.clone(),
        )
    });
    let read_only_state_command = match startup_mcp_config.as_ref() {
        Some(cfg) => command_intent::classify_with_config(cli.command.as_ref(), cfg, &profile_name),
        None => command_intent::classify(cli.command.as_ref()),
    } == command_intent::CommandIntent::StateReadOnly;
    *error_policy = startup_error_policy(is_stdio_bridge, read_only_state_command);
    if protected_refusal.is_some() {
        error_policy.record = false;
    }
    // Establish ownership of the un-rerooted instance roots before the brand
    // migration can rename or create anything in an ambient state directory.
    check_instance_coherence(true)?;
    if !is_stdio_bridge && !read_only_state_command {
        report_migration(&thegn_core::migrate_brand::run_startup_migration());
    }

    // Reroot the process environment for the active profile (H) BEFORE the tokio
    // runtime or any thread starts — a whole-process firewall enforced via
    // `std::env::set_var` of profile-scoped roots (state/DB/logs), which every
    // path/sandbox/token read then honors for free. No-op for the default
    // profile (today's shared paths). Sequencing is load-bearing: a single
    // `Db::open()` before this would touch the wrong (shared) DB. Runs for
    // subcommands too, so `thegn --profile work pr …` uses the work DB.
    if read_only_state_command {
        thegn_core::profile::reroot_read_only(cli.profile.as_deref())
    } else {
        thegn_core::profile::reroot(cli.profile.as_deref())
    }
    .map_err(|error| anyhow::anyhow!("profile selection refused: {error}"))?;

    // Decide remote mode before any local audit writer can receive rows or any
    // later startup path touches local state.
    let remote_launch = cli.command.is_none() && remote_mode::selected(cli.connect.as_deref());
    remote_mode::set(remote_launch);
    if check_instance_coherence(read_only_state_command)?.is_none() {
        cmd::instance::mark_unmanaged();
    }
    if !remote_launch
        && std::env::var_os("THEGN_INSTANCE_SELECTED").as_deref() == Some(std::ffi::OsStr::new("1"))
    {
        let observed = match thegn_core::db::Db::open_read_only_current()? {
            Some(db) => Some(db.schema_version()?),
            None => None,
        };
        cmd::instance::refuse_schema_mismatch(observed, thegn_core::db::SCHEMA_VERSION)?;
    }

    // Start the lazy credential-audit writer only after all environment and instance checks.
    // Stdio bridges and read-only verbs must not open state read-write.
    if !is_stdio_bridge && !read_only_state_command {
        install_credential_audit_sink();
    }

    // Test-only: a deliberate panic to exercise the crash-report writer end to
    // end (smoke). Gated behind an env var production never sets; placed after
    // `reroot` so the report lands under the (possibly profile-scoped) state dir.
    // The panic hook (installed above) writes the report, then unwinds.
    if std::env::var_os("THEGN_PANIC_TEST").is_some() {
        crate::diag::register_identity(crate::channel_state::resolve_and_install().as_str());
        panic!("THEGN_PANIC_TEST: deliberate panic for crash-report smoke");
    }

    // A subcommand runs synchronously and exits; no subcommand launches the
    // interactive compositor (the default). `open` is special: with no live
    // instance it falls THROUGH to the interactive launch below.
    let mut config_admission_started = None;
    if let Some(command) = cli.command.take() {
        let result = if matches!(command, Command::Setup) {
            // Fall through to the interactive launch with the wizard armed.
            onboarding::request_setup_on_start();
            Err(None)
        } else if let Command::Open {
            repo,
            no_launch,
            preset,
        } = command
        {
            // `open` may fall through and become the interactive controller,
            // so it admits as the controller; the interactive launch below
            // then reuses this same published generation.
            let admission_started = std::time::Instant::now();
            let admitted =
                admit_configuration(&cli, thegn_core::db::MigrationActor::Controller, false)?;
            config_admission_started = Some(admission_started);
            let mut cfg = admitted.config().clone();
            let channel = crate::channel_state::resolve_and_install();
            crate::diag::register_identity(channel.as_str());
            // Deliberately NO `log_trace::install(Role::Cli)` here: `open` may
            // fall through to the interactive launch, whose `install(Role::Host)`
            // would then lose the global-subscriber race (log lines to stderr
            // over the TUI, no log file / startup waterfall). Record the clamp
            // silently; the TUI's `apply_startup_channel` logs it after the
            // Host install.
            let _clamped = crate::channel_state::clamp_and_record(&mut cfg, channel);
            match cmd::open::run(&cfg, &repo, no_launch, preset.as_deref()) {
                Ok(cmd::open::OpenOutcome::Delivered) => {
                    print_ignored_env_notice(&Command::Setup);
                    Ok(())
                }
                Ok(cmd::open::OpenOutcome::LaunchTui) => Err(None), // fall through
                Err(e) => {
                    print_ignored_env_notice(&Command::Setup);
                    Err(Some(e))
                }
            }
        } else {
            run_subcommand(&cli, command).map_err(Some)
        };
        match result {
            Ok(()) => return Ok(()),
            // The outer process wrapper maps typed command errors after this
            // function returns, so command-local guards and DB handles unwind
            // normally before the process exit code is selected.
            Err(Some(e)) => return Err(e),
            Err(None) => {} // `open` with no live instance: launch the TUI
        }
    }

    // Native Windows targets Windows Terminal (or another modern VT emulator).
    // Legacy conhost.exe renders the frame too poorly to degrade gracefully —
    // refuse with a clear pointer instead of looking broken.
    #[cfg(windows)]
    if !thegn_core::termcaps::modern_terminal_evidence(&thegn_core::termcaps::TermEnv::from_env()) {
        anyhow::bail!(
            "thegn requires a modern terminal on Windows — run it inside Windows Terminal \
             (https://aka.ms/terminal); legacy conhost.exe is not supported"
        );
    }

    // The interactive compositor is long-lived and owns the semantic-index growth bound.
    thegn_core::db::enable_semantic_sweep();

    // Per-profile advisory singleton (H): one interactive window per profile.
    // Advisory only — if the profile is already running we warn for named
    // profiles and continue (per-profile DBs are separate + WAL-safe; a hard
    // refusal would break running thegn inside thegn). The default profile is
    // silent for compatibility. The guard is held for the whole process
    // (released on exit/death, never stale).
    let _profile_lock = (!remote_mode::active()).then(thegn_core::profile::acquire_singleton);
    if matches!(
        _profile_lock,
        Some(thegn_core::profile::Singleton::MigrationInProgress)
    ) {
        anyhow::bail!("the active profile is migrating a session; retry after it completes");
    }
    if matches!(
        _profile_lock,
        Some(thegn_core::profile::Singleton::AlreadyRunning(_))
    ) && !thegn_core::profile::active().is_default()
    {
        thegn_core::msg::warn(&format!(
            "profile {} appears to be already running in another window; \
             continuing (windows share the profile's WAL database)",
            thegn_core::profile::name()
        ));
    }

    // Manual runtime instead of #[tokio::main]: dropping a Runtime blocks on
    // every in-flight spawn_blocking task, so quitting would wait out whatever
    // hydration is mid-flight (git/tokei/podman subprocesses — easily 100ms+).
    // shutdown_background detaches those; exit is as instant as launch.
    //
    // Explicit TUI budgets: at most four async workers and eight blocking
    // workers (twelve runtime threads total). The host is I/O-bound, so this
    // keeps idle and burst thread counts bounded without starving UI work. A
    // 45-second keep-alive avoids churning short-lived workers between nearby
    // UI reads (each thread has a glibc arena), while allowing the pool to
    // shrink after a quiet interval.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(CLIENT_RUNTIME_WORKER_THREADS)
        .max_blocking_threads(CLIENT_RUNTIME_MAX_BLOCKING_THREADS)
        .thread_keep_alive(std::time::Duration::from_secs(45))
        .thread_name("thegn-rt")
        .on_thread_start(crate::perf_rt::on_thread_start)
        .on_thread_stop(crate::perf_rt::on_thread_stop)
        .on_thread_park(crate::perf_rt::on_thread_park)
        .on_thread_unpark(crate::perf_rt::on_thread_unpark)
        .build()?;
    // Admit the configuration before the runtime starts and before the
    // terminal enters the alternate screen, so a refusal is a plain typed
    // error on the user's terminal and nothing authority-bearing has run.
    let admission_t0 = config_admission_started.unwrap_or_else(std::time::Instant::now);
    let admitted = admit_configuration(&cli, thegn_core::db::MigrationActor::Controller, false)?;
    // `[sandbox.git]` protects an explicit merge target (see provider_git).
    crate::provider_git::install_merge_target_lookup(admitted.config());
    // Resolve the remote selection (`--connect`, `THEGN_CONNECT`, or the
    // `THEGN_CONTROL_ADDR` alias) once, before the alternate screen: panes and
    // the view stream both read this answer, and a bad origin, a missing token
    // or an unusable `peer:NAME` profile is a plain error here.
    crate::control_handle::install_connect_selection(cli.connect.as_deref())?;
    let result = rt.block_on(run::main(cli, admitted, admission_t0));
    // Drain queued best-effort DB writes (yank registers, panel ui_state) before
    // exit. The writer is its own std thread, so it outlives the runtime and this
    // catches every quit path with one call.
    // Client preferences (sidebar/monitor/keymap layout) are written by their
    // own debounced writer; force any change still inside its window to disk.
    if !client_prefs::flush(std::time::Duration::from_secs(2)) {
        tracing::warn!("client preferences did not flush at shutdown");
    }
    if !remote_mode::active() {
        let db_flush = db_task::shutdown_flush(std::time::Duration::from_secs(2));
        if let Some(notice) = db_task::shutdown_notice(&db_flush) {
            tracing::warn!(%notice, "database writes did not all flush at shutdown");
            report_db_shutdown(&notice);
        }
    }
    // A daemon-disabled resurrect fire-and-forgets kills for the daemon
    // sessions it claimed; their pane_sessions records are already consumed,
    // so letting shutdown_background() abort an in-flight kill would silently
    // recreate the permanent invisible orphan the claim exists to prevent.
    // Bounded flush of any still-pending kills — a no-op (empty latch) on
    // every normal quit, so this adds nothing to the ordinary exit path.
    rt.block_on(handlers::daemon_lifecycle::flush_orphan_kills(
        std::time::Duration::from_secs(2),
    ));
    let still_running =
        crate::fold_cancel::APP_FOLD_WORKERS.cancel_and_wait(std::time::Duration::from_secs(4));
    if still_running > 0 {
        tracing::warn!(
            still_running,
            "background merge work did not stop within the 4-second shutdown bound; its gate may still be running"
        );
    }
    // Cancel and join the cover-art task and its decoder slot so exit never
    // strands a blocking decode; this is a no-op when no art is in flight.
    rt.block_on(crate::media_art::shutdown(
        std::time::Duration::from_millis(500),
    ));
    remote_mode::report();
    rt.shutdown_background();
    report_kept_sessions(handlers::daemon_lifecycle::kept_sessions());
    // The outer process wrapper prints the error after the compositor has torn
    // down its alternate screen and maps Retryable to exit 2. Returning here
    // also lets the runtime, profile lock, and other guards unwind normally.
    result
}

/// Refuse mixed instance roots and stamp a selected instance's own. `None` when
/// the process touches no installed instance (`roots_are_unmanaged`).
fn check_instance_coherence(
    read_only: bool,
) -> anyhow::Result<Option<thegn_core::instance::InstanceMarker>> {
    let home = thegn_core::util::home();
    let binary = std::env::current_exe()?;
    let selected_env = match std::env::var_os("THEGN_INSTANCE") {
        Some(value) => Some(value.into_string().map_err(|_| {
            instance_refusal("THEGN_INSTANCE is not valid UTF-8; set it to stable or dev".into())
        })?),
        None => None,
    };
    let selected =
        thegn_core::instance::selected_instance(None, selected_env.as_deref(), &binary, &home);
    // An explicit selection must parse. Without one, the only failure is a
    // binary outside every managed install path, which selects no instance.
    let selected = match selected {
        Err(error) if selected_env.is_some() => return Err(instance_refusal(error)),
        other => other,
    };
    let state = thegn_core::util::xdg_state_home();
    let config = thegn_core::util::thegn_config_dir();
    let app_home = thegn_core::util::thegn_dir();
    let roots = [state.as_path(), config.as_path(), app_home.as_path()];
    let layouts = [
        [
            thegn_core::util::xdg_state_home_for(thegn_core::sandbox_backend::host_os(), &|_| None),
            thegn_core::util::thegn_config_dir_for(thegn_core::sandbox_backend::host_os(), &|_| {
                None
            }),
            home.join(".thegn"),
        ],
        [
            home.join(
                thegn_core::instance::layout_path("dev_state")
                    .ok_or_else(|| anyhow::anyhow!("missing dev_state in instance-layout.txt"))?,
            ),
            home.join(
                thegn_core::instance::layout_path("dev_config")
                    .ok_or_else(|| anyhow::anyhow!("missing dev_config in instance-layout.txt"))?,
            ),
            home.join(
                thegn_core::instance::layout_path("dev_home")
                    .ok_or_else(|| anyhow::anyhow!("missing dev_home in instance-layout.txt"))?,
            ),
        ],
    ];
    let profile = thegn_core::profile::active();
    let marker_paths = [
        state.join("thegn/instance"),
        config.join("instance"),
        app_home.join("instance"),
    ];
    let mut marker_text: [Option<String>; 3] = [None, None, None];
    let mut marker_io_error = [false; 3];
    for (index, path) in marker_paths.iter().enumerate() {
        marker_text[index] = match read_instance_marker(path) {
            Ok(value) => value,
            Err(_) => {
                marker_io_error[index] = true;
                Some(String::new())
            }
        };
    }
    if thegn_core::instance::roots_are_unmanaged(
        selected.as_ref().ok().copied(),
        roots,
        [
            [&layouts[0][0], &layouts[0][1], &layouts[0][2]],
            [&layouts[1][0], &layouts[1][1], &layouts[1][2]],
        ],
        [
            marker_text[0].as_deref(),
            marker_text[1].as_deref(),
            marker_text[2].as_deref(),
        ],
    ) {
        return Ok(None);
    }
    let selected = selected.map_err(instance_refusal)?;
    let [stable, dev] = layouts;
    let mut defaults = match selected {
        thegn_core::instance::InstanceKind::Stable => stable,
        thegn_core::instance::InstanceKind::Dev => dev,
    };
    if !profile.is_default() {
        let profile_root = profile.root.clone();
        defaults = [
            profile_root.join("state"),
            config.clone(),
            profile_root.clone(),
        ];
    }
    if marker_io_error.iter().any(|failed| *failed) {
        let summary = ["state", "config", "THEGN_DIR"]
            .iter()
            .enumerate()
            .map(|(index, label)| {
                let state = if marker_io_error[index] {
                    "unreadable"
                } else if marker_text[index].is_some() {
                    "present"
                } else {
                    "missing"
                };
                format!("{label} root {} marker {state}", roots[index].display())
            })
            .collect::<Vec<_>>()
            .join("; ");
        return Err(instance_refusal(format!(
            "instance roots disagree for selected {}: {summary}; repair marker permissions and retry with matching roots",
            selected.as_str()
        )));
    }
    let marker = thegn_core::instance::check_root_markers(
        selected,
        roots,
        [&defaults[0], &defaults[1], &defaults[2]],
        [
            marker_text[0].as_deref(),
            marker_text[1].as_deref(),
            marker_text[2].as_deref(),
        ],
        socket_instance_for_state(std::env::var_os("THEGN_CONTROL_SOCKET"), &state, selected)
            .as_deref(),
    )
    .map_err(instance_refusal)?;
    let rendered = if marker.root_id.starts_with("legacy-") {
        thegn_core::instance::InstanceMarker {
            kind: selected,
            root_id: thegn_core::instance::root_id(
                selected,
                [&defaults[0], &defaults[1], &defaults[2]],
            ),
        }
        .render()
    } else {
        marker.render()
    };
    for path in marker_paths {
        if read_only {
            continue;
        }
        let parent = path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("invalid instance marker path"))?;
        std::fs::create_dir_all(parent)?;
        match read_instance_marker(&path) {
            Ok(Some(current)) => {
                let expected = thegn_core::instance::InstanceMarker::parse(&rendered)
                    .map_err(instance_refusal)?;
                if !matches!(
                    thegn_core::instance::InstanceMarker::parse(&current),
                    Ok(value) if value == expected
                ) {
                    return Err(instance_refusal(format!(
                        "instance roots disagree: root {} has marker {}; expected {}. Fix the instance selection or restore matching roots",
                        path.display(),
                        current.trim(),
                        rendered.trim()
                    )));
                }
            }
            Ok(None) => {
                publish_instance_marker(&path, rendered.as_bytes())?;
            }
            Err(_) => {
                return Err(instance_refusal(format!(
                    "cannot safely read instance marker {}; verify it is a small regular file with owner access",
                    path.display()
                )));
            }
        }
    }
    Ok(Some(marker))
}

pub(crate) fn instance_coherence_status() -> String {
    match check_instance_coherence(true) {
        Ok(Some(marker)) => format!("{} ({})", marker.kind.as_str(), marker.root_id),
        Ok(None) => "none (these roots belong to no installed instance)".to_owned(),
        Err(error) => format!("refused: {}", user_error_message(&error)),
    }
}

fn instance_refusal(message: String) -> anyhow::Error {
    anyhow::Error::new(cmd::Retryable(anyhow::Error::new(PublicRefusal(message))))
}

fn socket_instance_for_state(
    socket: Option<std::ffi::OsString>,
    state: &std::path::Path,
    selected: thegn_core::instance::InstanceKind,
) -> Option<String> {
    let socket = socket?;
    if socket.is_empty() {
        return None;
    }
    let Ok(socket_text) = socket.into_string() else {
        return Some("unknown (non-UTF-8 socket path)".to_owned());
    };
    let socket_path = std::path::Path::new(&socket_text);
    let endpoint = thegn_core::config_daemon::state_endpoint_key(state);
    let known = socket_path == state.join("run/daemon.sock") || socket_text.contains(&endpoint);
    if !known {
        return Some("unknown (unverifiable socket path)".to_owned());
    }
    Some(selected.as_str().to_owned())
}

fn publish_instance_marker(path: &std::path::Path, contents: &[u8]) -> anyhow::Result<()> {
    use std::io::Write as _;
    static TEMP_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("invalid instance marker path"))?;
    std::fs::create_dir_all(parent)?;
    let temp = parent.join(format!(
        ".instance-{}-{}-tmp",
        std::process::id(),
        TEMP_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    file.write_all(contents)?;
    file.sync_all()?;
    drop(file);
    match std::fs::hard_link(&temp, path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => {
            let _ = std::fs::remove_file(&temp);
            return Err(error.into());
        }
    }
    let _ = std::fs::remove_file(temp);
    let observed = read_instance_marker(path)
        .map_err(|_| {
            instance_refusal(format!(
                "cannot safely read instance marker {}",
                path.display()
            ))
        })?
        .ok_or_else(|| {
            instance_refusal(format!(
                "instance marker {} disappeared during publication",
                path.display()
            ))
        })?;
    let expected = std::str::from_utf8(contents)
        .map_err(|_| anyhow::anyhow!("instance marker contents are not UTF-8"))?;
    if !matches!(
        (thegn_core::instance::InstanceMarker::parse(&observed), thegn_core::instance::InstanceMarker::parse(expected)),
        (Ok(observed), Ok(expected)) if observed == expected
    ) {
        return Err(instance_refusal(format!(
            "instance roots disagree: root {} has a marker that does not match the selected instance; restore matching roots or set THEGN_INSTANCE to the owning instance",
            path.display()
        )));
    }
    Ok(())
}

fn read_instance_marker(path: &std::path::Path) -> std::io::Result<Option<String>> {
    use std::io::Read as _;
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.file_type().is_file() || metadata.len() > 256 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "instance marker is not a bounded regular file",
        ));
    }
    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(257).read_to_end(&mut bytes)?;
    if bytes.len() > 256 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "instance marker exceeds its size limit",
        ));
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "marker is not UTF-8"))
}

#[cfg(test)]
mod startup_order_tests {
    #[test]
    fn credential_audit_writer_starts_after_single_threaded_env_mutation() {
        let source = include_str!("main.rs");
        let main_body = source
            .split_once("fn main() -> std::process::ExitCode {")
            .and_then(|(_, body)| body.split_once("\n}\n"))
            .map(|(body, _)| body)
            .expect("main function body should be present");
        assert!(!main_body.contains("install_credential_audit_sink("));

        let run_main_body = source
            .split_once("fn run_main(")
            .and_then(|(_, body)| body.split_once("\n}\n"))
            .map(|(body, _)| body)
            .expect("run_main function body should be present");
        let scrub_git_env = run_main_body
            .find("thegn_core::util::scrub_git_env();")
            .expect("git environment scrub should be present");
        let maybe_complete = run_main_body
            .find("crate::complete::maybe_complete();")
            .expect("completion check should be present");
        let env_handoff = run_main_body
            .find("platform::secret_handoff::adopt_env_handoff()?;")
            .expect("secret handoff should be present");
        let seal_install = run_main_body
            .find("secret_seal::install(")
            .expect("seal key source install should be present");
        let migration = run_main_body
            .find("run_startup_migration()")
            .expect("brand migration should be present");
        let profile_reroot = run_main_body
            .find("thegn_core::profile::reroot(cli.profile")
            .expect("profile reroot should be present");
        let audit_sink = run_main_body
            .find("install_credential_audit_sink();")
            .expect("credential audit sink install should be present");
        let runtime = run_main_body
            .find("tokio::runtime::Builder::new_multi_thread()")
            .expect("runtime creation should be present");

        // Every audit installer starts a thread that opens the state DB, so
        // none may run before the last change to the environment, whichever
        // module it lives in.
        for installer in [
            "install_credential_audit_sink(",
            "install_persistence_sink(",
        ] {
            assert!(
                !run_main_body[..profile_reroot].contains(installer),
                "{installer} runs before the profile reroot"
            );
        }
        assert!(env_handoff < scrub_git_env);
        // The first install wins, so a second one anywhere would silently
        // decide the order this test checks.
        assert_eq!(
            run_main_body
                .matches("install_credential_audit_sink();")
                .count(),
            1
        );
        assert!(!run_main_body.contains("install_persistence_sink("));
        assert!(audit_sink > scrub_git_env);
        assert!(audit_sink > maybe_complete);
        assert!(audit_sink > seal_install);
        assert!(audit_sink > migration);
        assert!(audit_sink > profile_reroot);
        assert!(audit_sink < runtime);
        assert!(
            run_main_body[..audit_sink]
                .trim_end()
                .ends_with("if !is_stdio_bridge && !read_only_state_command {"),
            "bridges and read-only verbs must not start the read-write audit writer"
        );
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn dispatch_lead_netbridge(args: &[String]) -> anyhow::Result<i32> {
    platform::run_lead_netbridge(args)
}

fn background_qos() {
    crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
}

/// Admit this process's configuration (see `config_startup`), mapping a
/// refusal to one bounded, typed, value-free error.
fn admit_configuration(
    cli: &Cli,
    actor: thegn_core::db::MigrationActor,
    read_only_state: bool,
) -> anyhow::Result<std::sync::Arc<thegn_core::config_admission::AdmittedConfig>> {
    crate::config_startup::admit_process(crate::config_startup::ProcessInputs {
        config: cli.config.as_deref(),
        profile: cli.profile.as_deref(),
        overrides: &cli.overrides,
        actor,
        read_only_state,
    })
    .map_err(|error| {
        anyhow::anyhow!(
            "configuration refused: {error}. Nothing was started; fix the configuration (`thegn config validate` explains it) and retry"
        )
    })
}

/// Map a subcommand to the experimental [`Feature`](thegn_core::channel::Feature)
/// it belongs to, if any — the gate for refusing dev-only verbs in the stable
/// build. Returns `(verb-name, feature)`; `None` for the always-available shell
/// verbs (git/worktree/merge/land/integrate/config/doctor/…).
fn experimental_command(command: &Command) -> Option<(&'static str, thegn_core::channel::Feature)> {
    use thegn_core::channel::Feature;
    Some(match command {
        Command::Host { .. } => ("host", Feature::Providers),
        Command::Worker { .. } => ("worker", Feature::CloudWorkers),
        Command::Placement { .. } => ("placement", Feature::Placement),
        // `thegn lead` is not channel-gated here: `login` is gated on the
        // effective config (`thegn_core::channel::lead_enabled` via the clamp)
        // and the kill switch (`pause`/`resume`/`status`) must work on every
        // channel.
        // Plain `serve`, `attach`, `pair` and `session` (client/server over the
        // TCP/unix control API) are stable. Iroh commands keep their Remote
        // intent tag; relay mode has an additional dev-only channel check.
        // `thegn fleet list|cost|inspect` is stable for Sprites and Vercel envs
        // only: the verb is not gated here, `fleet_read::fleet_provider_allowed`
        // scopes what it reads to the stable providers.
        // `thegn job` is stable: selected runners include stable providers and
        // plain SSH placements.
        #[cfg(feature = "iroh")]
        Command::Serve {
            iroh_direct: true, ..
        } => ("serve --iroh-direct", Feature::Remote),
        #[cfg(feature = "iroh")]
        Command::Serve {
            iroh_relay: true, ..
        } => ("serve --iroh-relay", Feature::Remote),
        #[cfg(feature = "iroh")]
        Command::Pair {
            action: cmd::pair::PairAction::Direct { .. },
        } => ("pair direct", Feature::Remote),
        _ => return None,
    })
}

fn command_channel_refusal(
    command: &Command,
    channel: thegn_core::channel::Channel,
) -> Option<String> {
    // Remote graduated for stable as a whole (THE-2633), but relay exposure
    // remains opt-in until M-POL-15 graduates this specific mode.
    #[cfg(feature = "iroh")]
    if matches!(
        command,
        Command::Serve {
            iroh_relay: true,
            ..
        }
    ) && !relay_mode_allowed_in(channel)
    {
        return Some(stable_refusal_message("serve --iroh-relay", "remote"));
    }
    if let Some((verb, feat)) = experimental_command(command)
        && !feat.allowed_in(channel)
    {
        return Some(stable_refusal_message(verb, feat.id()));
    }
    None
}

/// The stable-channel refusal for a dev-only verb, naming the stable
/// alternative where one exists (direct iroh -> plain `serve`/`pair new`).
fn stable_refusal_message(verb: &str, feature_id: &str) -> String {
    let alt = match verb {
        "serve --iroh-direct" | "serve --iroh-relay" | "pair direct" => {
            " On stable, use client/server instead: `thegn serve` to listen and `thegn pair new` to pair a client (then `thegn attach`)."
        }
        _ => "",
    };
    format!(
        "`thegn {verb}` is a dev-channel feature ({feature_id}); this is the stable build. \
         Run the dev build (`nix run .#dev`) or {} to enable it.{alt}",
        crate::channel_state::enable_hint()
    )
}

/// Verbs that install their own logging subscriber (daemon/serve) or must keep
/// their stdout/stderr stream pristine for a framed protocol (the stdio
/// bridges) — the generic CLI diagnostics install is skipped for these.
fn verb_manages_own_logging(command: &Command) -> bool {
    matches!(
        command,
        Command::Daemon { .. }
            | Command::Serve { .. }
            | Command::Bridge
            | Command::BridgeRevtunnel { .. }
            | Command::SpriteProxy { .. }
            | Command::VpsSsh { .. }
            | Command::Machine0Ssh { .. }
            | Command::SpriteExec { .. }
            | Command::VercelExec { .. }
    )
}

/// Whether `command` may print a notice on stderr: not the stdio protocol
/// bridges, and not the daemon/serve run paths that log it themselves.
fn command_prints_startup_notice(command: &Command) -> bool {
    !verb_manages_own_logging(command)
        || matches!(
            command,
            Command::Daemon {
                action: Some(_),
                ..
            }
        )
}

/// Tell the user on stderr (never stdout, which may carry structured output)
/// that `THEGN_CHANNEL` was ignored by the resolved instance.
fn print_ignored_env_notice(command: &Command) {
    if command_prints_startup_notice(command)
        && let Some(note) = crate::channel_state::ignored_env_note()
    {
        thegn_core::msg::write_stderr_line(&format!("thegn: warning: {note}"));
    }
}

async fn run_bridge_revtunnel<S>(
    stream: S,
    listener: tokio::net::TcpListener,
    max_connections: Option<usize>,
    deadlines: thegn_svc::revtunnel::TunnelDeadlines,
) -> std::io::Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let max_connections = max_connections
        .unwrap_or(thegn_core::config::ForwardConfig::default().reverse_max_connections);
    thegn_svc::revtunnel::run_sandbox_with_limits(stream, listener, max_connections, deadlines)
        .await
}

/// Dispatch a non-interactive verb. Loads the layered config (the verbs that
/// need it) and routes to the ported `cmd` module.
fn run_subcommand(cli: &Cli, command: Command) -> anyhow::Result<()> {
    // Resolve + install the release channel so every verb (and `doctor`) sees a
    // consistent view. Experimental verbs are refused in the stable build with
    // a clear pointer to the dev channel rather than silently no-op'ing.
    let channel = crate::channel_state::resolve_and_install();
    // Before the refusal and the read-only early returns, so no path misses it.
    print_ignored_env_notice(&command);
    if let Some(message) = command_channel_refusal(&command, channel) {
        return Err(crate::public_refusal(message));
    }
    // Tidy owns its own no-init DB admission: preview must not enter configured
    // startup (which opens and prunes the writable state store) before choosing
    // whether it is read-only or taking the maintenance lease.
    if let Command::Db {
        action: cmd::db::Action::Tidy { .. },
    } = &command
    {
        return cmd::db::run(match &command {
            Command::Db { action } => action.clone(),
            _ => unreachable!(),
        });
    }
    // Vacuum previews are read-only by contract. Writable configuration
    // admission opens the state DB and prunes expired notifications, so route
    // the preview before that startup path just like tidy's preview.
    if let Command::Db {
        action: cmd::db::Action::Vacuum { dry_run: true, .. },
    } = &command
    {
        return cmd::db::run(match &command {
            Command::Db { action } => action.clone(),
            _ => unreachable!(),
        });
    }
    // Only processes that actually own long-lived shared state are controllers;
    // a worktree-resolved `thegn dispatch report` is always a client.
    let migration_actor = if matches!(
        &command,
        Command::Serve { .. } | Command::Daemon { action: None, .. }
    ) {
        thegn_core::db::MigrationActor::Controller
    } else {
        thegn_core::db::MigrationActor::Client
    };
    // Configured verbs run on one strictly admitted generation (hosts composed
    // from the store) or refuse before any effect. Source-inspection and
    // recovery verbs keep the tolerant display projection; explicitly
    // read-only state commands use strict config admission without a writable
    // state open.
    let mcp_scope_config = matches!(
        &command,
        Command::Mcp {
            action: cmd::mcp::Action::Serve { .. }
        }
    )
    .then(|| {
        cmd::mcp::load_scope_config(
            &thegn_core::config::ProcessEnv,
            &cli.overrides,
            cli.config.clone(),
        )
    });
    let intent = match mcp_scope_config.as_ref() {
        Some(cfg) => {
            command_intent::classify_with_config(Some(&command), cfg, &thegn_core::profile::name())
        }
        None => command_intent::classify(Some(&command)),
    };
    let read_only_state = matches!(&intent, command_intent::CommandIntent::StateReadOnly);
    let authority = matches!(
        &intent,
        command_intent::CommandIntent::Configured | command_intent::CommandIntent::StateReadOnly
    );
    // These two source-inspection commands intentionally keep the tolerant
    // parser so malformed regular TOML remains diagnosable. Refuse only a
    // source kind or size that cannot be safely inspected. The shared loader
    // also uses the bounded reader, so every other tolerant config consumer is
    // protected from an unread FIFO without changing its recovery behavior.
    let requires_bounded_config_source = matches!(
        &command,
        Command::Config {
            action: cmd::config::Action::Get { .. }
        } | Command::Automations {
            action: cmd::automations::Action::Test { .. }
        }
    );
    if requires_bounded_config_source {
        thegn_core::config::Config::check_layered_source_files(
            &thegn_core::config::ProcessEnv,
            cli.config.clone(),
        )
        .map_err(|error| anyhow::anyhow!(error))?;
    }
    let mut cfg = if authority {
        admit_configuration(cli, migration_actor, read_only_state)?
            .config()
            .clone()
    } else {
        let cfg = thegn_core::config::Config::load_layered(
            &thegn_core::config::ProcessEnv,
            &cli.overrides,
            cli.config.clone(),
        );
        thegn_core::db::install_migration_policy(&cfg.database, migration_actor)?;
        cfg
    };
    if read_only_state {
        let _clamped = crate::channel_state::clamp_and_record(&mut cfg, channel);
    }
    // The dry-run is store-free by contract: dispatch it before host merging,
    // diagnostics, provider installation, and the automation runtime. Config
    // loading itself reads only the caller-selected files.
    if let Command::Automations {
        action: cmd::automations::Action::Test { .. },
    } = &command
    {
        return cmd::automations::run(
            &cfg,
            match &command {
                Command::Automations { action } => action.clone(),
                _ => unreachable!(),
            },
        );
    }
    if read_only_state {
        if matches!(
            &command,
            Command::Mcp {
                action: cmd::mcp::Action::Serve { .. }
            }
        ) {
            let config_path = cli
                .config
                .clone()
                .unwrap_or_else(thegn_core::config::Config::path);
            return cmd::mcp::run(
                &cfg,
                match command {
                    Command::Mcp { action } => action,
                    _ => unreachable!(),
                },
                config_path,
            );
        }
        let db = match thegn_core::db::Db::open_read_only_current()
            .map_err(classify_read_only_state_error)?
        {
            Some(db) => db,
            None => thegn_core::db::Db::open_memory()?,
        };
        let observed = db.schema_version()?;
        let allow_newer = matches!(
            std::env::var(thegn_core::db::ALLOW_OLD_BUILD_ENV).as_deref(),
            Ok("1") | Ok("true") | Ok("yes")
        );
        if let Some(refusal) =
            thegn_core::db::schema_refusal(observed, thegn_core::db::SCHEMA_VERSION, allow_newer)
        {
            anyhow::bail!("{refusal}");
        }
        let config_path = cli
            .config
            .clone()
            .unwrap_or_else(thegn_core::config::Config::path);
        return match command {
            Command::Info(args) => cmd::info::run_with_db(&cfg, args, config_path, &db),
            Command::Env { action } => cmd::env::run_with_state(&cfg, action, &db),
            Command::Wt {
                action: cmd::wt::Action::List(args),
            }
            | Command::List { args } => cmd::list::run_with_db(&cfg, args.json, &db),
            Command::Mcp { action } => cmd::mcp::run(&cfg, action, config_path),
            _ => unreachable!("only read-only state commands carry this intent"),
        };
    }
    // Remember where it came from: a long-lived process (the daemon) re-reads
    // the same source per agent launch instead of serving a startup snapshot.
    crate::config_source::install(cli.overrides.clone(), cli.config.clone());
    if !authority {
        // Display projection only: best-effort host merge, as before.
        thegn_core::host_config::merge_db_hosts(&mut cfg);
    }
    // Diagnostics for plain CLI verbs: the WARN+ in-memory ring is installed
    // unconditionally (cheap, zero I/O) so a crash still writes a report; a
    // stderr tracing layer is added only when `THEGN_LOG` is set, so
    // `THEGN_LOG=debug thegn <verb>` works outside the TUI. Skip the process-y
    // verbs that install their own logging (daemon/serve) or must keep their
    // stdout/stderr stream pristine (the stdio bridges).
    if !verb_manages_own_logging(&command) {
        crate::diag::register_identity(channel.as_str());
        thegn_core::log_trace::install(thegn_core::log_trace::Role::Cli, &cfg.log);
    } else {
        match &command {
            Command::Daemon { .. } | Command::Serve { .. } => {}
            Command::Bridge
            | Command::BridgeRevtunnel { .. }
            | Command::SpriteProxy { .. }
            | Command::VpsSsh { .. }
            | Command::Machine0Ssh { .. }
            | Command::SpriteExec { .. }
            | Command::VercelExec { .. } => {
                // Best-effort and file-only: it must never touch stdout or stderr. Whether
                // it installed is visible only in the trace file itself.
                let installed = thegn_core::log_trace::install_bridge_file_trace();
                tracing::trace!(target: "thegn::provider", installed, "bridge file trace");
            }
            _ => {} // every other verb took the `if` branch above; a new self-logging verb lands here and installs nothing
        }
    }
    // Neutralise experimental toggles a stable build doesn't ship (see run.rs).
    // Keep the outcome for actionable tracker refusals and config inspection;
    // the WARN (once per config generation) reaches the always-on diagnostics
    // ring and optional THEGN_LOG sink without adding per-invocation stderr output.
    let clamped = crate::channel_state::clamp_and_record(&mut cfg, channel);
    crate::channel_state::warn_clamped_once(channel, &clamped);
    let cfg = cfg;
    // Soft `[[presets]]` and `[[pipeline.stages]]` warnings never reach stderr
    // from an ordinary verb (that corrupts `--json` consumers on every call).
    // `config doctor` (alias of `config validate`) lists each with its file;
    // config loading emits one summary, with individual details at debug level.
    let soft_warnings: Vec<String> = thegn_core::config_presets::preset_warnings(&cfg)
        .into_iter()
        .chain(thegn_core::config_pipeline::pipeline_warnings(&cfg))
        .collect();
    if !soft_warnings.is_empty() {
        tracing::warn!(
            count = soft_warnings.len(),
            "config has soft warnings; run `thegn config validate` for the full list"
        );
        for warning in &soft_warnings {
            tracing::debug!(
                target: "thegn::config",
                warning = %warning,
                "config warning (`thegn config doctor` lists it)"
            );
        }
    }
    crate::forge_handle::install(&cfg);
    crate::provider_factory::install_managed_key_scope(cfg.credentials.ssh.managed_key_scope);
    let profile_name = thegn_core::profile::name();
    thegn_core::profile::install_credential_shares(thegn_core::profile::profile_shares(
        &cfg,
        &profile_name,
    ));
    // Service-layer issue, CI, VPN, and snapshot consumers resolve typed refs
    // through the same host broker as provider tokens. Svc cannot link the OS
    // keyring itself, so install the process's single value-fetch chokepoint.
    thegn_svc::secret::install_resolver(crate::secret::resolve_ref_for);
    crate::git_handle::install(&cfg);
    // Every verb that can resolve a sandbox (daemon, `session open`, `env`)
    // protects an explicit `merge_queue.target_branch` under `[sandbox.git]`.
    crate::provider_git::install_merge_target_lookup(&cfg);
    // Publish the resource policy for background jobs (the merge-queue fold
    // gate, the queues' agent handoffs). They are spawned deep in a call graph
    // that carries only `[merge_queue]` config, and they are the heaviest things
    // thegn starts — so the policy is published once here, where the config is
    // already in hand. A process that never publishes (a unit test) leaves them
    // unwrapped, which is what keeps the gate tests hermetic.
    thegn_core::sandbox_cpucap::publish_background_limits(
        thegn_core::sandbox::SandboxLimits::from(&cfg.sandbox.limits),
    );
    let daemon_uses_socket_override = matches!(
        &command,
        Command::Daemon {
            socket: Some(_),
            action: None
        }
    );
    // The foreground daemon publishes its hardened, effective endpoint and
    // locator during startup. Let it prepare the locator on the override path
    // instead of initializing it here before the daemon has bound its socket.
    if !daemon_uses_socket_override {
        crate::daemon::control_publish::publish_for_config(&cfg.daemon);
    }
    crate::automation_runtime::install(&cfg);
    let config_path = cli
        .config
        .clone()
        .unwrap_or_else(thegn_core::config::Config::path);
    let repo_context = std::env::current_dir().ok();
    let transient_notification = matches!(
        &command,
        Command::Notify {
            action: cmd::notify::Action::Push { .. }
        }
    );
    let result = match command {
        Command::Voice { action } => cmd::voice::run(&cfg, action, config_path),
        Command::Automations { action } => cmd::automations::run(&cfg, action),
        Command::Lead { action } => cmd::lead::run(&cfg, action),
        Command::Worker { action } => cmd::worker::run(&cfg, *action),
        Command::Inbox { action } => cmd::inbox::run(&cfg, action),
        Command::Pr { action } => cmd::pr::run(&cfg, action),
        Command::Issue { action } => cmd::issue::run(&cfg, action, &config_path),
        Command::Kaneo { action } => cmd::kaneo::run(&cfg, action),
        Command::Dispatch { action } => cmd::dispatch::run(&cfg, action),
        Command::Stop { args } => cmd::stop::run(&cfg, args),
        Command::Supervise { action } => cmd::supervise::run(&cfg, action),
        Command::Autopilot { action } => cmd::autopilot::run(&cfg, action),
        Command::Ci { action } => cmd::ci::run(&cfg, action),
        Command::Search(args) => cmd::search::run(&cfg, args),
        Command::Scrub(args) => cmd::scrub::run(&cfg, args),
        Command::Theme { action } => cmd::theme::run(&cfg, action, config_path),
        Command::Share { action } => cmd::share::run(&cfg, action),
        Command::Forward { action } => cmd::forward::run(action),
        Command::Release { action } => cmd::release::run(action),
        Command::Wt { action } => cmd::wt::run_with_config(&cfg, action, &config_path),
        Command::Repo { action } => cmd::repos::run(&cfg, action),
        // Dispatched before run_subcommand (it may fall through to the TUI);
        // unreachable here, kept for match exhaustiveness.
        Command::Open {
            repo,
            no_launch,
            preset,
        } => cmd::open::run(&cfg, &repo, no_launch, preset.as_deref()).map(|_| ()),
        Command::Diff { args } => cmd::wt::run(&cfg, cmd::wt::Action::Diff(args)),
        Command::List { args } => cmd::wt::run(&cfg, cmd::wt::Action::List(args)),
        Command::Map {
            worktree,
            budget,
            file,
            json,
        } => cmd::map::run(&cfg, worktree, budget, file, json),
        Command::Integrate { args } => cmd::integrate::run(&cfg, &args),
        Command::Land {
            target,
            trust_gate,
            release_sandbox,
        } => cmd::land::run(&cfg, target.get(), trust_gate.trust_gate, release_sandbox),
        Command::Merge { action } => cmd::merge::run(&cfg, action),
        Command::Disk { args } => cmd::wt::run(&cfg, cmd::wt::Action::Disk(args)),
        Command::Clean { args } => cmd::wt::run(&cfg, cmd::wt::Action::Clean(args)),
        Command::Repos { json } => cmd::repos::repos(&cfg, json),
        Command::RepoTrust {
            path,
            approve,
            revoke,
        } => cmd::repos::trust(&cfg, path, approve, revoke),
        Command::Recent { count, json } => cmd::repos::recent(count, json),
        Command::Config { action } => {
            cmd::config::run(&cfg, action, config_path, repo_context.clone())
        }
        Command::Secret { action } => cmd::secret::run(&cfg, action, config_path),
        Command::Creds { action } => cmd::creds::run(&cfg, action.unwrap_or_default()),
        Command::Proxy { action } => cmd::proxy::run(&cfg, action),
        Command::Env { action } => cmd::env::run(&cfg, action),
        Command::Zone { action } => cmd::zone::run(&cfg, action),
        Command::Project { action } => cmd::project::run(&cfg, action),
        Command::Placement { action } => cmd::placement::run(&cfg, action),
        Command::Fleet { action } => cmd::fleet::run(&cfg, action),
        Command::Job { action } => cmd::job::run(&cfg, action),
        Command::Instance { action } => cmd::instance::run_action(&action),
        Command::Usage(args) => cmd::usage::run(&cfg, args),
        Command::Info(args) => cmd::info::run(&cfg, args, config_path.clone()),
        Command::Host { action } => cmd::host::run(&cfg, action),
        Command::Builder { action } => cmd::builder::run(&cfg, action),
        Command::Sandbox { action } => cmd::sandbox::run(&cfg, action),
        Command::Debug { action } => cmd::debug::run(&cfg, action),
        Command::Mcp { action } => cmd::mcp::run(&cfg, action, config_path),
        Command::Browser { action } => cmd::browser::run(&cfg, action),
        Command::Plugin { action } => cmd::plugin::run(&cfg, action, &config_path),
        Command::Agent { action } => cmd::agent::run(&cfg, action),
        Command::Skills { action } => cmd::skills::run(&cfg, action),
        Command::Api { action } => cmd::api::run(&cfg, action),
        Command::Notify { action } => cmd::notify::run(action),
        Command::Logs { action } => cmd::logs::run(&cfg, action),
        Command::Keys { action } => cmd::keys::run_cli(&cfg, &action, repo_context.as_deref()),
        Command::Db { action } => cmd::db::run(action),
        Command::Doctor {
            json,
            strict,
            fix,
            fix_terminal,
            full,
            action,
        } => cmd::doctor::run_cli(
            &cfg,
            json,
            strict,
            fix,
            fix_terminal,
            full,
            action,
            config_path,
            repo_context,
            &cli.overrides,
        ),
        // Dispatched before run_subcommand (it falls through to the TUI);
        // unreachable here, kept for match exhaustiveness.
        Command::Setup => Ok(()),
        Command::Completions { shell, static_ } => complete::print_registration(shell, static_),
        Command::Serve {
            bind,
            no_pair_url,
            unsafe_allow_plaintext_non_loopback,
            advertise_host,
            advertise_port,
            #[cfg(feature = "iroh")]
            iroh_direct,
            #[cfg(feature = "iroh")]
            iroh_relay,
        } => {
            #[cfg(feature = "iroh")]
            let iroh_listen =
                resolve_iroh_listen(iroh_direct, iroh_relay, cfg.serve.iroh.listen, channel)
                    .map_err(crate::public_refusal)?;
            #[cfg(not(feature = "iroh"))]
            if cfg.serve.iroh.listen != thegn_core::config_daemon::ServeIrohListen::Off {
                return Err(crate::public_refusal(format!(
                    "`serve.iroh.listen = \"{}\"` needs a thegn built with Iroh support; this build has none. Set it to \"off\".",
                    cfg.serve.iroh.listen.as_str()
                )));
            }
            daemon::serve_blocking(
                &cfg,
                daemon::ServeOpts {
                    bind,
                    no_pair_url,
                    unsafe_allow_plaintext_non_loopback,
                    advertise_host,
                    advertise_port,
                    #[cfg(feature = "iroh")]
                    iroh_listen,
                },
            )
        }
        Command::Session { action } => cmd::session::run(&cfg, action),
        Command::Events { action } => cmd::events::run(&cfg, action),
        Command::Views { action } => cmd::views::run(&cfg, action),
        Command::Attach { session } => cmd::attach::run(&cfg, session),
        Command::Pair { action } => cmd::pair::run(&cfg, action),
        Command::Daemon { socket, action } => cmd::daemon::run_or_serve(&cfg, socket, action),
        Command::Bridge => {
            // The resident agent: framed protocol over stdio until EOF. stdout is
            // the protocol channel — nothing else may write to it.
            thegn_svc::bridge::serve(std::io::stdin().lock(), std::io::stdout());
            Ok(())
        }
        Command::BridgeRevtunnel {
            port,
            write_stall_secs,
            idle_secs,
            lifetime_secs,
            max_connections,
        } => {
            // Reverse-tunnel sandbox endpoint: listen on loopback and mux every
            // accepted connection back to the host over stdin/stdout.
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
                let stream = tokio::io::join(tokio::io::stdin(), tokio::io::stdout());
                run_bridge_revtunnel(
                    stream,
                    listener,
                    max_connections,
                    thegn_svc::revtunnel::TunnelDeadlines::from_secs(
                        write_stall_secs,
                        idle_secs,
                        lifetime_secs,
                    ),
                )
                .await
            })?;
            Ok(())
        }
        Command::SpriteProxy {
            worktree,
            expected_provider,
            expected_account,
            expected_instance,
        } => {
            // ssh ProxyCommand: relay the in-sandbox sshd (127.0.0.1:22) over the
            // provider's TCP-over-WebSocket proxy on stdin/stdout.
            let wt = worktree
                .or_else(|| std::env::current_dir().ok()?.to_str().map(str::to_string))
                .ok_or_else(|| anyhow::anyhow!("sprite-proxy: no worktree"))?;
            let (provider, id, _workdir, provider_kind, custody_account) =
                agent::provider_proxy_target(&cfg, &wt)
                    .ok_or_else(|| anyhow::anyhow!("{}", agent::provider_proxy_refusal(&wt)))?;
            if let Some(expected) = expected_provider
                && !provider_kind.eq_ignore_ascii_case(&expected)
            {
                anyhow::bail!(
                    "sprite-proxy: resolved provider {provider_kind:?}, expected {expected:?}"
                );
            }
            if let Some(expected) = expected_account
                && custody_account != expected
            {
                anyhow::bail!(
                    "sprite-proxy: resolved custody account {custody_account:?}, expected {expected:?}"
                );
            }
            if let Some(expected) = expected_instance
                && id != expected
            {
                anyhow::bail!("sprite-proxy: resolved instance {id:?}, expected {expected:?}");
            }
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(sprite_proxy_relay(provider, id))
        }
        Command::VpsSsh {
            name,
            provider_env,
            cmd,
        } => vps_bridge::run(&cfg, &name, &cmd, provider_env.as_deref()),
        Command::Machine0Ssh { name, cmd } => machine0_bridge::run(&cfg, &name, &cmd),
        Command::SpriteExec {
            id,
            hold,
            detach,
            max,
            attach,
            status,
            cmd,
        } => match (detach, attach, status) {
            (true, _, _) => sprite_bridge::run_detach(&cfg, &id, &cmd, max),
            (false, Some(session), _) => sprite_bridge::run_attach(&cfg, &id, &session),
            (false, None, Some(session)) => sprite_bridge::run_status(&cfg, &id, &session),
            (false, None, None) => sprite_bridge::run(&cfg, &id, &cmd, hold),
        },
        Command::VercelExec { id, cmd } => vercel_bridge::run(&cfg, &id, &cmd),
        Command::SandboxArgv { target } => {
            // Resolve like every other worktree-scoped verb (explicit →
            // $THEGN_WORKTREE → git toplevel → cwd) — previously raw cwd only.
            let wt = cmd::resolve_worktree(target.get())
                .to_string_lossy()
                .into_owned();
            // Read-only debug verb ⇒ read-only side effects: suppress the
            // agent record so printing the argv can't stamp
            // `worktrees.agent = "shell"` (THE-84).
            match crate::agent::launch_spec_full(
                &cfg,
                &wt,
                None,
                "shell",
                false,
                crate::agent::LaunchExtras {
                    suppress_agent_record: true,
                    ..Default::default()
                },
            ) {
                Ok(spec) => {
                    thegn_core::outln!("{}", spec.argv.join(" "));
                }
                Err(_error) => {
                    thegn_core::msg::die(
                        "Provider launch arguments could not be resolved; check provider configuration and retry.",
                    );
                }
            }
            Ok(())
        }
    };
    if result.is_ok()
        && transient_notification
        && !crate::automation_runtime::drain(std::time::Duration::from_secs(
            cfg.automations.action_timeout_secs.saturating_add(10),
        ))
    {
        anyhow::bail!("timed out draining accepted automation events");
    }
    result
}

// cache probe

#[cfg(test)]
mod stable_refusal_tests {
    use super::command_channel_refusal;
    use super::stable_refusal_message;

    fn parse(argv: &[String]) -> super::Cli {
        use clap::Parser;
        super::Cli::try_parse_from(argv).expect("lead arguments parse")
    }

    #[test]
    fn stable_preview_lead_login_pane_is_not_refused() {
        use thegn_core::channel::{Channel, lead_enabled};

        let argv = crate::lead::setup::pane_argv_for(
            "/bin/thegn",
            false,
            &Default::default(),
            &["lead", "login"],
        );
        let cli = parse(&argv);
        let command = cli.command.as_ref().expect("lead command");
        assert!(command_channel_refusal(command, Channel::Stable).is_none());

        let mut cfg = thegn_core::config::Config {
            lead: Some(thegn_core::config_lead::LeadConfig {
                preview: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(lead_enabled(&cfg, Channel::Stable));
        let _dropped = cfg.clamp_to_channel(Channel::Stable);
        assert!(cfg.lead.is_some());
    }

    #[test]
    fn lead_kill_switch_is_never_channel_refused() {
        use thegn_core::channel::Channel;

        for verb in [
            &["lead", "pause"][..],
            &["lead", "pause", "--keep-sessions"],
            &["lead", "resume"],
            &["lead", "status"],
            &["lead", "status", "--json"],
        ] {
            let mut argv = vec!["thegn".to_string()];
            argv.extend(verb.iter().map(|s| (*s).to_string()));
            let cli = parse(&argv);
            let command = cli.command.as_ref().expect("lead command");
            for channel in [Channel::Stable, Channel::Dev] {
                assert!(command_channel_refusal(command, channel).is_none());
            }
            assert!(super::experimental_command(command).is_none());
        }
    }

    #[test]
    fn direct_iroh_refusal_names_the_stable_alternative() {
        let m = stable_refusal_message("serve --iroh-direct", "remote");
        assert!(
            m.contains("thegn serve") && m.contains("thegn pair new"),
            "{m}"
        );
        let m = stable_refusal_message("pair direct", "remote");
        assert!(m.contains("thegn pair new"), "{m}");
        assert!(!stable_refusal_message("host", "providers").contains("pair new"));
    }

    #[cfg(feature = "iroh")]
    #[test]
    fn iroh_relay_is_dev_channel_gated() {
        use super::{Cli, Command, experimental_command, relay_mode_allowed_in};
        use clap::Parser;
        use thegn_core::channel::{Channel, Feature};

        let cli = Cli::try_parse_from(["thegn", "serve", "--iroh-relay", "--no-pair-url"])
            .expect("relay serve arguments parse");
        let command = cli.command.as_ref().expect("parsed command");
        assert!(matches!(
            command,
            Command::Serve {
                iroh_relay: true,
                iroh_direct: false,
                ..
            }
        ));
        assert_eq!(
            experimental_command(command),
            Some(("serve --iroh-relay", Feature::Remote))
        );
        assert!(!relay_mode_allowed_in(Channel::Stable));
        assert!(relay_mode_allowed_in(Channel::Dev));
        assert!(command_channel_refusal(command, Channel::Stable).is_some());
        assert!(command_channel_refusal(command, Channel::Dev).is_none());

        let direct = Cli::try_parse_from(["thegn", "serve", "--iroh-direct", "--no-pair-url"])
            .expect("direct serve arguments parse");
        assert!(
            command_channel_refusal(
                direct.command.as_ref().expect("parsed direct command"),
                Channel::Stable,
            )
            .is_none()
        );
    }

    #[cfg(feature = "iroh")]
    #[test]
    fn iroh_relay_refusal_names_the_stable_alternative() {
        let message = stable_refusal_message("serve --iroh-relay", "remote");
        assert!(message.contains("`thegn serve` to listen"), "{message}");
        assert!(message.contains("thegn pair new"), "{message}");
        assert!(message.contains("THEGN_CHANNEL=dev"), "{message}");
    }

    #[cfg(feature = "iroh")]
    #[test]
    fn iroh_relay_and_direct_conflict() {
        use clap::Parser;

        let error =
            match super::Cli::try_parse_from(["thegn", "serve", "--iroh-relay", "--iroh-direct"]) {
                Err(error) => error,
                Ok(_) => panic!("relay and direct modes conflict"),
            };
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[cfg(feature = "iroh")]
    #[test]
    fn config_relay_without_flag_selects_relay() {
        assert_eq!(
            super::resolve_iroh_listen(
                false,
                false,
                thegn_core::config_daemon::ServeIrohListen::Relay,
                thegn_core::channel::Channel::Dev,
            ),
            Ok(crate::daemon::IrohListen::Relay)
        );
    }

    #[cfg(feature = "iroh")]
    #[test]
    fn config_direct_without_flag_selects_direct() {
        assert_eq!(
            super::resolve_iroh_listen(
                false,
                false,
                thegn_core::config_daemon::ServeIrohListen::Direct,
                thegn_core::channel::Channel::Stable,
            ),
            Ok(crate::daemon::IrohListen::Direct)
        );
    }

    #[cfg(feature = "iroh")]
    #[test]
    fn iroh_direct_flag_overrides_config() {
        assert_eq!(
            super::resolve_iroh_listen(
                true,
                false,
                thegn_core::config_daemon::ServeIrohListen::Relay,
                thegn_core::channel::Channel::Stable,
            ),
            Ok(crate::daemon::IrohListen::Direct)
        );
    }

    #[cfg(feature = "iroh")]
    #[test]
    fn iroh_relay_flag_overrides_config_direct() {
        assert_eq!(
            super::resolve_iroh_listen(
                false,
                true,
                thegn_core::config_daemon::ServeIrohListen::Direct,
                thegn_core::channel::Channel::Dev,
            ),
            Ok(crate::daemon::IrohListen::Relay)
        );
    }

    #[cfg(feature = "iroh")]
    #[test]
    fn stable_refuses_config_relay_with_the_flag_message() {
        assert_eq!(
            super::resolve_iroh_listen(
                false,
                false,
                thegn_core::config_daemon::ServeIrohListen::Relay,
                thegn_core::channel::Channel::Stable,
            ),
            Err(stable_refusal_message("serve --iroh-relay", "remote"))
        );
    }

    #[cfg(feature = "iroh")]
    #[test]
    fn config_off_and_no_flag_is_off() {
        assert_eq!(
            super::resolve_iroh_listen(
                false,
                false,
                thegn_core::config_daemon::ServeIrohListen::Off,
                thegn_core::channel::Channel::Stable,
            ),
            Ok(crate::daemon::IrohListen::Off)
        );
    }
}

#[cfg(feature = "iroh")]
fn relay_mode_allowed_in(channel: thegn_core::channel::Channel) -> bool {
    matches!(channel, thegn_core::channel::Channel::Dev)
}

/// Pick the Iroh listener for `thegn serve`: an explicit flag wins over
/// `[serve.iroh] listen`. Relay mode is refused off the dev channel with the
/// same message as `--iroh-relay`, whichever source asked for it.
#[cfg(feature = "iroh")]
fn resolve_iroh_listen(
    direct: bool,
    relay: bool,
    configured: thegn_core::config_daemon::ServeIrohListen,
    channel: thegn_core::channel::Channel,
) -> Result<daemon::IrohListen, String> {
    let listen = if direct || relay {
        daemon::IrohListen::from_flags(direct, relay)
    } else {
        daemon::IrohListen::from(configured)
    };
    let verb = match listen {
        daemon::IrohListen::Off => return Ok(listen),
        daemon::IrohListen::Direct => "serve --iroh-direct",
        daemon::IrohListen::Relay => "serve --iroh-relay",
    };
    if listen == daemon::IrohListen::Relay && !relay_mode_allowed_in(channel) {
        return Err(stable_refusal_message(verb, "remote"));
    }
    let feature = thegn_core::channel::Feature::Remote;
    if !feature.allowed_in(channel) {
        return Err(stable_refusal_message(verb, feature.id()));
    }
    Ok(listen)
}

/// The interactive client is mostly I/O-bound; keep its async scheduler small
/// and cap blocking work so occasional bursts cannot create dozens of threads.
const CLIENT_RUNTIME_WORKER_THREADS: usize = 4;
// mechanism: runtime sizing internal
const CLIENT_RUNTIME_MAX_BLOCKING_THREADS: usize = 8;

#[cfg(test)]
mod cli_profile_env_tests {
    use super::cli_profile_value;

    #[test]
    fn blank_cli_profile_falls_back_to_the_environment_like_the_reroot() {
        let env = || Some("work".to_string());
        assert_eq!(cli_profile_value(Some("  "), env).as_deref(), Some("work"));
        assert_eq!(cli_profile_value(Some(""), env).as_deref(), Some("work"));
        // The reroot resolves the same selector for these inputs.
        assert_eq!(
            thegn_core::profile::resolve_selector(Some("  "), Some("work"))
                .unwrap()
                .name,
            "work"
        );
        assert_eq!(
            cli_profile_value(Some("cli"), env).as_deref(),
            Some("cli"),
            "a nonblank --profile still wins"
        );
        assert_eq!(cli_profile_value(None, env).as_deref(), Some("work"));
        assert_eq!(cli_profile_value(Some(" "), || None), None);
    }
}

#[cfg(test)]
mod startup_notice_tests {
    use super::{Cli, command_prints_startup_notice};
    use clap::Parser;

    /// The ignored-`THEGN_CHANNEL` notice reaches ordinary and read-only verbs
    /// and daemon management, and stays off the stdio protocol and the daemon
    /// run path (which logs it itself).
    #[test]
    fn notice_covers_cli_verbs_and_spares_protocol_streams() {
        for (args, expected) in [
            (vec!["thegn", "info"], true),
            (vec!["thegn", "daemon", "stop"], true),
            (vec!["thegn", "daemon"], false),
            (vec!["thegn", "bridge"], false),
        ] {
            let cli = Cli::try_parse_from(args.clone()).unwrap();
            let command = cli.command.as_ref().unwrap();
            assert_eq!(command_prints_startup_notice(command), expected, "{args:?}");
        }
    }
}

#[cfg(test)]
mod runtime_sizing_tests {
    use super::{CLIENT_RUNTIME_MAX_BLOCKING_THREADS, CLIENT_RUNTIME_WORKER_THREADS};

    #[test]
    fn client_runtime_thread_counts_are_bounded_for_a_tui() {
        assert_eq!(CLIENT_RUNTIME_WORKER_THREADS, 4);
        assert_eq!(CLIENT_RUNTIME_MAX_BLOCKING_THREADS, 8);
    }
}

#[cfg(test)]
mod bridge_revtunnel_tests {
    use super::run_bridge_revtunnel;
    use std::time::Duration;
    use thegn_core::revtunnel::{Frame, FrameDecoder, SYNC_MAGIC};
    use thegn_svc::revtunnel::TunnelDeadlines;
    use tokio::io::AsyncReadExt;

    async fn next_frame<R>(reader: &mut R, decoder: &mut FrameDecoder) -> Frame
    where
        R: tokio::io::AsyncRead + Unpin,
    {
        loop {
            if let Some(frame) = decoder.next_frame().unwrap() {
                return frame;
            }
            let mut bytes = [0; 1024];
            let count = reader.read(&mut bytes).await.unwrap();
            assert_ne!(count, 0, "bridge stream ended before the expected frame");
            decoder.push(&bytes[..count]);
        }
    }

    #[tokio::test]
    async fn bridge_revtunnel_enforces_configured_low_connection_cap() {
        let (sandbox, mut peer) = tokio::io::duplex(4096);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let bridge = tokio::spawn(run_bridge_revtunnel(
            sandbox,
            listener,
            Some(1),
            TunnelDeadlines::default(),
        ));

        let mut sync = vec![0; SYNC_MAGIC.len()];
        tokio::time::timeout(Duration::from_secs(2), peer.read_exact(&mut sync))
            .await
            .expect("bridge sync marker timed out")
            .unwrap();
        assert_eq!(sync, SYNC_MAGIC);

        let first = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut decoder = FrameDecoder::new();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), next_frame(&mut peer, &mut decoder))
                .await
                .expect("first sandbox connection did not open"),
            Frame::Open(1)
        );

        let mut excess = tokio::net::TcpStream::connect(addr).await.unwrap();
        assert!(
            tokio::time::timeout(
                Duration::from_millis(100),
                next_frame(&mut peer, &mut decoder)
            )
            .await
            .is_err(),
            "bridge sent a second Open despite the configured cap of one"
        );
        let mut byte = [0; 1];
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), excess.read(&mut byte))
                .await
                .expect("bridge kept the excess socket open")
                .unwrap(),
            0,
            "bridge should drop the excess sandbox socket"
        );

        drop(first);
        drop(excess);
        drop(peer);
        bridge.abort();
    }
}

const _: () = assert!(CLIENT_RUNTIME_WORKER_THREADS + CLIENT_RUNTIME_MAX_BLOCKING_THREADS <= 12);

#[cfg(test)]
mod cli_ui_inventory_tests {
    use clap::CommandFactory;

    // Each visible root command is either connected to an in-app operation or
    // explicitly retained as a CLI/integration surface. New commands must be
    // classified here before they can silently miss the UI inventory.
    const UI_ROUTES: &[&str] = &[
        "agent",
        "attach",
        "ci",
        "config",
        "env",
        "forward",
        "host",
        "inbox",
        "integrate",
        "issue",
        "keys",
        "land",
        "lead",
        "merge",
        "mcp",
        "notify",
        "open",
        "plugin",
        "pr",
        "program",
        "repo",
        "search",
        "serve",
        "setup",
        "share",
        "skills",
        "theme",
        "usage",
        "voice",
        "wt",
        "zone",
    ];

    const CLI_OR_INTEGRATION_ONLY: &[&str] = &[
        "api",
        "automations",
        "autopilot",
        "browser",
        "builder",
        "completions",
        "creds",
        "db",
        "debug",
        "dispatch",
        "doctor",
        "events",
        "fleet",
        "info",
        "instance",
        "job",
        "kaneo",
        "logs",
        "map",
        "pair",
        "placement",
        "proxy",
        "release",
        "sandbox",
        "sandbox-argv",
        "scrub",
        "secret",
        "session",
        "stop",
        "supervise",
        "views",
        "worker",
    ];

    #[test]
    fn every_visible_public_command_has_an_inventory_decision() {
        let mut command = <crate::Cli as CommandFactory>::command();
        command.build();
        let visible: std::collections::BTreeSet<&str> = command
            .get_subcommands()
            .filter(|subcommand| !subcommand.is_hide_set() && subcommand.get_name() != "help")
            .map(|subcommand| subcommand.get_name())
            .collect();
        let decisions: std::collections::BTreeSet<&str> = UI_ROUTES
            .iter()
            .chain(CLI_OR_INTEGRATION_ONLY)
            .copied()
            .collect();

        for name in visible.iter().copied() {
            assert!(
                decisions.contains(name),
                "public command {name} lacks a UI or CLI-only decision"
            );
        }
        for name in decisions.iter().copied() {
            assert!(
                visible.contains(name),
                "stale CLI/UI inventory entry {name}"
            );
        }
    }
}
