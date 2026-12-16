//! Binds a claimed pipeline stage to the launch configuration the caller used.
//!
//! THE-268: the prompt template is deliberately not included. The CLI sends
//! the already-rendered prompt, while this digest covers launch authority and
//! stage capacity as resolved from configuration.
//!
//! The sandbox policy (`[sandbox]`, `THEGN_SANDBOX_*` overlays, and the
//! container backend) is deliberately not part of this digest (THE-268, owner
//! decision a). The CLI and daemon resolve those overlays from different
//! environments, so hashing them would refuse unchanged launches. The daemon
//! resolves the sandbox from its own fresh configuration at launch.

use std::fmt::Write as _;

use sha2::{Digest, Sha256};

use crate::agent_task::effective_agent;
use crate::config::Config;

/// Private request marker carrying the stage configuration digest to the daemon.
pub const STAGE_CONFIG_DIGEST_ENV: &str = "THEGN_STAGE_CONFIG_DIGEST";

const DOMAIN: &[u8] = b"thegn-stage-launch-digest-v3\0";

/// A typed refusal when the claimed stage configuration no longer matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageConfigDrift {
    /// The stage whose configuration changed.
    pub stage: String,
    /// The agent requested for that stage.
    pub agent: String,
    /// Why the launch configuration could not be recomputed, when applicable.
    pub detail: Option<String>,
}

impl std::fmt::Display for StageConfigDrift {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "stage launch refused: the configuration for pipeline stage `{}` (agent `{}`) changed between claim and launch",
            self.stage, self.agent
        )?;
        if let Some(detail) = &self.detail {
            write!(f, ": {detail}")?;
        }
        write!(f, "; retry the dispatch")
    }
}

impl std::error::Error for StageConfigDrift {}

/// Hash the stage capacity and its effective launch configuration.
///
/// Every field is encoded as `{byte_len}:{bytes}` after a versioned domain tag,
/// so adjacent values cannot forge boundaries. Environment values remain in
/// their configured `env:`/`file:` form; secrets are not expanded here.
pub fn stage_launch_digest(cfg: &Config, agent: &str, stage: &str) -> Result<String, String> {
    let stage_name = stage.trim();
    let configured_stage = cfg
        .pipeline
        .stage(stage_name)
        .ok_or_else(|| format!("unknown pipeline stage `{stage_name}`"))?;
    let effective = effective_agent(cfg, agent, Some(stage_name))?;

    let mut hash = Sha256::new();
    hash.update(DOMAIN);
    let mut add = |value: &str| {
        hash.update(value.len().to_string().as_bytes());
        hash.update(b":");
        hash.update(value.as_bytes());
    };

    add(&configured_stage.name);
    add(&configured_stage.agent);
    add(&configured_stage.concurrency.to_string());
    add(&effective.name);
    add(&effective.command);
    add(&effective.harness);
    let provider = cfg
        .agents
        .iter()
        .chain(cfg.tools.iter())
        .find(|entry| entry.name == effective.name)
        .and_then(|entry| entry.provider.as_deref())
        .unwrap_or("");
    add(provider);
    add(effective.model.as_deref().unwrap_or(""));
    add(if effective.route_via_proxy { "1" } else { "0" });
    let entry = cfg
        .agents
        .iter()
        .chain(cfg.tools.iter())
        .find(|entry| entry.name == effective.name);
    if let Some(entry) = entry {
        add(&entry.backends.len().to_string());
        for backend in &entry.backends {
            add(&backend.name);
            add(&backend.harness);
            add(backend.model.as_deref().unwrap_or(""));
            add(backend.account.as_deref().unwrap_or(""));
            add(&backend.env.len().to_string());
            for (key, value) in &backend.env {
                add(key);
                add(value);
            }
        }
    } else {
        add("0");
    }
    add(&effective.env.len().to_string());
    for (key, value) in &effective.env {
        add(key);
        add(value);
    }
    add(&effective.permissions.len().to_string());
    for permission in &effective.permissions {
        add(permission);
    }

    let mut text = String::with_capacity(64);
    for byte in hash.finalize() {
        write!(&mut text, "{byte:02x}").expect("writing to String cannot fail");
    }
    Ok(text)
}

/// Accept legacy opens without a marker; otherwise refuse any changed or
/// unresolvable configuration as stage drift.
pub fn check_stage_launch(
    cfg: &Config,
    agent: &str,
    stage: &str,
    presented: Option<&str>,
) -> Result<(), StageConfigDrift> {
    let Some(presented) = presented else {
        return Ok(());
    };
    let detail = match stage_launch_digest(cfg, agent, stage) {
        Ok(expected) if expected == presented => return Ok(()),
        Ok(_) => None,
        Err(error) => Some(error),
    };
    Err(StageConfigDrift {
        stage: stage.trim().to_string(),
        agent: agent.trim().to_string(),
        detail,
    })
}

/// Require the digest for a launch-id-bound pipeline dispatch, while keeping
/// [`check_stage_launch`] available for legacy layered stage opens.
pub fn check_stage_launch_required(
    cfg: &Config,
    agent: &str,
    stage: &str,
    presented: Option<&str>,
) -> Result<(), StageConfigDrift> {
    let Some(presented) = presented else {
        return Err(StageConfigDrift {
            stage: stage.trim().to_string(),
            agent: agent.trim().to_string(),
            detail: Some("no stage configuration digest was presented".into()),
        });
    };
    check_stage_launch(cfg, agent, stage, Some(presented))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{NamedCommand, Network, SandboxBackend};
    use crate::config_pipeline::PipelineStage;

    fn config(stage_name: &str, stage_agent: &str) -> Config {
        let mut cfg = Config::default();
        cfg.agents.push(NamedCommand {
            backends: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
            name: "worker".into(),
            command: "claude".into(),
            hints: Vec::new(),
            provider: None,
            harness: None,
            model: None,
            env: Default::default(),
            permissions: Vec::new(),
            resume: false,
            route_via_proxy: false,
            drawer_scope: None,
            drawer_cwd: None,
        });
        cfg.pipeline.stages.push(PipelineStage {
            name: stage_name.into(),
            agent: stage_agent.into(),
            ..Default::default()
        });
        cfg
    }

    #[test]
    fn digest_is_stable_and_hex() {
        let cfg = config("review", "worker");
        let digest = stage_launch_digest(&cfg, "worker", "review").expect("digest");
        assert_eq!(digest.len(), 64);
        assert!(
            digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        );
        assert_eq!(
            digest,
            stage_launch_digest(&cfg, "worker", "review").expect("same digest")
        );
    }

    #[test]
    fn digest_changes_with_stage_concurrency() {
        let first = config("review", "worker");
        let mut second = first.clone();
        second.pipeline.stages[0].concurrency += 1;
        assert_ne!(
            stage_launch_digest(&first, "worker", "review").expect("first"),
            stage_launch_digest(&second, "worker", "review").expect("second")
        );
    }

    #[test]
    fn digest_changes_with_stage_permissions() {
        let first = config("review", "worker");
        let mut second = first.clone();
        second.pipeline.stages[0].permissions.push("Read".into());
        assert_ne!(
            stage_launch_digest(&first, "worker", "review").expect("first"),
            stage_launch_digest(&second, "worker", "review").expect("second")
        );
    }

    #[test]
    fn digest_changes_with_agent_command_and_model() {
        let first = config("review", "worker");
        let mut command_changed = first.clone();
        command_changed.agents[0].command = "claude --verbose".into();
        let mut model_changed = first.clone();
        model_changed.pipeline.stages[0].model = Some("claude-sonnet-5".into());
        let mut stage_agent_changed = first.clone();
        stage_agent_changed.pipeline.stages[0].agent = "another-worker".into();
        let mut proxy_changed = first.clone();
        proxy_changed.agents[0].route_via_proxy = true;
        let mut backend_changed = first.clone();
        backend_changed.agents[0]
            .backends
            .push(crate::config::AgentBackend {
                params: Default::default(),
                headroom: Default::default(),
                timeout_secs: None,
                cost_class: Default::default(),
                allow_metered: false,
                name: "codex-fallback".into(),
                harness: "codex".into(),
                model: Some("gpt-6-luna".into()),
                env: Default::default(),
                account: Some("/accounts/codex".into()),
            });
        let expected = stage_launch_digest(&first, "worker", "review").expect("first");
        assert_ne!(
            expected,
            stage_launch_digest(&command_changed, "worker", "review").expect("command")
        );
        assert_ne!(
            expected,
            stage_launch_digest(&model_changed, "worker", "review").expect("model")
        );
        assert_ne!(
            expected,
            stage_launch_digest(&stage_agent_changed, "worker", "review").expect("stage agent")
        );
        assert_ne!(
            expected,
            stage_launch_digest(&proxy_changed, "worker", "review").expect("proxy route")
        );
        assert_ne!(
            expected,
            stage_launch_digest(&backend_changed, "worker", "review").expect("backend list")
        );
    }

    #[test]
    fn digest_changes_with_env_values_without_expanding_them() {
        let first = config("review", "worker");
        let mut second = first.clone();
        second.pipeline.stages[0]
            .env
            .insert("TOKEN".into(), "file:secret".into());
        assert_ne!(
            stage_launch_digest(&first, "worker", "review").expect("first"),
            stage_launch_digest(&second, "worker", "review").expect("second")
        );
        assert_eq!(second.pipeline.stages[0].env["TOKEN"], "file:secret");
    }

    #[test]
    fn digest_fields_are_length_prefixed() {
        let first = config("ab", "c");
        let second = config("a", "bc");
        assert_ne!(
            stage_launch_digest(&first, "worker", "ab").expect("first"),
            stage_launch_digest(&second, "worker", "a").expect("second")
        );

        let mut env_first = config("review", "worker");
        env_first.pipeline.stages[0]
            .env
            .insert("AB".into(), "C".into());
        let mut env_second = config("review", "worker");
        env_second.pipeline.stages[0]
            .env
            .insert("A".into(), "BC".into());
        assert_ne!(
            stage_launch_digest(&env_first, "worker", "review").expect("first env boundary"),
            stage_launch_digest(&env_second, "worker", "review").expect("second env boundary")
        );
    }

    #[test]
    fn unknown_stage_is_an_error() {
        let error = stage_launch_digest(&config("review", "worker"), "worker", "missing")
            .expect_err("unknown stage refuses");
        assert!(error.contains("missing"), "{error}");
        let error = stage_launch_digest(&config("review", "worker"), "missing", "review")
            .expect_err("unknown agent refuses");
        assert!(error.contains("unknown agent"), "{error}");
    }

    #[test]
    fn check_refuses_a_mismatched_or_malformed_digest() {
        let cfg = config("review", "worker");
        let zeros = "0".repeat(64);
        for presented in [Some("not-a-digest"), Some(zeros.as_str())] {
            let error = check_stage_launch(&cfg, "worker", "review", presented)
                .expect_err("mismatch refuses");
            assert!(
                error
                    .to_string()
                    .contains("changed between claim and launch")
            );
        }
        let unknown = check_stage_launch(&cfg, "worker", "missing", Some(zeros.as_str()))
            .expect_err("unresolvable config refuses");
        assert!(unknown.to_string().contains("missing"));
        assert!(
            unknown
                .to_string()
                .contains("unknown pipeline stage `missing`"),
            "recompute reason was dropped: {unknown}"
        );
        let missing_agent = check_stage_launch(&cfg, "missing", "review", Some(zeros.as_str()))
            .expect_err("removed agent refuses");
        assert!(
            missing_agent.to_string().contains("unknown agent"),
            "recompute reason was dropped: {missing_agent}"
        );
    }

    #[test]
    fn check_accepts_an_absent_digest() {
        assert!(check_stage_launch(&Config::default(), "worker", "missing", None).is_ok());
    }

    #[test]
    fn check_stage_launch_required_refuses_a_missing_digest() {
        let cfg = config("review", "worker");
        let error = check_stage_launch_required(&cfg, "worker", "review", None)
            .expect_err("missing digest refuses");
        assert!(error.to_string().contains("no stage configuration digest"));
        let digest = stage_launch_digest(&cfg, "worker", "review").expect("digest");
        assert!(check_stage_launch_required(&cfg, "worker", "review", Some(&digest)).is_ok());
    }

    #[test]
    fn stage_launch_digest_binds_the_agent_provider() {
        let mut first = config("review", "worker");
        first.agents[0].harness = Some("claude".into());
        first.agents[0].provider = Some("account-one".into());
        let mut second = first.clone();
        second.agents[0].provider = Some("account-two".into());
        assert_ne!(
            stage_launch_digest(&first, "worker", "review").expect("first digest"),
            stage_launch_digest(&second, "worker", "review").expect("second digest")
        );
    }

    fn claim_then_launch(
        claimed: &Config,
        launched: &Config,
        agent: &str,
        stage: &str,
    ) -> Result<(), StageConfigDrift> {
        let digest = stage_launch_digest(claimed, agent, stage).expect("claim digest");
        check_stage_launch_required(launched, agent, stage, Some(&digest))
    }

    fn assert_race_refused(result: Result<(), StageConfigDrift>) -> StageConfigDrift {
        let error = result.expect_err("configuration drift refuses launch");
        assert_eq!(error.stage, "review");
        assert_eq!(error.agent, "worker");
        error
    }

    #[test]
    fn race_unchanged_config_launches() {
        let cfg = config("review", "worker");
        assert!(claim_then_launch(&cfg, &cfg, "worker", "review").is_ok());
    }

    #[test]
    fn race_stage_rename_between_claim_and_launch_is_refused() {
        let claimed = config("review", "worker");
        let mut launched = claimed.clone();
        launched.pipeline.stages[0].name = "renamed".into();

        let error = assert_race_refused(claim_then_launch(&claimed, &launched, "worker", "review"));
        let display = error.to_string();
        assert!(
            display.contains("unknown pipeline stage `review`"),
            "{display}"
        );
        assert!(
            display.contains("changed between claim and launch"),
            "{display}"
        );
    }

    #[test]
    fn race_stage_delete_is_refused() {
        let claimed = config("review", "worker");
        let mut launched = claimed.clone();
        launched.pipeline.stages.clear();

        let error = assert_race_refused(claim_then_launch(&claimed, &launched, "worker", "review"));
        assert!(
            error
                .detail
                .as_deref()
                .is_some_and(|detail| { detail.contains("unknown pipeline stage") })
        );
    }

    #[test]
    fn race_agent_swap_is_refused() {
        let claimed = config("review", "worker");
        let mut launched = claimed.clone();
        launched.pipeline.stages[0].agent = "another-worker".into();

        let error = assert_race_refused(claim_then_launch(&claimed, &launched, "worker", "review"));
        assert_eq!(error.detail, None);
    }

    #[test]
    fn race_agent_removed_is_refused() {
        let claimed = config("review", "worker");
        let mut launched = claimed.clone();
        launched.agents.clear();

        let error = assert_race_refused(claim_then_launch(&claimed, &launched, "worker", "review"));
        assert!(
            error
                .detail
                .as_deref()
                .is_some_and(|detail| { detail.contains("unknown agent") })
        );
    }

    #[test]
    fn race_permission_revocation_is_refused() {
        let mut claimed_with_permission = config("review", "worker");
        claimed_with_permission.pipeline.stages[0]
            .permissions
            .push("Read".into());
        let mut launched_without_permission = claimed_with_permission.clone();
        launched_without_permission.pipeline.stages[0]
            .permissions
            .clear();
        assert_race_refused(claim_then_launch(
            &claimed_with_permission,
            &launched_without_permission,
            "worker",
            "review",
        ));

        let claimed_without_permission = config("review", "worker");
        let mut launched_with_permission = claimed_without_permission.clone();
        launched_with_permission.pipeline.stages[0]
            .permissions
            .push("Read".into());
        assert_race_refused(claim_then_launch(
            &claimed_without_permission,
            &launched_with_permission,
            "worker",
            "review",
        ));
    }

    #[test]
    fn race_concurrency_lowered_is_refused() {
        let mut claimed = config("review", "worker");
        claimed.pipeline.stages[0].concurrency = 3;
        let mut launched = claimed.clone();
        launched.pipeline.stages[0].concurrency = 1;

        assert_race_refused(claim_then_launch(&claimed, &launched, "worker", "review"));
    }

    #[test]
    fn race_malformed_config_fallback_is_refused() {
        let claimed = config("review", "worker");
        let launched = Config::default();

        assert_race_refused(claim_then_launch(&claimed, &launched, "worker", "review"));
    }

    #[test]
    fn race_env_and_provider_changes_are_refused() {
        let claimed = config("review", "worker");
        let mut launched_with_env = claimed.clone();
        launched_with_env.pipeline.stages[0]
            .env
            .insert("TOKEN".into(), "file:secret".into());
        assert_race_refused(claim_then_launch(
            &claimed,
            &launched_with_env,
            "worker",
            "review",
        ));

        let mut claimed_with_provider = config("review", "worker");
        claimed_with_provider.agents[0].harness = Some("claude".into());
        claimed_with_provider.agents[0].provider = Some("account-one".into());
        let mut launched_with_provider = claimed_with_provider.clone();
        launched_with_provider.agents[0].provider = Some("account-two".into());
        assert_race_refused(claim_then_launch(
            &claimed_with_provider,
            &launched_with_provider,
            "worker",
            "review",
        ));
    }

    #[test]
    fn sandbox_policy_changes_do_not_change_the_digest() {
        let a = config("review", "worker");

        let mut enabled_changed = a.clone();
        enabled_changed.sandbox.enabled = !a.sandbox.enabled;
        assert_eq!(
            stage_launch_digest(&a, "worker", "review").expect("original digest"),
            stage_launch_digest(&enabled_changed, "worker", "review")
                .expect("digest with changed sandbox enabled"),
            "sandbox.enabled is excluded from the stage launch digest"
        );

        let mut backend_changed = a.clone();
        backend_changed.sandbox.backend = SandboxBackend::Docker;
        assert_eq!(
            stage_launch_digest(&a, "worker", "review").expect("original digest"),
            stage_launch_digest(&backend_changed, "worker", "review")
                .expect("digest with changed sandbox backend"),
            "sandbox.backend is excluded from the stage launch digest"
        );

        let mut network_changed = a.clone();
        network_changed.sandbox.network = Network::None;
        assert_eq!(
            stage_launch_digest(&a, "worker", "review").expect("original digest"),
            stage_launch_digest(&network_changed, "worker", "review")
                .expect("digest with changed sandbox network"),
            "sandbox.network is excluded from the stage launch digest"
        );

        let mut image_changed = a.clone();
        image_changed.sandbox.image = "ghcr.io/example/other:1".into();
        assert_eq!(
            stage_launch_digest(&a, "worker", "review").expect("original digest"),
            stage_launch_digest(&image_changed, "worker", "review")
                .expect("digest with changed sandbox image"),
            "sandbox.image is excluded from the stage launch digest"
        );
    }

    #[test]
    fn sandbox_policy_changes_between_claim_and_launch_still_launch() {
        let a = config("review", "worker");
        let mut b = a.clone();
        b.sandbox.enabled = !a.sandbox.enabled;
        b.sandbox.backend = SandboxBackend::Docker;
        b.sandbox.network = Network::None;
        b.sandbox.image = "ghcr.io/example/other:1".into();

        assert!(claim_then_launch(&a, &b, "worker", "review").is_ok());
    }

    #[test]
    fn sandbox_exclusion_does_not_mask_the_fields_the_digest_does_cover() {
        let a = config("review", "worker");
        let mut b = a.clone();
        b.sandbox.enabled = !a.sandbox.enabled;
        b.pipeline.stages[0].permissions.push("Read".into());

        assert_race_refused(claim_then_launch(&a, &b, "worker", "review"));
    }
}
