//! `thegn plugin` — inspect the plugin set without launching the compositor.
//!
//! - `list` — every discovered plugin (`[[plugins]]` config entries plus
//!   `<config_dir>/plugins/*/plugin.toml`), with mode, enabled state and
//!   negotiation status. Reads the same loader the running UI uses, so what
//!   this prints is what the compositor will start.
//! - `check` — full validation (api compatibility, command presence,
//!   contribution acceptance, id clashes, unparseable manifests); exits
//!   non-zero when any *enabled* plugin fails, so it fits a hook.
//! - `preview` — render a synthetic fixture or trace, or (with
//!   `--plugin-dir --headless`) a real resident plugin's first view, through
//!   the shared app renderer.
//!
//! There is no `restart` verb: crashed resident plugins restart themselves
//! with backoff, and deliberate restarts ride config hot-reload.

mod live;
mod live_tile;
mod preview;
mod trace;

use anyhow::Result;
use clap::Subcommand;
use serde::Serialize;
use std::path::{Path, PathBuf};
use thegn_core::config::Config;
use thegn_core::outln;
#[cfg(test)]
use thegn_svc::plugin::LoadedPlugin;
use thegn_svc::plugin::loader::{AdmittedPlugin, PluginDecision};

const LIVE_HEALTH_UNAVAILABLE: &str = "no attached compositor";
const CONTAINMENT_NOTE: &str = concat!(
    "capabilities and scopes are protocol permissions, not containment: ",
    "a plugin with containment none runs unsandboxed as your user; ",
    "the platform sandbox confines it to its own directory, its state ",
    "directory and its declared fs and network grants"
);

fn containment_line(admitted: &AdmittedPlugin) -> String {
    format!(
        "  containment: {} ({CONTAINMENT_NOTE})",
        thegn_svc::plugin::loader::containment(admitted)
    )
}

/// The trust token for one plugin: `sandboxed` when it was admitted without
/// `trusted_native` and so launches under the plugin sandbox (THE-536C).
fn trust_token(admitted: &AdmittedPlugin) -> &'static str {
    let plugin = &admitted.plugin;
    if !plugin.spec.enabled {
        plugin.spec.native_trust().status_token()
    } else if plugin.spec.trusted_native {
        "trusted-native"
    } else if matches!(admitted.decision, PluginDecision::Admitted(_)) {
        "sandboxed"
    } else {
        "refused-untrusted"
    }
}

fn list_containment_note() -> String {
    format!("note: {CONTAINMENT_NOTE}")
}

/// Stable plugin lifecycle vocabulary. The offline CLI can authoritatively
/// identify only `DisabledByConfig`; the remaining live states are reserved
/// for the compositor health publication follow-up.
///
/// The reserved variants are therefore constructed only by the vocabulary test
/// until that follow-up lands, which is what the `dead_code` exemption records.
/// Deleting them would make the follow-up redesign the published contract
/// instead of filling it in.
#[cfg_attr(
    not(test),
    allow(dead_code, reason = "reserved live states; see the doc comment")
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum PluginState {
    DisabledByConfig,
    Starting,
    Healthy,
    Degraded,
    CrashDisabled,
    Stopped,
    Unknown,
}

impl PluginState {
    /// Every variant, so the vocabulary test can assert one stable name per
    /// state in both output forms. Only the test needs it today.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "exercised by the vocabulary test only")
    )]
    const ALL: [Self; 7] = [
        Self::DisabledByConfig,
        Self::Starting,
        Self::Healthy,
        Self::Degraded,
        Self::CrashDisabled,
        Self::Stopped,
        Self::Unknown,
    ];

    const fn as_str(self) -> &'static str {
        match self {
            Self::DisabledByConfig => "disabled-by-config",
            Self::Starting => "starting",
            Self::Healthy => "healthy",
            Self::Degraded => "degraded",
            Self::CrashDisabled => "crash-disabled",
            Self::Stopped => "stopped",
            Self::Unknown => "unknown",
        }
    }
}

/// The health projection used by both `plugin list` output modes. `None`
/// means that no authoritative compositor/supervisor snapshot was available;
/// it must never be rendered as healthy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct PluginHealth {
    state: PluginState,
    live_health: &'static str,
    live_health_reason: &'static str,
    last_failure: Option<String>,
    restart_count: Option<u32>,
    backoff_ms: Option<u64>,
}

impl PluginHealth {
    fn from_config(enabled: bool) -> Self {
        Self::from_metadata(
            if enabled {
                PluginState::Unknown
            } else {
                PluginState::DisabledByConfig
            },
            None,
            None,
            None,
        )
    }

    fn from_metadata(
        state: PluginState,
        last_failure: Option<&str>,
        restart_count: Option<u32>,
        backoff_ms: Option<u64>,
    ) -> Self {
        Self {
            state,
            live_health: "unavailable",
            live_health_reason: LIVE_HEALTH_UNAVAILABLE,
            last_failure: last_failure.map(safe_failure_text),
            restart_count,
            backoff_ms,
        }
    }
}

/// Redact secret-shaped diagnostics, then reuse the canonical bounded display
/// projection. The latter escapes all terminal controls and caps the result.
fn safe_failure_text(text: &str) -> String {
    let redacted = thegn_core::log_redact::redact_text_line(text);
    thegn_core::identity::display_label(redacted.as_bytes()).to_string()
}

/// Make untrusted manifest or problem text safe for a terminal line: redact
/// secret-shaped values and neutralize controls and bidi/invisible format
/// characters while keeping ordinary text unchanged.
fn safe_output_text(text: &str) -> String {
    let redacted = thegn_core::log_redact::redact_text_line(text);
    thegn_core::terminal_text::display_text(&redacted).into_owned()
}

#[derive(Debug, Serialize)]
struct PluginListRow {
    id: String,
    name: String,
    version: String,
    mode: thegn_core::plugin_api::PluginMode,
    enabled: bool,
    source: Option<String>,
    trust: &'static str,
    containment: &'static str,
    gated_by: Vec<String>,
    status: String,
    source_digest: String,
    #[serde(flatten)]
    health: PluginHealth,
}

fn negotiation_status(decision: &PluginDecision) -> String {
    match decision {
        PluginDecision::Admitted(n) if n.unsupported_contributions.is_empty() => "ok".to_string(),
        PluginDecision::Admitted(n) => format!(
            "partial ({} unsupported contribution(s))",
            n.unsupported_contributions.len()
        ),
        PluginDecision::Invalid(problems) => problems.first().map_or_else(
            || "refused: invalid plugin specification".to_string(),
            |problem| format!("refused: {}", problem.problem),
        ),
        PluginDecision::RefusedUntrusted(problem) => problem.problem.clone(),
        PluginDecision::Disabled => "disabled (not negotiated)".to_string(),
    }
}

fn list_text_line(row: &PluginListRow, source: &str) -> String {
    let gated_by = row
        .gated_by
        .iter()
        .map(|gate| safe_output_text(gate))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{:<20} {:<10} {:<18} {:<22} {:<30} gated by [{}] {} | {}",
        safe_output_text(&row.id),
        format!("{:?}", row.mode).to_lowercase(),
        row.health.state.as_str(),
        row.trust,
        safe_output_text(&row.status),
        gated_by,
        safe_output_text(source),
        human_health(&row.health),
    )
}

fn list_row(admitted: &AdmittedPlugin) -> PluginListRow {
    let plugin = &admitted.plugin;
    let trust = trust_token(admitted);
    let status = negotiation_status(&admitted.decision);
    let status = if plugin.trusted_native_ignored {
        format!("{status}; trusted_native in plugin.toml ignored")
    } else {
        status
    };
    PluginListRow {
        id: plugin.spec.manifest.id.as_str().to_string(),
        name: plugin.spec.manifest.name.clone(),
        version: plugin.spec.manifest.version.clone(),
        mode: plugin.spec.mode,
        enabled: plugin.spec.enabled,
        source: plugin.dir.as_ref().map(|dir| dir.display().to_string()),
        trust,
        containment: thegn_svc::plugin::loader::containment(admitted),
        gated_by: plugin.spec.gated_by(),
        status,
        source_digest: admitted.source_digest.clone(),
        health: PluginHealth::from_config(plugin.spec.enabled),
    }
}

fn human_health(health: &PluginHealth) -> String {
    let failure = health.last_failure.as_deref().unwrap_or("unavailable");
    let restart_count = health
        .restart_count
        .map_or_else(|| "unavailable".to_string(), |count| count.to_string());
    let backoff_ms = health
        .backoff_ms
        .map_or_else(|| "unavailable".to_string(), |millis| millis.to_string());
    format!(
        "state={} live health unavailable: {}; last-failure={} restart-count={} backoff-ms={}",
        health.state.as_str(),
        health.live_health_reason,
        failure,
        restart_count,
        backoff_ms
    )
}

#[derive(Subcommand, Clone)]
pub enum Action {
    /// List discovered plugins with mode, enabled state and negotiation status.
    List {
        /// Emit machine-readable JSON instead of the text table.
        #[arg(long)]
        json: bool,
    },
    /// Validate every enabled plugin; exits non-zero on any problem.
    Check,
    /// Show the running UI's per-plugin dispatcher, queue and provider-bridge
    /// counters (read through the daemon control route).
    Status {
        /// Emit machine-readable JSON instead of the text table.
        #[arg(long)]
        json: bool,
    },
    /// Preview a fixture or trace without starting a plugin, or start `--plugin-dir` with no host grants.
    Preview(preview::Options),
}

/// The directory plugin directories live under (`plugin.toml` per subdir):
/// the config file's own directory.
fn config_dir(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_default()
}

fn inspection_lines(admitted: &AdmittedPlugin) -> Vec<String> {
    let plugin = &admitted.plugin;
    let id = safe_output_text(plugin.spec.manifest.id.as_str());
    let gated_by = plugin
        .spec
        .gated_by()
        .into_iter()
        .map(|gate| safe_output_text(&gate))
        .collect::<Vec<_>>()
        .join(", ");
    let verdict = trust_token(admitted);
    let mut native_line = format!(
        "  native: trusted_native={}; gated by [{}]; {verdict}",
        plugin.spec.trusted_native, gated_by
    );
    if plugin.trusted_native_ignored {
        native_line.push_str("; trusted_native in plugin.toml ignored");
    }
    let (negotiated, refusal_line) = match &admitted.decision {
        PluginDecision::Disabled => {
            return vec![
                format!("plugin {id}: disabled (not negotiated)"),
                native_line,
                containment_line(admitted),
            ];
        }
        PluginDecision::RefusedUntrusted(problem) => {
            let problem_text = safe_output_text(&problem.problem);
            match thegn_svc::plugin::loader::negotiate(&plugin.spec) {
                Ok(negotiated) => (negotiated, Some(problem_text)),
                Err(_) => {
                    return vec![
                        format!("plugin {id}: {problem_text}"),
                        native_line,
                        containment_line(admitted),
                    ];
                }
            }
        }
        PluginDecision::Invalid(problems) => {
            let mut lines = problems
                .iter()
                .map(|problem| {
                    format!(
                        "plugin {id}: refused: {}",
                        safe_output_text(&problem.problem)
                    )
                })
                .collect::<Vec<_>>();
            lines.push(native_line);
            lines.push(containment_line(admitted));
            return lines;
        }
        PluginDecision::Admitted(negotiated) => (negotiated.clone(), None),
    };
    let mut granted = negotiated
        .granted
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    let mut missing = negotiated
        .denied
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    granted.sort();
    missing.sort();
    let scopes = plugin.spec.scope_set().to_csv();
    let mut lines = vec![format!(
        "plugin {id}: api {} negotiated with host {}; host-call scopes [{}]",
        negotiated.api,
        thegn_core::plugin_api::API_VERSION,
        scopes
    )];
    lines.push(native_line);
    lines.push(containment_line(admitted));
    lines.push(format!(
        "  capabilities: granted [{}]; missing [{}]",
        granted.join(","),
        missing.join(",")
    ));
    for contribution in &negotiated.accepted_contributions {
        lines.push(format!(
            "  contribution {}: accepted {}",
            safe_output_text(contribution.id.as_str()),
            contribution.extension_point.wire_name()
        ));
    }
    for rejected in &negotiated.rejected_contributions {
        lines.push(format!(
            "  contribution {}: rejected {}",
            safe_output_text(rejected.contribution.id.as_str()),
            safe_output_text(&rejected.reason)
        ));
    }
    if let Some(refusal) = refusal_line {
        lines.insert(0, format!("plugin {id}: {refusal}"));
    }
    lines
}

pub fn run(cfg: &Config, action: Action, config_path: &Path) -> Result<()> {
    let dir = config_dir(config_path);
    match action {
        Action::Preview(options) => preview::run(options),
        Action::List { json } => {
            let admitted = thegn_svc::plugin::loader::admit(cfg, &dir);
            if json {
                let rows: Vec<PluginListRow> = admitted.plugins.iter().map(list_row).collect();
                super::emit_json(&rows)?;
                return Ok(());
            }
            if admitted.plugins.is_empty() {
                let source = safe_output_text(&dir.display().to_string());
                outln!(
                    "no plugins configured (add [[plugins]] or {source}/plugins/<dir>/plugin.toml)"
                );
                for problem in &admitted.set_problems {
                    outln!(
                        "set: {}: {}",
                        safe_output_text(&problem.plugin),
                        safe_output_text(&problem.problem)
                    );
                }
                return Ok(());
            }
            for p in &admitted.plugins {
                let row = list_row(p);
                let source = p
                    .plugin
                    .dir
                    .as_ref()
                    .map(|d| d.display().to_string())
                    .unwrap_or_else(|| "[[plugins]]".into());
                outln!("{}", list_text_line(&row, &source));
            }
            outln!("{}", list_containment_note());
            for problem in &admitted.set_problems {
                outln!(
                    "set: {}: {}",
                    safe_output_text(&problem.plugin),
                    safe_output_text(&problem.problem)
                );
            }
            Ok(())
        }
        Action::Check => {
            let admitted = thegn_svc::plugin::loader::admit(cfg, &dir);
            for plugin in &admitted.plugins {
                for line in inspection_lines(plugin) {
                    outln!("{line}");
                }
            }
            let problems = admitted.problems();
            if problems.is_empty() {
                outln!(
                    "plugins: ok ({} discovered, set {})",
                    admitted.plugins.len(),
                    &admitted.digest[..12]
                );
                return Ok(());
            }
            for p in &problems {
                outln!(
                    "{}: {}",
                    safe_output_text(&p.plugin),
                    safe_output_text(&p.problem)
                );
            }
            anyhow::bail!("{} plugin problem(s)", problems.len());
        }
        Action::Status { json } => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            rt.block_on(async {
                let client = match super::session::connect(cfg).await {
                    Ok(client) => client,
                    Err(_) => {
                        outln!(concat!(
                            "no thegn daemon is running; plugin counters are published only ",
                            "while the UI runs with the daemon enabled"
                        ));
                        return Ok(());
                    }
                };
                let reply = client.plugins_status().await?;
                if json {
                    super::emit_json(&reply)?;
                } else {
                    for line in status_lines(&reply) {
                        outln!("{line}");
                    }
                }
                Ok(())
            })
        }
    }
}

fn status_lines(reply: &thegn_svc::control::PluginsStatusReply) -> Vec<String> {
    if !reply.published {
        return vec![
            "no plugin status published yet (is the thegn UI running with [daemon] enabled?)"
                .into(),
        ];
    }
    let mut lines = vec![
        "plugin  busy  refused  timeout  lost  drops  skipped  deferred  bridge(timeout/cancel/late/malformed/closed)"
            .into(),
    ];
    for row in &reply.rows {
        lines.push(format!(
            "{}  {}  {}  {}  {}  {}  {}  {}  {}/{}/{}/{}/{}",
            safe_output_text(&row.plugin),
            row.in_flight,
            row.rejected,
            row.timed_out,
            row.lost,
            row.queue_drops,
            row.sched_skipped,
            row.sched_overloaded,
            row.bridge.timed_out,
            row.bridge.cancelled,
            row.bridge.late_replies,
            row.bridge.malformed,
            row.bridge.closed_wakeups,
        ));
    }
    lines.push(format!(
        "live: {} (pid {})",
        if reply.live { "yes" } else { "no" },
        reply.pid.unwrap_or_default()
    ));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::plugin_api::{
        API_VERSION, ApiVersion, CadenceHint, Contribution, ContributionId, ExtensionPoint,
        PluginId, PluginManifest, PluginMode, PluginSpec,
    };
    use thegn_svc::plugin::sandbox::Backend;

    #[test]
    fn status_lines_render_header_rows_and_liveness() {
        let reply = thegn_svc::control::PluginsStatusReply {
            published: true,
            live: false,
            pid: Some(42),
            published_at_ms: Some(123),
            rows: vec![thegn_core::plugin_status::PluginStatusRow {
                plugin: "sample".into(),
                in_flight: 1,
                rejected: 2,
                timed_out: 3,
                lost: 4,
                queue_drops: 5,
                bridge: thegn_core::plugin_status::BridgeCounts {
                    timed_out: 6,
                    cancelled: 7,
                    late_replies: 8,
                    malformed: 9,
                    closed_wakeups: 10,
                    ..Default::default()
                },
                sched_skipped: 11,
                sched_overloaded: 12,
                ..Default::default()
            }],
        };
        let lines = status_lines(&reply);
        assert_eq!(
            lines[0],
            "plugin  busy  refused  timeout  lost  drops  skipped  deferred  bridge(timeout/cancel/late/malformed/closed)"
        );
        assert_eq!(lines[1], "sample  1  2  3  4  5  11  12  6/7/8/9/10");
        assert_eq!(lines[2], "live: no (pid 42)");
    }

    #[test]
    fn status_lines_for_an_unpublished_reply_say_so() {
        assert_eq!(
            status_lines(&thegn_svc::control::PluginsStatusReply::default()),
            vec![
                "no plugin status published yet (is the thegn UI running with [daemon] enabled?)"
                    .to_owned()
            ]
        );
    }

    #[test]
    fn status_json_flag_parses() {
        use clap::Parser as _;
        let cli = crate::Cli::try_parse_from(["thegn", "plugin", "status", "--json"])
            .expect("plugin status json arguments parse");
        assert!(matches!(
            cli.command,
            Some(crate::Command::Plugin {
                action: Action::Status { json: true }
            })
        ));
    }

    #[test]
    fn config_dir_is_the_config_files_parent() {
        assert_eq!(
            config_dir(&PathBuf::from("/home/u/.config/thegn/config.toml")),
            PathBuf::from("/home/u/.config/thegn")
        );
    }

    fn inspected_plugin(point: ExtensionPoint, capabilities: &[&str]) -> LoadedPlugin {
        LoadedPlugin {
            spec: PluginSpec {
                manifest: PluginManifest {
                    id: PluginId::new("inspect"),
                    name: "Inspect".into(),
                    version: "1.0.0".into(),
                    api: API_VERSION,
                    capabilities: capabilities
                        .iter()
                        .map(|cap| thegn_core::plugin_api::Capability::parse(cap).unwrap())
                        .collect(),
                    contributions: vec![Contribution {
                        id: ContributionId::new("inspect.row"),
                        extension_point: point,
                        label: "Inspect".into(),
                        surface: None,
                        cadence: CadenceHint::OnDemand,
                        metadata: Default::default(),
                        caps: serde_json::Value::Null,
                        chord: None,
                    }],
                },
                command: vec!["true".into()],
                cwd: String::new(),
                env: Default::default(),
                timeout_secs: 5,
                scopes: vec![thegn_core::control::Scope::Exec],
                mode: PluginMode::Resident,
                enabled: true,
                background: false,
                trusted_native: false,
            },
            dir: None,
            trusted_native_ignored: false,
        }
    }

    /// Admit against a missing sandbox backend, so these rows read the same
    /// on every host.
    fn admitted_plugin(plugin: LoadedPlugin) -> AdmittedPlugin {
        admitted_plugin_with(
            plugin,
            &Backend::Missing("test: no plugin sandbox backend".into()),
        )
    }

    fn admitted_plugin_with(plugin: LoadedPlugin, backend: &Backend) -> AdmittedPlugin {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config {
            plugins: vec![plugin.spec.clone()],
            ..Default::default()
        };
        let mut admitted = thegn_svc::plugin::loader::admit_with_backend(&cfg, tmp.path(), backend);
        let mut admitted_plugin = admitted.plugins.remove(0);
        admitted_plugin.plugin = plugin;
        admitted_plugin.source_digest = "test-source-digest".into();
        admitted_plugin
    }

    #[test]
    fn check_inspection_reports_api_scopes_grants_and_acceptance() {
        let plugin = inspected_plugin(ExtensionPoint::PaletteAction, &["surface:palette"]);
        let text = inspection_lines(&admitted_plugin(plugin)).join("\n");
        assert!(
            text.contains(&format!(
                "api {API_VERSION} negotiated with host {API_VERSION}"
            )),
            "{text}"
        );
        assert!(text.contains("host-call scopes [exec]"), "{text}");
        assert!(text.contains("granted [surface:palette]"), "{text}");
        assert!(text.contains("accepted PaletteAction"), "{text}");
    }

    #[test]
    fn check_inspection_reports_stable_reserved_reason() {
        let plugin = inspected_plugin(ExtensionPoint::PanelSection, &["surface:panel"]);
        let text = inspection_lines(&admitted_plugin(plugin)).join("\n");
        assert!(
            text.contains(
                "rejected: unsupported extension point PanelSection: reserved by THE-108"
            ),
            "{text}"
        );
    }

    #[test]
    fn list_row_labels_trust_states_and_json_fields() {
        let mut trusted = inspected_plugin(
            ExtensionPoint::PaletteAction,
            &["surface:palette", "network:203.0.113.2"],
        );
        trusted.spec.scopes.clear();
        trusted.spec.trusted_native = true;
        let mut refused = inspected_plugin(
            ExtensionPoint::PaletteAction,
            &["surface:palette", "network:203.0.113.2"],
        );
        refused.spec.scopes.clear();
        let mut surface_only =
            inspected_plugin(ExtensionPoint::PaletteAction, &["surface:palette"]);
        surface_only.spec.scopes.clear();

        let rows = [
            list_row(&admitted_plugin(trusted)),
            list_row(&admitted_plugin(refused)),
            list_row(&admitted_plugin(surface_only)),
        ];
        assert_eq!(rows[0].trust, "trusted-native");
        assert_eq!(rows[1].trust, "refused-untrusted");
        assert!(rows[1].status.contains("network:203.0.113.2"));
        assert_eq!(rows[2].trust, "refused-untrusted");
        assert!(rows[2].status.contains("surface:palette"));
        let json = serde_json::to_value(&rows[1]).unwrap();
        assert_eq!(json["trust"], "refused-untrusted");
        assert_eq!(json["gated_by"], serde_json::json!(["network:203.0.113.2"]));
    }

    #[test]
    fn refused_directory_list_status_explains_how_to_grant_trust() {
        let mut plugin = inspected_plugin(
            ExtensionPoint::PaletteAction,
            &["surface:palette", "network:203.0.113.2"],
        );
        plugin.spec.scopes.clear();
        plugin.dir = Some(std::path::PathBuf::from("/tmp/plugins/untrusted"));

        // Admission rebuilds the plugin from config (no directory), so derive
        // the refusal for the directory-sourced plugin explicitly.
        let missing = Backend::Missing("test: no plugin sandbox backend".into());
        let mut admitted = admitted_plugin_with(plugin, &missing);
        let problem =
            thegn_svc::plugin::loader::native_trust_refusal_with(&admitted.plugin, &missing)
                .expect("an untrusted directory plugin is refused without a sandbox");
        admitted.decision = PluginDecision::RefusedUntrusted(problem);
        let row = list_row(&admitted);

        assert!(
            row.status
                .contains("move this plugin directory out of plugins/")
        );
        assert!(row.status.contains("absolute command and cwd paths"));
        assert!(row.status.contains("trusted_native = true"));
    }

    #[test]
    fn state_vocabulary_has_one_stable_name_in_human_and_json_forms() {
        for state in PluginState::ALL {
            let health = PluginHealth::from_metadata(state, None, None, None);
            let human = human_health(&health);
            let json = serde_json::to_value(&health).unwrap();
            assert!(
                human.contains(&format!("state={}", state.as_str())),
                "{human}"
            );
            assert_eq!(json["state"], state.as_str());
        }
    }

    #[test]
    fn offline_list_never_claims_enabled_plugin_is_healthy() {
        let plugin = inspected_plugin(ExtensionPoint::PaletteAction, &["surface:palette"]);
        let row = list_row(&admitted_plugin(plugin));
        assert_eq!(row.health.state, PluginState::Unknown);
        assert_eq!(row.health.live_health, "unavailable");
        assert_eq!(row.health.live_health_reason, LIVE_HEALTH_UNAVAILABLE);
        let human = human_health(&row.health);
        assert!(human.contains("state=unknown"));
        assert!(human.contains("live health unavailable: no attached compositor"));
        let json = serde_json::to_value(row).unwrap();
        assert_eq!(json["state"], "unknown");
        assert_eq!(json["live_health"], "unavailable");
        assert!(json["last_failure"].is_null());
        assert!(json["restart_count"].is_null());
        assert!(json["backoff_ms"].is_null());
        assert_ne!(json["state"], "healthy");
    }

    #[test]
    fn json_list_row_keeps_config_and_health_fields_in_one_stable_projection() {
        let mut plugin = inspected_plugin(ExtensionPoint::PaletteAction, &["surface:palette"]);
        plugin.spec.trusted_native = true;
        let json = serde_json::to_value(list_row(&admitted_plugin(plugin))).unwrap();
        assert_eq!(json["id"], "inspect");
        assert_eq!(json["name"], "Inspect");
        assert_eq!(json["version"], "1.0.0");
        assert_eq!(json["mode"], "resident");
        assert_eq!(json["enabled"], true);
        assert_eq!(json["status"], "ok");
        assert_eq!(json["state"], "unknown");
        assert_eq!(json["live_health"], "unavailable");
        assert_eq!(json["live_health_reason"], LIVE_HEALTH_UNAVAILABLE);
        assert_eq!(json["source_digest"], "test-source-digest");
    }

    #[test]
    fn config_disabled_state_is_distinct_and_exit_semantics_stay_inspection_only() {
        let health = PluginHealth::from_config(false);
        assert_eq!(health.state, PluginState::DisabledByConfig);
        assert_eq!(health.state.as_str(), "disabled-by-config");
        assert!(human_health(&health).contains("state=disabled-by-config"));
        assert_eq!(
            serde_json::to_value(&health).unwrap()["state"],
            "disabled-by-config"
        );
    }

    #[test]
    fn failure_metadata_is_redacted_bounded_and_control_free() {
        let hostile = "failure --token secret\u{1b}[31m\n".repeat(100);
        let health = PluginHealth::from_metadata(
            PluginState::Degraded,
            Some(&hostile),
            Some(2),
            Some(5_000),
        );
        let failure = health.last_failure.as_deref().unwrap();
        assert!(failure.len() <= thegn_core::identity::MAX_DISPLAY_LABEL_BYTES);
        assert!(!failure.chars().any(char::is_control));
        assert!(failure.contains(thegn_core::log_redact::REDACTED));
        assert_eq!(health.restart_count, Some(2));
        assert_eq!(health.backoff_ms, Some(5_000));
    }

    #[test]
    fn list_check_and_status_output_neutralize_controls_in_manifest_text() {
        let mut plugin = inspected_plugin(ExtensionPoint::PaletteAction, &["surface:palette"]);
        plugin.spec.manifest.id = PluginId::new("evil\u{1b}[2J\u{202e}id --token supersecret");
        let admitted = admitted_plugin(plugin);

        let row = list_row(&admitted);
        let line = list_text_line(&row, "[[plugins]]");
        let sensitive = |text: &str| {
            text.chars()
                .any(thegn_core::terminal_text::is_terminal_sensitive)
        };
        assert!(!sensitive(&line), "{line:?}");
        assert!(line.contains(thegn_core::log_redact::REDACTED), "{line:?}");
        assert!(!line.contains("supersecret"), "{line:?}");

        let lines = inspection_lines(&admitted);
        assert!(lines.iter().all(|line| !sensitive(line)), "{lines:?}");
        assert!(
            lines.iter().all(|line| !line.contains("supersecret")),
            "{lines:?}"
        );

        let reply = thegn_svc::control::PluginsStatusReply {
            published: true,
            live: true,
            pid: Some(7),
            published_at_ms: Some(1),
            rows: vec![thegn_core::plugin_status::PluginStatusRow {
                plugin: "bad\u{1b}[31m\u{202e}".into(),
                ..Default::default()
            }],
        };
        let lines = status_lines(&reply);
        assert!(lines[1..].iter().all(|line| !sensitive(line)));
    }

    #[test]
    fn sensitive_looking_plugin_ids_keep_diagnostic_wording() {
        let mut plugin = inspected_plugin(ExtensionPoint::PaletteAction, &["surface:palette"]);
        plugin.spec.manifest.id = PluginId::new("cookie");
        plugin.spec.enabled = false;
        let admitted = admitted_plugin(plugin);
        let lines = inspection_lines(&admitted);
        assert!(
            lines
                .iter()
                .any(|line| line == "plugin cookie: disabled (not negotiated)"),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .all(|line| !line.contains(thegn_core::log_redact::REDACTED)),
            "{lines:?}"
        );

        let reply = thegn_svc::control::PluginsStatusReply {
            published: true,
            live: true,
            pid: Some(7),
            published_at_ms: Some(1),
            rows: vec![thegn_core::plugin_status::PluginStatusRow {
                plugin: "cookie".into(),
                ..Default::default()
            }],
        };
        let lines = status_lines(&reply);
        assert!(lines[1].starts_with("cookie  0"), "{lines:?}");
        assert!(
            !lines[1].contains(thegn_core::log_redact::REDACTED),
            "{lines:?}"
        );
    }

    #[test]
    fn list_and_check_agree_on_a_negotiate_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let mut plugin = inspected_plugin(ExtensionPoint::PaletteAction, &["surface:palette"]);
        plugin.spec.manifest.api = ApiVersion::new(9, 0, 0);
        plugin.spec.scopes.clear();
        let cfg = Config {
            plugins: vec![plugin.spec],
            ..Default::default()
        };

        let admitted = thegn_svc::plugin::loader::admit(&cfg, tmp.path());
        let listed = list_row(&admitted.plugins[0]).status;
        let checked = admitted.problems();

        assert!(listed.starts_with("refused: incompatible api"), "{listed}");
        assert!(
            checked.iter().any(|problem| {
                problem.plugin == "inspect" && listed == format!("refused: {}", problem.problem)
            }),
            "{checked:?}"
        );
        assert!(
            inspection_lines(&admitted.plugins[0])
                .iter()
                .any(|line| line == &format!("plugin inspect: {listed}"))
        );
    }

    #[test]
    fn sandboxed_plugin_lists_with_platform_containment() {
        let mut plugin = inspected_plugin(ExtensionPoint::PaletteAction, &["surface:palette"]);
        plugin.spec.scopes.clear();
        let (backend, containment) = if cfg!(target_os = "macos") {
            (
                Backend::SandboxExec(PathBuf::from("/usr/bin/sandbox-exec")),
                "sandbox-exec",
            )
        } else {
            (Backend::Bwrap(PathBuf::from("/usr/bin/bwrap")), "bwrap")
        };
        let admitted = admitted_plugin_with(plugin, &backend);
        let row = list_row(&admitted);
        assert_eq!(row.trust, "sandboxed");
        assert_eq!(
            serde_json::to_value(&row).unwrap()["containment"],
            containment
        );
        assert!(
            inspection_lines(&admitted)
                .iter()
                .any(|line| line.starts_with(&format!("  containment: {containment}")))
        );
    }

    #[test]
    fn containment_json_list_row_reports_none() {
        let row = list_row(&admitted_plugin(inspected_plugin(
            ExtensionPoint::PaletteAction,
            &["surface:palette"],
        )));
        assert_eq!(serde_json::to_value(row).unwrap()["containment"], "none");
    }

    #[test]
    fn containment_check_lines_state_protocol_permissions_once_per_plugin() {
        let admitted = admitted_plugin(inspected_plugin(
            ExtensionPoint::PaletteAction,
            &["surface:palette"],
        ));

        let mut disabled_spec =
            inspected_plugin(ExtensionPoint::PaletteAction, &["surface:palette"]);
        disabled_spec.spec.enabled = false;
        let disabled = admitted_plugin(disabled_spec);
        assert!(matches!(&disabled.decision, PluginDecision::Disabled));

        let mut refused_spec = inspected_plugin(
            ExtensionPoint::PaletteAction,
            &["surface:palette", "network:203.0.113.2"],
        );
        refused_spec.spec.scopes.clear();
        let refused = admitted_plugin(refused_spec);

        let mut invalid_spec =
            inspected_plugin(ExtensionPoint::PaletteAction, &["surface:palette"]);
        invalid_spec.spec.manifest.api = ApiVersion::new(9, 0, 0);
        let invalid = admitted_plugin(invalid_spec);

        for plugin in [&admitted, &disabled, &refused, &invalid] {
            let lines = inspection_lines(plugin);
            let containment_lines = lines
                .iter()
                .filter(|line| line.starts_with("  containment: none"))
                .collect::<Vec<_>>();
            assert_eq!(containment_lines.len(), 1, "{lines:?}");
            assert!(containment_lines[0].contains("protocol permissions"));
        }
    }

    #[test]
    fn containment_note_text_names_the_user_authority() {
        assert!(CONTAINMENT_NOTE.contains("not containment"));
        assert!(CONTAINMENT_NOTE.contains("as your user"));
        assert_eq!(list_containment_note(), format!("note: {CONTAINMENT_NOTE}"));
    }
}
