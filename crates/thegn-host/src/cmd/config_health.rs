//! Host-side configuration health collection.
//!
//! The core crate owns parsing and schema validation.  This module owns the
//! synchronous filesystem and git-path work needed by the CLI and doctor so
//! those edges can report which file owns each finding.

use std::path::{Path, PathBuf};

use crate::config_capture::ConfigSourceReader;
use thegn_core::config_repo::RepoOverlayDiscovery;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layer {
    Main,
    Profile,
    Repo,
}

#[derive(Debug, Clone)]
pub(crate) struct Finding {
    pub(crate) path: PathBuf,
    pub(crate) message: String,
    pub(crate) warning: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct ConfigHealth {
    pub(crate) main_path: PathBuf,
    pub(crate) profile_path: Option<PathBuf>,
    pub(crate) repo_path: Option<PathBuf>,
    pub(crate) main_present: bool,
    pub(crate) findings: Vec<Finding>,
    pub(crate) main_problems: usize,
    pub(crate) profile_problems: usize,
    pub(crate) repo_problems: usize,
    pub(crate) warnings: usize,
}

impl ConfigHealth {
    pub(crate) fn problems(&self) -> usize {
        self.main_problems + self.profile_problems + self.repo_problems
    }

    pub(crate) fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "main_path": self.main_path,
            "profile_path": self.profile_path,
            "repo_path": self.repo_path,
            "problem_count": self.problems(),
            "warning_count": self.warnings,
            "validate_command": "thegn config validate",
            "layers": {
                "main": {
                    "path": self.main_path,
                    "problems": self.main_problems,
                },
                "profile": self.profile_path.as_ref().map(|path| serde_json::json!({
                    "path": path,
                    "problems": self.profile_problems,
                })),
                "repo": self.repo_path.as_ref().map(|path| serde_json::json!({
                    "path": path,
                    "problems": self.repo_problems,
                })),
            },
        })
    }

    pub(crate) fn findings(&self) -> impl Iterator<Item = &Finding> {
        self.findings.iter()
    }
}

/// Collect the selected main TOML, active external profile TOML, and selected
/// repo overlay.  Missing optional files are intentionally silent.
pub(crate) fn collect(main_path: &Path, repo_context: Option<&Path>) -> ConfigHealth {
    let mut health = ConfigHealth {
        main_path: main_path.to_path_buf(),
        profile_path: None,
        repo_path: None,
        main_present: false,
        findings: Vec::new(),
        main_problems: 0,
        profile_problems: 0,
        repo_problems: 0,
        warnings: 0,
    };

    validate_toml_file(&mut health, Layer::Main, main_path);

    if let Some(profile_path) = active_profile_path().filter(|path| path.exists()) {
        health.profile_path = Some(profile_path.clone());
        validate_toml_file(&mut health, Layer::Profile, &profile_path);
    }

    // The same capture + admission a configured verb runs (file, selected
    // profile overlay, environment, bounds, semantic and clamp checks — not
    // the state DB). The file validators above already explain their own
    // findings; this names what they cannot see, e.g. an invalid environment
    // variable or an admission-only bound, so `config validate` never says
    // "ok" for a config that startup refuses.
    let explicit = (main_path != thegn_core::config::Config::path()).then_some(main_path);
    let overrides = crate::config_source::overrides();
    match crate::config_startup::check_sources(explicit, &overrides) {
        Ok((warnings, effective_config)) => {
            for warning in warnings {
                add_warning(&mut health, main_path, warning);
            }
            for warning in crate::agent_run::headless_settings_warnings(&effective_config) {
                add_warning(&mut health, main_path, warning);
            }
            // THE-4024: the soft warnings startup prints once per file change
            // (and the TUI toasts once) stay listed here until fixed.
            for (table, warning) in soft_post_load_warnings(&effective_config, repo_context) {
                let source = warning_source(&health, main_path, table);
                add_warning(&mut health, &source, warning);
            }
            // THE-4670: a mosh + jump_host pair split across layers.
            let bodies: Vec<String> = std::iter::once(main_path)
                .chain(health.profile_path.as_deref())
                .filter_map(read_layer)
                .collect();
            for (table, warning) in thegn_core::config_validate::layered_jump_host_mosh_warnings(
                &effective_config,
                &bodies,
            ) {
                let source = warning_source(&health, main_path, table);
                add_warning(&mut health, &source, warning);
            }
        }
        Err(detail) if health.problems() == 0 => add_problem(
            &mut health,
            Layer::Main,
            main_path,
            format!("startup would refuse this configuration: {detail}"),
        ),
        Err(_) => {}
    }

    let repo_context = repo_context
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok());
    if let Some(repo_root) = repo_context.and_then(|path| thegn_core::repo::main_worktree(&path)) {
        let discovery = thegn_core::config_repo::discover_repo_overlay(&repo_root);
        collect_repo(&mut health, &discovery);
    }

    health
}

/// The post-load warnings startup emits outside `Config::load` (presets,
/// pipeline edges) and the trusted `[project.*]` overlay refusal for the
/// repositories startup has refused. CLI verbs no longer print the first two
/// on every invocation, so validation is where they stay visible until fixed
/// (THE-4024). Each item is `(table, warning)`: the top-level config table
/// that raised it, so the caller can name the file that supplies it.
///
/// Refused overlays are discovered for the repository at `repo_context` (or
/// the current directory) and for every checkout the queues recorded in the
/// inbox, so they are found from outside the affected checkout too.
fn soft_post_load_warnings(
    cfg: &thegn_core::config::Config,
    repo_context: Option<&Path>,
) -> Vec<(&'static str, String)> {
    let mut out: Vec<(&'static str, String)> = thegn_core::config_presets::preset_warnings(cfg)
        .into_iter()
        .map(|warning| ("presets", warning))
        .collect();
    out.extend(
        thegn_core::config_pipeline::pipeline_warnings(cfg)
            .into_iter()
            .map(|warning| ("pipeline", warning)),
    );
    let mut roots: Vec<PathBuf> = repo_context
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
        .and_then(|path| thegn_core::repo::main_worktree(&path))
        .into_iter()
        .collect();
    // Only `[project.*]` bindings can be refused, so a config without any
    // never needs the database lookup.
    if !cfg.workspace.is_empty() {
        for root in recorded_overlay_roots() {
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
    }
    for root in roots {
        if let Some(refusal) = cfg.workspace_overlay_refusal(&root) {
            out.push((
                "project",
                crate::handlers::merge_queue::config_notice_text(&format!(
                    "{}: {refusal}",
                    root.display()
                )),
            ));
        }
    }
    out
}

/// Checkouts whose refused overlay the queues filed in the inbox. They are
/// candidates only: the caller re-evaluates each against the live config.
fn recorded_overlay_roots() -> Vec<PathBuf> {
    use thegn_core::store::NotificationStore as _;
    let Ok(db) = thegn_core::db::Db::open() else {
        return Vec::new();
    };
    let Ok(rows) = db.get_unread_notifications() else {
        return Vec::new();
    };
    rows.into_iter()
        .filter_map(|row| {
            row.source_ref
                .strip_prefix("config-overlay:")
                .map(PathBuf::from)
        })
        .collect()
}

/// The file that supplies `table` for a soft warning: the active profile when
/// it defines the table, otherwise the main config.
fn warning_source(health: &ConfigHealth, main_path: &Path, table: &str) -> PathBuf {
    let Some(profile) = &health.profile_path else {
        return main_path.to_path_buf();
    };
    let defines = read_layer(profile)
        .and_then(|body| toml::from_str::<toml::Value>(&body).ok())
        .is_some_and(|value| value.get(table).is_some());
    if defines {
        profile.clone()
    } else {
        main_path.to_path_buf()
    }
}

/// One config file's text, when it is present and readable.
fn read_layer(path: &Path) -> Option<String> {
    crate::platform::config_file_capture::startup_reader()
        .read_bounded(path, thegn_core::config_budget::MAX_SOURCE_BYTES)
        .ok()
        .flatten()
        .and_then(|bytes| String::from_utf8(bytes).ok())
}

fn validate_toml_file(health: &mut ConfigHealth, layer: Layer, path: &Path) {
    // The trusted layers report what admission does: an unknown key outside
    // the security-relevant tables is ignorable. The repo overlay is not a
    // trusted layer and keeps refusing every unknown key.
    let policy = match layer {
        Layer::Main | Layer::Profile => {
            thegn_core::config_validate::UnknownKeys::RejectSecurityRelevant
        }
        Layer::Repo => thegn_core::config_validate::UnknownKeys::Reject,
    };
    let body = match crate::platform::config_file_capture::startup_reader()
        .read_bounded(path, thegn_core::config_budget::MAX_SOURCE_BYTES)
    {
        Ok(Some(bytes)) => match String::from_utf8(bytes) {
            Ok(body) => {
                if layer == Layer::Main {
                    health.main_present = true;
                }
                body
            }
            Err(_) => {
                if layer == Layer::Main {
                    health.main_present = true;
                }
                add_problem(
                    health,
                    layer,
                    path,
                    "configuration source is not valid UTF-8".into(),
                );
                return;
            }
        },
        Ok(None) => return,
        Err(error) => {
            if layer == Layer::Main {
                health.main_present = true;
            }
            add_problem(
                health,
                layer,
                path,
                format!("cannot read configuration: {error}"),
            );
            return;
        }
    };

    for diagnostic in thegn_core::config_validate::validate_diagnostics_with_policy(&body, policy) {
        match diagnostic.severity {
            thegn_core::config_validate::ValidationSeverity::Warning => {
                add_warning(health, path, diagnostic.message);
            }
            thegn_core::config_validate::ValidationSeverity::Error => {
                add_problem(health, layer, path, diagnostic.message);
            }
        }
    }

    // Retired sections are tolerated by the loader, which says so once per
    // process; validation lists them for every file that still carries one.
    for warning in thegn_core::config_validate::retired_section_warnings(&body) {
        add_warning(health, path, warning);
    }

    // Plaintext secrets remain advisory: validation reports them without
    // making an otherwise parseable layer fail.
    if let Ok(cfg) = thegn_core::config_compat::normalize(&body).and_then(|normalized| {
        toml::from_str::<thegn_core::config::Config>(&normalized.body).map_err(|e| e.to_string())
    }) {
        for literal in thegn_core::secret_scan::literal_refs(&cfg) {
            add_warning(
                health,
                path,
                format!(
                    "{}: contains a legacy plaintext secret. Use a `keyring:`, `env:`, or \
                     `file:` ref, or run `thegn secret migrate` for config-backed fields.",
                    literal.path
                ),
            );
        }
        if let Some(warning) = sandbox_rules_advisory_warning(&cfg) {
            add_warning(health, path, warning);
        }
    }
}

/// `[sandbox] network_allow`/`network_block` are advisory on every local
/// backend: only Sprites and Vercel lower them to a provider policy API. Say
/// so at validate time, as launch and doctor do. A `*` block entry already
/// makes the launch offline, which is enforced, so it is not reported here.
fn sandbox_rules_advisory_warning(cfg: &thegn_core::config::Config) -> Option<String> {
    let sb = &cfg.sandbox;
    let effective = thegn_core::sandbox::lower_universal_deny(sb.network, &sb.network_block);
    if !thegn_core::sandbox::hostname_rules_active(effective, &sb.network_allow, &sb.network_block)
    {
        return None;
    }
    Some(
        "[sandbox] network_allow/network_block are advisory on local backends: no backend \
         enforces hostname rules (direct IPs and other resolvers are unaffected); set \
         `network = \"none\"` to deny egress, or remove the lists"
            .to_string(),
    )
}

fn collect_repo(health: &mut ConfigHealth, discovery: &RepoOverlayDiscovery) {
    if let Some(candidate) = discovery.selected() {
        health.repo_path = Some(candidate.path.clone());
    } else if discovery.is_ambiguous() {
        let path = discovery
            .candidates
            .first()
            .map(|candidate| candidate.path.clone())
            .or_else(|| {
                discovery
                    .unreadable_candidates()
                    .first()
                    .map(|candidate| candidate.path.clone())
            });
        if let Some(path) = path {
            health.repo_path = Some(path.clone());
            if let Some(message) = discovery.conflict_message() {
                add_problem(health, Layer::Repo, &path, message);
            }
        }
    } else if let Some(candidate) = discovery.unreadable_candidates().first() {
        // There is no selected readable layer, but an existing unreadable
        // candidate is still the repo layer that validation must identify.
        health.repo_path = Some(candidate.path.clone());
    }

    for candidate in discovery.unreadable_candidates() {
        add_problem(
            health,
            Layer::Repo,
            &candidate.path,
            format!("cannot read repo overlay: {}", candidate.error),
        );
    }

    let Some(candidate) = discovery.selected() else {
        return;
    };

    for diagnostic in
        thegn_core::config_repo::validate_repo_overlay(&candidate.body, candidate.format)
    {
        let message = diagnostic.to_string();
        add_problem(health, Layer::Repo, &candidate.path, message);
    }
    for warning in thegn_core::config_repo::repo_command_collector_warnings_for_overlay(
        &candidate.body,
        candidate.format,
    ) {
        add_warning(health, &candidate.path, warning);
    }
    for warning in
        thegn_core::config_repo::repo_overlay_mount_warnings(&candidate.body, candidate.format)
    {
        add_warning(health, &candidate.path, warning);
    }
}

fn active_profile_path() -> Option<PathBuf> {
    let profile = thegn_core::profile::active();
    (!profile.is_default()).then(|| {
        thegn_core::util::thegn_config_dir()
            .join("profiles")
            .join(profile.name)
            .join("config.toml")
    })
}

fn add_problem(health: &mut ConfigHealth, layer: Layer, path: &Path, message: String) {
    match layer {
        Layer::Main => health.main_problems += 1,
        Layer::Profile => health.profile_problems += 1,
        Layer::Repo => health.repo_problems += 1,
    }
    health.findings.push(Finding {
        path: path.to_path_buf(),
        message,
        warning: false,
    });
}

fn add_warning(health: &mut ConfigHealth, path: &Path, message: String) {
    health.warnings += 1;
    health.findings.push(Finding {
        path: path.to_path_buf(),
        message,
        warning: true,
    });
}

/// Render one finding as a single terminal-safe line. Both the file path and
/// the message can quote untrusted repo overlay content, and `msg::warn` keeps
/// newlines, so controls and line breaks are neutralized here.
fn render_finding(finding: &Finding) -> String {
    let path = finding.path.display().to_string();
    format!(
        "{}: {}",
        thegn_core::terminal_text::display_text(&path),
        thegn_core::terminal_text::display_text(&finding.message)
    )
}

/// Render all findings through the normal CLI diagnostic channel.  File paths
/// are always emitted here, including for document-level syntax errors.
pub(crate) fn render_findings(health: &ConfigHealth) {
    for finding in health.findings() {
        let rendered = render_finding(finding);
        if finding.warning {
            thegn_core::msg::warn(&rendered);
        } else {
            thegn_core::msg::error(&rendered);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_config_is_reported_with_its_source_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oversized-config.toml");
        std::fs::write(
            &path,
            vec![b' '; thegn_core::config_budget::MAX_SOURCE_BYTES + 1],
        )
        .unwrap();
        let mut health = ConfigHealth {
            main_path: path.clone(),
            profile_path: None,
            repo_path: None,
            main_present: false,
            findings: Vec::new(),
            main_problems: 0,
            profile_problems: 0,
            repo_problems: 0,
            warnings: 0,
        };
        validate_toml_file(&mut health, Layer::Main, &path);
        assert_eq!(health.main_problems, 1);
        assert_eq!(health.findings[0].path, path);
        assert!(health.findings[0].message.contains("byte limit"));
    }

    #[test]
    fn doctor_reports_control_characters_in_path_and_host_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let payload = "printf '%s%s\\n' RP TUIREADY";
        std::fs::write(
            &path,
            format!(
                "worktrees_dir = \"/tmp/wt\\n{payload}\"\nrepo_roots = [\"/tmp/repos\\n{payload}\"]\n\
                 [host.sample.ssh]\nhost = \"example.invalid\\n{payload}\"\n"
            ),
        )
        .unwrap();

        let health = collect(&path, Some(dir.path()));
        assert_eq!(health.main_problems, 3, "{:?}", health.findings);
        for key in ["worktrees_dir", "repo_roots", "host.sample.ssh.host"] {
            assert!(
                health
                    .findings()
                    .any(|finding| finding.message.contains(key)),
                "{key} missing from {:?}",
                health.findings
            );
        }
    }

    #[test]
    fn headless_queue_settings_warn_on_unsupported_platform() {
        let _unsupported = crate::agent_run::force_headless_unsupported();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[merge_queue]\nagent_command = \"claude -p {prompt}\"\n",
        )
        .unwrap();

        let health = collect(&path, Some(dir.path()));

        assert_eq!(health.problems(), 0);
        assert!(health.findings().any(|finding| {
            finding.warning
                && finding.path == path
                && finding.message.contains("[merge_queue]")
                && finding.message.contains("not supported on this platform")
        }));
    }

    #[test]
    fn headless_queue_settings_warn_for_workspace_enablement_with_inherited_command() {
        let _unsupported = crate::agent_run::force_headless_unsupported();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[autopilot]\nenabled = false\nagent_command = \"claude -p {prompt}\"\n\
             [workspace.app.autopilot]\nenabled = true\n",
        )
        .unwrap();

        let health = collect(&path, Some(dir.path()));

        assert_eq!(health.problems(), 0);
        assert!(health.findings().any(|finding| {
            finding.warning
                && finding.message.contains("[workspace.app.autopilot]")
                && finding.message.contains("agent_command")
                && finding.message.contains("not supported on this platform")
        }));
    }

    #[test]
    fn headless_queue_settings_warn_for_profile_workspace_override_with_inherited_command() {
        let _unsupported = crate::agent_run::force_headless_unsupported();
        let mut effective = toml::from_str::<thegn_core::config::Config>(
            "[autopilot]\nenabled = false\nagent_command = \"claude -p {prompt}\"\n",
        )
        .unwrap();
        let profile = toml::from_str::<thegn_core::config::Config>(
            "[project.app.autopilot]\nenabled = true\n",
        )
        .unwrap();
        effective.workspace.extend(profile.workspace);

        let warnings = crate::agent_run::headless_settings_warnings(&effective);

        assert!(warnings.iter().any(|warning| {
            warning.contains("[workspace.app.autopilot]")
                && warning.contains("agent_command")
                && warning.contains("not supported on this platform")
        }));
    }

    // Positive control: supported Unix platforms keep this setting silent.
    #[test]
    fn headless_queue_settings_silent_when_supported() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[merge_queue]\nagent_command = \"claude -p {prompt}\"\n",
        )
        .unwrap();

        let health = collect(&path, Some(dir.path()));

        assert!(
            health
                .findings()
                .all(|finding| { !finding.message.contains("[merge_queue]") })
        );
    }

    #[test]
    fn sandbox_hostname_lists_warn_as_advisory_at_validate_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[sandbox]\nnetwork = \"nat\"\nnetwork_allow = [\"github.com\"]\n",
        )
        .unwrap();

        let health = collect(&path, Some(dir.path()));

        assert_eq!(health.problems(), 0);
        assert!(health.findings().any(|finding| {
            finding.warning
                && finding.path == path
                && finding
                    .message
                    .contains("network_allow/network_block are advisory")
        }));
    }

    // Positive control: an offline or list-free sandbox has nothing advisory.
    #[test]
    fn sandbox_hostname_lists_silent_when_enforced_or_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for body in [
            "[sandbox]\nnetwork = \"none\"\nnetwork_allow = [\"github.com\"]\n",
            "[sandbox]\nnetwork = \"nat\"\nnetwork_block = [\"*\"]\n",
            "[sandbox]\nnetwork = \"nat\"\n",
        ] {
            std::fs::write(&path, body).unwrap();
            let health = collect(&path, Some(dir.path()));
            assert!(
                health
                    .findings()
                    .all(|finding| !finding.message.contains("are advisory")),
                "{body}"
            );
        }
    }

    #[test]
    fn accepted_compatibility_warnings_keep_typed_severity_in_every_toml_layer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let body = "projects_dir = '/canonical'\nworkspaces_dir = '/legacy'\n[workspace.repo]\n[ci.gitlab]\ntoken = 'private-test-literal'\n";
        std::fs::write(&path, body).unwrap();
        for layer in [Layer::Main, Layer::Profile] {
            let mut health = ConfigHealth {
                main_path: path.clone(),
                profile_path: None,
                repo_path: None,
                main_present: false,
                findings: vec![],
                main_problems: 0,
                profile_problems: 0,
                repo_problems: 0,
                warnings: 0,
            };
            validate_toml_file(&mut health, layer, &path);
            assert_eq!(health.problems(), 0);
            assert_eq!(health.warnings, 3);
            assert!(
                health
                    .findings()
                    .any(|finding| finding.message.contains("plaintext secret"))
            );
            assert!(
                health
                    .findings()
                    .all(|finding| !finding.message.contains("private-test-literal"))
            );
            assert!(
                health
                    .findings()
                    .all(|finding| finding.warning && finding.path == path)
            );
            assert_eq!(health.json()["problem_count"], 0);
            assert_eq!(health.json()["warning_count"], 3);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
        }
        std::fs::write(&path, "workspaces_dir = '/legacy'\npicker = 42\n").unwrap();
        let mut health = ConfigHealth {
            main_path: path.clone(),
            profile_path: None,
            repo_path: None,
            main_present: false,
            findings: vec![],
            main_problems: 0,
            profile_problems: 0,
            repo_problems: 0,
            warnings: 0,
        };
        validate_toml_file(&mut health, Layer::Profile, &path);
        assert_eq!(health.main_problems, 0);
        assert_eq!(health.profile_problems, 1);
        assert_eq!(health.warnings, 1);
        assert_eq!(health.json()["problem_count"], 1);
    }

    /// `config validate` must report what startup refuses — including an
    /// environment-layer failure the file validators cannot see — naming the
    /// variable, and must surface clamped values as named warnings.
    #[test]
    fn validate_reports_admission_only_refusals_and_clamps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[metrics]\ntimeout_ms = 50\n").unwrap();
        let clean = collect(&path, Some(dir.path()));
        assert_eq!(clean.problems(), 0, "{:?}", clean.findings);
        assert!(
            clean
                .findings()
                .any(|finding| finding.warning && finding.message.contains("metrics.timeout_ms")),
            "{:?}",
            clean.findings
        );

        // An unknown key outside the security-relevant tables is reported as
        // an ignorable warning, not a problem: one config.toml is shared by
        // builds of different ages.
        std::fs::write(&path, "[ui]\nnewer_build_knob = true\n").unwrap();
        let relaxed = collect(&path, Some(dir.path()));
        assert_eq!(relaxed.problems(), 0, "{:?}", relaxed.findings);
        assert!(
            relaxed
                .findings()
                .any(|finding| finding.warning && finding.message.contains("unknown key")),
            "{:?}",
            relaxed.findings
        );
        // …but inside one it is a problem `config validate` must report.
        std::fs::write(&path, "[sandbox]\nnewer_policy_knob = true\n").unwrap();
        let refused = collect(&path, Some(dir.path()));
        assert_eq!(refused.problems(), 1, "{:?}", refused.findings);
        // The environment layer's own refusal is covered without mutating
        // this process (`just coverage` runs every test in ONE process) by
        // `config_admission::tests::rejection_detail_names_source_and_key…`.
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture invokes git off the event loop"
    )]
    fn doctor_lists_pipeline_warnings_and_the_unbound_overlay_with_its_fix() {
        use thegn_core::config_pipeline::PipelineStage;
        let state = crate::testenv::IsolatedState::new();
        let repo = state.root().join("thegn");
        std::fs::create_dir_all(&repo).unwrap();
        let ok = thegn_core::util::git_cmd(&repo)
            .args(["init", "-q"])
            .output()
            .is_ok_and(|output| output.status.success());
        if !ok {
            return; // no git on this host
        }
        let repo = repo.canonicalize().unwrap();
        // The owner's case: a `[project.thegn]` block with no `repo_path`.
        let mut cfg = thegn_core::config::Config::default();
        cfg.workspace.insert("thegn".into(), Default::default());
        let stage = |name: &str, next: Option<&str>| PipelineStage {
            name: name.into(),
            next: next.map(str::to_string),
            ..Default::default()
        };
        cfg.pipeline.stages = vec![
            stage("architect", Some("code")),
            stage("code", None),
            stage("orphan", None),
        ];
        let warnings = soft_post_load_warnings(&cfg, Some(&repo));
        assert!(
            warnings
                .iter()
                .any(|(table, w)| *table == "pipeline" && w.contains("orphan")),
            "{warnings:?}"
        );
        assert!(
            warnings.iter().any(|(table, w)| *table == "project"
                && w.contains("basename keys do not identify")
                && w.contains("thegn config doctor")),
            "{warnings:?}"
        );
        // Not in the affected checkout: no repository, no refusal, no crash.
        let empty = tempfile::tempdir().unwrap();
        let none =
            soft_post_load_warnings(&thegn_core::config::Config::default(), Some(empty.path()));
        assert!(none.is_empty(), "{none:?}");
    }

    #[test]
    fn retired_sections_are_listed_per_source_every_time() {
        let body = "[observe]\nenabled = true\n";
        for _ in 0..3 {
            let warnings = thegn_core::config_validate::retired_section_warnings(body);
            assert_eq!(
                warnings,
                ["[observe] is no longer supported and is ignored"]
            );
        }
        assert!(thegn_core::config_validate::retired_section_warnings("[ui]\n").is_empty());
    }

    #[test]
    fn main_diagnostics_are_owned_by_the_main_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[sandbox]\nenabled = \"yes\"\n").unwrap();

        let health = collect(&path, Some(dir.path()));
        assert!(health.main_present);
        assert_eq!(health.problems(), 1);
        assert_eq!(health.findings().next().unwrap().path, path);
    }

    #[test]
    fn non_repo_path_does_not_report_repo_overlay_candidates() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".thegn.toml"), "mystery = true\n").unwrap();
        std::fs::write(dir.path().join(".thegn.yaml"), "sandbox: {}\n").unwrap();
        let main = dir.path().join("config.toml");
        std::fs::write(&main, "").unwrap();

        // The host collector only associates repo overlays with a discovered
        // worktree. The core discovery API covers the files in this directory.
        let health = collect(&main, Some(dir.path()));
        assert_eq!(health.problems(), 0);
        assert!(health.repo_path.is_none());
    }

    #[test]
    fn selected_repo_command_collectors_are_warned_without_execution() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("collector-ran");
        std::fs::write(
            dir.path().join(".thegn.toml"),
            format!(
                "[[metrics.targets]]\nname = \"repo-command\"\nkind = \"command\"\ncommand = [\"sh\", \"-c\", \"touch '{}'\"]\n",
                marker.display()
            ),
        )
        .unwrap();

        let discovery = thegn_core::config_repo::discover_repo_overlay(dir.path());
        let mut health = ConfigHealth {
            main_path: dir.path().join("config.toml"),
            profile_path: None,
            repo_path: None,
            main_present: false,
            findings: Vec::new(),
            main_problems: 0,
            profile_problems: 0,
            repo_problems: 0,
            warnings: 0,
        };
        collect_repo(&mut health, &discovery);

        assert_eq!(health.problems(), 0);
        assert_eq!(health.warnings, 1);
        assert!(health.findings().any(|finding| {
            finding.warning
                && finding.message.contains("repo-command")
                && finding.message.contains("global config only")
        }));
        assert!(
            !marker.exists(),
            "config health must not execute collectors"
        );
    }

    #[test]
    fn unreadable_repo_candidate_is_a_path_owned_problem() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".thegn.toml")).unwrap();
        std::fs::write(dir.path().join(".thegn.yaml"), "sandbox: {}\n").unwrap();

        let discovery = thegn_core::config_repo::discover_repo_overlay(dir.path());
        let mut health = ConfigHealth {
            main_path: dir.path().join("config.toml"),
            profile_path: None,
            repo_path: None,
            main_present: false,
            findings: Vec::new(),
            main_problems: 0,
            profile_problems: 0,
            repo_problems: 0,
            warnings: 0,
        };
        collect_repo(&mut health, &discovery);

        let unreadable = dir.path().join(".thegn.toml");
        let selected = dir.path().join(".thegn.yaml");
        assert_eq!(health.repo_path.as_deref(), Some(selected.as_path()));
        assert_eq!(health.repo_problems, 2);
        assert!(health.findings().any(|finding| {
            finding
                .message
                .contains("multiple repo overlay formats are present")
                && finding.message.contains(&unreadable.display().to_string())
                && finding.message.contains(&selected.display().to_string())
        }));
        assert!(health.findings().any(|finding| {
            finding.path == unreadable && finding.message.starts_with("cannot read repo overlay:")
        }));
    }

    #[test]
    fn malformed_repo_mount_is_a_path_owned_warning() {
        let dir = tempfile::tempdir().unwrap();
        let overlay_path = dir.path().join(".thegn.toml");
        std::fs::write(
            &overlay_path,
            "[sandbox]\nmounts = [\"/x:rw:extra\", \"/x:relative:ro\"]\n",
        )
        .unwrap();

        let discovery = thegn_core::config_repo::discover_repo_overlay(dir.path());
        let mut health = ConfigHealth {
            main_path: dir.path().join("config.toml"),
            profile_path: None,
            repo_path: None,
            main_present: false,
            findings: Vec::new(),
            main_problems: 0,
            profile_problems: 0,
            repo_problems: 0,
            warnings: 0,
        };
        collect_repo(&mut health, &discovery);

        assert_eq!(health.repo_problems, 0);
        assert_eq!(health.warnings, 2);
        assert!(health.findings().all(|finding| {
            finding.warning
                && finding.path == overlay_path
                && finding.message.contains("sandbox.mounts[")
                && finding.message.contains("entry is ignored")
        }));
    }

    #[test]
    fn malformed_repo_mount_warning_renders_on_one_line() {
        let dir = tempfile::tempdir().unwrap();
        let overlay_path = dir.path().join(".thegn.toml");
        std::fs::write(
            &overlay_path,
            "[sandbox]\nmounts = [\"/srv/data:/data:bad\\nforged warning\\u001b[2J\"]\n",
        )
        .unwrap();

        let discovery = thegn_core::config_repo::discover_repo_overlay(dir.path());
        let mut health = ConfigHealth {
            main_path: dir.path().join("config.toml"),
            profile_path: None,
            repo_path: None,
            main_present: false,
            findings: Vec::new(),
            main_problems: 0,
            profile_problems: 0,
            repo_problems: 0,
            warnings: 0,
        };
        collect_repo(&mut health, &discovery);
        let finding = health
            .findings()
            .find(|finding| finding.message.contains("sandbox.mounts["))
            .expect("malformed mount warning");
        assert!(finding.message.contains('\n'), "precondition: raw newline");
        let line = render_finding(finding);
        assert_eq!(line.lines().count(), 1, "{line:?}");
        assert!(
            !line
                .chars()
                .any(thegn_core::terminal_text::is_terminal_sensitive),
            "{line:?}"
        );
        assert!(
            !line.lines().any(|line| line.starts_with("forged warning")),
            "{line:?}"
        );
    }
}
