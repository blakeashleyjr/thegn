//! thegn-core — the substrate-agnostic heart of thegn.
//!
//! Everything here is independent of the UI substrate (the native host): SQLite
//! state, git/worktree/repo logic, the sandbox + remote transport seams, config
//! layering, the theme palette, and structured logging. No module here references
//! a multiplexer, a terminal emulator, or a renderer — that is enforced by keeping
//! `tokio`, `termwiz`, and the native service crates out of this crate's
//! dependency set. The `keymap` module is the keybinding *registry* (effective
//! bindings + collision detection for the cheatsheet/`keys validate`); the host
//! owns terminal chord→Action routing.

pub use thegn_proto::action_authz;
pub mod account;
pub mod activity;
pub mod agent_worktree;
// The activity FSM's pure transition; see the module's own docs. Public because
// it has two observers: the compositor's worktree-keyed `activity::poll` and the
// pane daemon's session-keyed `session_activity` — one decision function, so the
// two can never drift into disagreeing about what "quiet" means.
pub mod activity_step;
pub mod admission;
pub mod agent_error;
pub mod agent_task;
pub mod aggregate;
pub mod ansi_cells;
pub mod approval_digest;
pub mod approval_request;
pub mod archive_list;
pub mod argv_template;
pub mod asciicast;
pub mod attention;
pub mod automation;
pub mod automation_authoring;
pub mod automation_autonomy;
pub mod automation_budget;
pub mod automation_control;
pub mod automation_issue;
pub mod automation_schedule;
pub mod autopilot;
pub mod axis;
pub mod backoff;
pub mod blame;
pub mod brief_render;
pub mod budget_alert;
pub mod builder_image;
pub mod builder_status;
pub mod builder_tree;
pub mod bundle;
pub mod calendar;
pub mod capabilities;
pub use thegn_proto::capability;
pub mod capacity;
pub mod cgroup_placement;
pub mod channel;
pub mod ci;
pub mod ci_log;
pub mod claude_cloud;
pub mod client_scope;
// Shared MCP/native-shell command admission and receipt policy (THE-2336).
pub mod command_authority;
pub mod commit_msg;
pub mod completion;
pub mod config;
pub mod config_activity;
pub mod config_admission;
pub mod config_admission_store;
pub mod config_automations;
pub mod config_autopilot;
pub mod config_budget;
pub mod config_calendar;
pub mod config_ci;
pub mod config_compat;
pub mod config_daemon;
pub mod config_defaults;
mod config_diagnostics;
pub mod config_drawer;
pub mod config_duration;
pub mod config_env_tables;
pub mod config_forge;
pub mod config_gate;
pub mod config_git;
pub mod config_host_discovery;
pub mod config_inbox;
pub mod config_issues;
pub mod config_jobs;
pub mod config_lead;
pub mod config_loc;
pub mod config_media;
pub mod config_merge;
pub mod config_model_proxy;
pub mod config_network;
pub mod config_notifications;
pub mod config_pipeline;
pub mod config_placement;
pub mod config_pr_queue;
pub mod config_presets;
pub mod config_preview;
pub mod config_privacy;
pub mod config_push;
pub mod config_remote;
pub mod config_repo;
pub mod config_resolve;
pub mod config_sandbox;
pub mod config_schema;
pub mod config_skills;
pub mod config_theme;
pub mod config_ui;
pub mod config_validate;
pub mod config_voice;
pub mod config_vpn;
pub mod config_weather;
pub mod config_workers;
pub mod config_write;
pub mod connections;
pub mod connectivity;
pub mod control;
pub mod control_audit;
pub mod idempotency;
pub use thegn_proto::client_timeouts;
pub use thegn_proto::control_dto;
pub use thegn_proto::control_error;
pub use thegn_proto::control_invite;
pub use thegn_proto::control_routes;
pub use thegn_proto::control_wire;
pub use thegn_proto::for_each_control_route;
pub use thegn_proto::open_fields;

pub use thegn_proto::features;
pub mod cpu_attrib;
pub mod custom_cmd;
pub mod db;
mod db_account;
pub mod db_approval_effects;
mod db_automation;
pub mod db_automation_rules;
mod db_autopilot;
mod db_aux;
pub mod db_backup;
mod db_cache;
mod db_calendar;
mod db_ci;
pub mod db_clone_provenance;
pub mod db_compute;
mod db_control;
pub mod db_credentials;
mod db_dispatch;
mod db_dispatch_capability;
pub mod db_dispatch_epoch;
mod schema_compat;
pub use db_dispatch_capability::{
    CapabilityGrant, CapabilityMint, CapabilityRefusal, CapabilityVerb, MAX_CAPABILITY_TTL_MS,
    capability_token_digest, parse_capability_token,
};
mod db_gate_attest;
pub use db_gate_attest::{GateAttestationRefusal, StoredGateAttestation};
pub mod db_conn_gate;
mod db_glyph;
mod db_hibernate;
pub mod db_inbox;
mod db_intent;
mod db_iroh;
mod db_lanes;
mod db_lead_events;
pub mod db_merge_landed;
pub mod db_migrate;
mod db_model_proxy;
mod db_notification;
pub mod db_open_stats;
pub mod db_pipeline_supervise;
pub mod db_placement;
mod db_pool;
pub mod db_pr_agent_outcome;
pub mod db_producer_lease;
mod db_projects;
pub mod db_remote_health;
mod db_review_tasks;
pub mod db_sandbox_backend_hint;
mod db_semantic;
mod db_session_migration;
mod db_trust;
mod db_usage;
mod db_vacuum;
pub mod db_workers;
pub mod docx_text;
pub mod git_spawn_stats;
pub use db_vacuum::{
    AUTO_CONVERT_MAX_LIVE_BYTES, AutoVacuum, CONVERT_HEADROOM_BYTES, ConvertOutcome, DbSpace,
    HostRoom, INCREMENTAL_PAGES_PER_ROUND, INCREMENTAL_STEPS_PER_PASS, MaintenanceReport,
    MaintenanceStep, NOTIFICATION_READ_RETENTION_SECS, VacuumError, conversion_needs_bytes,
    plan_maintenance,
};
mod db_workspace;
pub mod db_workspace_forget;
mod db_worktree_identity;
mod db_zones;
pub mod debug;
pub mod delivery_registry;
pub mod devcontainer;
pub mod devcontainer_features;
pub mod devcontainer_inventory;
pub mod devcontainer_overlay;
pub mod devcontainer_privilege;
pub mod devcontainer_select;
pub mod devenv;
pub mod device_policy;
pub mod diff_highlight;
pub mod diff_sbs;
pub mod difft;
pub mod direnv;
pub mod disk;
pub mod disk_fill;
pub mod disk_reclaim;
pub mod editor;
pub mod egress;
pub mod egress_nft;
pub mod egress_ranges;
pub mod env;
pub mod env_contract;
pub mod envbuild;
pub mod envplan;
pub mod event_bus;
pub mod file_manager;
pub mod fold;
pub mod forge;
pub mod forward;
pub mod frecency;
pub mod fsperm;
pub mod gate;
pub mod git_config_heal;
pub mod git_identity;
pub mod git_memo;
pub mod git_operand;
pub mod git_run;
pub mod github;
pub mod gitrefs;
pub mod gitviz;
pub mod grants;
pub mod palette_search;
// The one SSH host-key verification policy table (4 connection classes + one
// argv chokepoint). See the module docs; a shrink-only ratchet keeps host-key
// literals out of every other call site.
pub mod hostkey;
pub mod input_hold;
pub mod jj;
// Bounded, TTL'd holding pen for recently-dead things (the daemon's exited
// sessions), so a supervisor that polls a moment late still gets an answer.
pub mod diagnostics;
pub mod graveyard;
pub mod harness;
pub mod heal;
pub mod heavy_gate;
pub mod help;
pub mod history;
pub mod hooks;
pub mod host;
pub mod host_config;
pub mod host_config_checked;
pub mod host_db;
pub mod host_db_capture;
mod host_db_snapshot;
pub mod host_definition_snapshot;
pub mod host_exec_paths;
pub mod host_machine;
pub mod host_probe;
pub mod i18n;
pub mod i18n_format;
mod i18n_locale;
pub use i18n_locale::neutralize_bidi_controls;
pub mod i18n_parity;
mod i18n_pseudo;
pub mod identity;
pub mod image;
pub mod inbox;
pub mod info_facts;
pub mod info_model;
pub mod info_resolve;
pub mod instance;
pub mod inventory;
pub mod iroh_wire;
pub mod issue;
pub mod issue_snapshot;
pub mod keymap;
pub mod launch_backend;
pub mod launch_class;
pub mod launch_kind;
pub mod layout_import;
pub mod lead_bar;
pub mod lead_confine;
pub mod lead_events;
pub mod lead_input;
pub mod lead_net;
pub mod lead_sandbox;
pub mod lead_wake;
pub mod lifecycle;
pub mod loc;
pub mod locale_tag;
pub mod location_id;
pub mod log;
pub mod log_redact;
pub mod log_trace;
pub mod log_view;
pub mod lsp_registry;
pub mod managed_ssh;
pub mod managed_tool;
pub mod mcp;
pub mod media;
pub mod mem_health;
pub mod merge_classify;
pub mod merge_guard;
pub mod merge_identity_drift;
pub mod merge_lifecycle;
pub mod merge_queue_view;
pub mod merge_strategy;
pub mod merge_sweep;
pub mod metrics;
pub mod migrate_brand;
pub mod model_credential_consent;
pub mod models;
pub mod msg;
pub mod notification;
pub mod notification_query;
pub mod notification_render;
pub mod notification_route;
pub mod notification_scope;
pub mod notification_sound;
pub mod notify_debounce;
pub mod numfmt;
pub mod push_approval;
pub mod push_inbox;
pub mod quarantine;
// `OSC 9` / `OSC 777` attention signalling: how a process says "I need you"
// instead of thegn guessing from CPU and silence.
pub mod lane_feeder;
pub mod osc_attention;
pub mod out;
pub mod output_match;
pub mod outward_gate;
// Pure lane attempt transitions and queue scheduling policy.
pub mod lane_status;
pub mod lanes;
pub mod overview;
pub mod pane_memwatch;
pub mod paste_drop;
pub mod patch;
pub mod picker;
pub mod pipeline_approval;
pub mod pipeline_chunk;
pub mod pipeline_claim;
pub mod pipeline_exit;
pub mod pipeline_gate_attest;
pub mod pipeline_identity;
pub mod pipeline_launch_digest;
pub mod pipeline_merge_admission;
pub mod pipeline_reap;
pub mod pipeline_report;
pub mod pipeline_resume;
pub mod pipeline_run;
pub mod pipeline_supervise;
pub mod pipeline_validate;
pub mod pipeline_verdict;
pub mod placement;
#[cfg(test)]
mod platform_ratchet_tests;
pub mod plugin_api;
pub mod plugin_app;
pub mod plugin_status;
pub mod pr_merge_outcome;
pub mod pr_queue;
pub mod pr_review_tasks;
pub mod preview;
pub mod privacy_scrub;
pub mod proc_registry;
pub mod producer_arm;
pub mod producer_lease;
pub mod producer_status;
pub mod profile;
pub mod progress;
pub mod project;
pub mod projection;
pub mod provider_admission;
pub mod provider_credentials;
pub mod provision_journal;
pub mod proxy;
pub mod pull_progress;
pub mod rebase_todo;
pub mod recipe_header;
pub mod remote_health;
pub mod remote_table;
#[cfg(test)]
mod spawn_ratchet_tests;
// The canonical secret-redaction seam: one sensitive-key predicate + JSON
// masker shared by every leak surface (MCP docs, crash reporter, doctor, the
// typed SecretRef). See the module docs — new surfaces import from here.
pub mod redact;
pub mod reflog;
pub mod registers;
pub mod release_bump;
pub mod remote;
pub mod remote_tripwire;
pub mod remote_tune;
pub mod repo;
pub mod repo_map;
pub mod repo_trust;
pub mod resource_alert;
pub mod retry;
pub mod review;
pub mod revtunnel;
pub mod sandbox;
pub mod sandbox_apple_net;
pub mod sandbox_backend;
pub mod sandbox_build;
pub mod sandbox_compose;
pub mod sandbox_control_guard;
pub mod sandbox_cpucap;
pub mod sandbox_dormant;
pub mod sandbox_events;
pub mod sandbox_events_podman;
pub mod sandbox_floor;
pub mod sandbox_hidden;
pub mod sandbox_intent;
pub mod sandbox_inventory;
pub mod sandbox_manage;
pub mod sandbox_manifest;
pub mod sandbox_matrix;
pub mod sandbox_mountcheck;
pub mod sandbox_mounts;
pub mod sandbox_pin;
pub mod sandbox_policy_fp;
pub mod sandbox_prefetch;
pub mod sandbox_preflight;
pub mod sandbox_runtime;
#[allow(
    rustdoc::private_intra_doc_links,
    reason = "frozen file (CONTRIBUTING B7) links a pub(crate) fn; remove when the freeze lifts"
)]
pub mod sandbox_runtime_escape;
pub mod sandbox_support;
pub mod sandbox_tmp_hint;
pub mod sandbox_truth;
pub mod sandbox_userns;
pub mod sandbox_volume_owner;
pub mod sandbox_worker_ready;
pub mod scan_sched;
pub mod scheduler;
pub mod seam;
pub mod search;
pub mod seatbelt_sbpl;
pub mod seatbelt_sbpl_lint;
pub mod seatbelt_violation;
pub mod session_fork;
pub mod session_migration;
pub mod skills;
// The value-free secret audit trail (target `thegn::secret::audit`).
pub mod secret_audit;
// Credentials handed over outside the environment, and the lookup by name.
pub mod secret_env;
// Enumerate every configured secret reference in a Config (one source for the
// CLI, `config validate`'s plaintext warning, and doctor's presence rows).
pub mod secret_scan;
// The SecretStore provider seam (keyring/file/env impl, exec reserved).
pub mod search_replace;
pub mod seatbelt_probe;
pub mod secret_store;
// The typed secret-reference vocabulary (keyring/env/file/literal), parsed once
// at config load; redacted Debug, no Display/Serialize of a literal value.
#[cfg(test)]
mod secret_test_corpus;
pub mod secretref;
pub mod semantic;
pub mod semantic_graph;
pub mod series;
pub mod series_store;
pub mod series_window;
// The pane daemon's per-session observer of the activity FSM (one decision
// function, two observers -- see the module docs).
pub mod session_activity;
pub mod share;
pub mod shared_layout;
pub mod shellinv;
pub mod snapshot_meta;
pub mod spillover;
pub mod sprite_hold;
pub mod ssh_creds;
pub mod stage_land;
pub mod startup;
pub mod stop;
pub mod store;
pub mod submodule;
pub mod syncstate;
pub mod tailnet;
pub use thegn_proto::stream_class;
pub use thegn_proto::term_snapshot;
pub use thegn_proto::termcaps;
pub use thegn_proto::terminal_text;
#[cfg(any(test, feature = "test-utils"))]
pub mod test_support;
pub mod ui_text;
// Public under `test-utils` so dependent crates get the SAME guard rather than
// growing their own — `testenv`'s whole point is one mutex per resource, and a
// per-crate copy is how that invariant erodes. Compiled out of a normal build.
#[cfg(any(test, feature = "test-utils"))]
pub mod testenv;
pub mod theme;
pub mod theme_contrast;
pub mod theme_identity;
pub mod theme_import;
pub mod theme_resolve;
pub mod theme_user;
pub use thegn_proto::thread_name;
pub use thegn_proto::view;
pub mod time_policy;
pub mod toolchain;
pub mod toolchain_activation;
pub mod transport_error;
pub mod trust_class;
pub mod url_launch;
pub mod usage;
pub mod usage_alert;
pub mod usage_tokens;
pub mod usage_view;
pub mod usage_wire;
pub mod util;
pub mod vercel;
pub mod viz;
pub mod viz_raster;
pub mod voice;
pub mod voice_text;
pub mod weather;
pub mod work;
pub mod worker;
pub mod worker_api;
pub mod worker_budget;
pub mod worker_untrusted;
pub mod workspace_mode;
pub mod workspace_overlay;
pub mod worktree;
pub mod worktree_owner;
pub mod worktree_suppress;
pub mod wt_batch;
pub mod wt_prune;
pub mod zone;
