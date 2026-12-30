//! The Lead (THE-2171): a reserved terminal (`name = "lead"`, `kind = "lead"`)
//! rendered at the top of the sidebar, whose tabs are separate agent
//! conversations driving thegn through a scoped MCP tool surface.
//!
//! Stub created by the b152 spine (lane 1); b152 lane 2 owns this file after it.

pub(crate) mod group;
#[cfg(test)]
pub(crate) mod keychain;
pub(crate) mod launch;
pub(crate) mod login;
pub(crate) mod mcp;
pub(crate) mod setup;
pub(crate) mod skill;
pub(crate) mod status;
pub(crate) mod wake;

/// Whether the Lead is configured (`[lead]` present after the channel clamp).
#[allow(dead_code, reason = "consumed by later b152 lanes")]
pub(crate) fn enabled(cfg: &thegn_core::config::Config) -> bool {
    cfg.lead.is_some()
}

/// Whether the stable channel clamp removed `[lead]` from this runtime config.
/// Reads the admitted source generation, not the cumulative clamp record, so a
/// reload that deletes `[lead]` stops reporting it as clamped.
pub(crate) fn clamped_off(runtime: &thegn_core::config::Config) -> bool {
    clamped_off_with(
        enabled(runtime),
        thegn_core::channel::Feature::Lead.allowed_in(crate::channel_state::current()),
        crate::config_startup::display().is_some_and(|admitted| enabled(admitted.config())),
    )
}

fn clamped_off_with(runtime_has_lead: bool, allowed: bool, source_has_lead: bool) -> bool {
    !runtime_has_lead && !allowed && source_has_lead
}

/// One-line explanation shown on the sidebar when Lead cannot be launched.
/// Stable's explicit preview marker is the documented exception to the
/// channel registry's dev-only gate.
///
/// Runs on the loop (startup and every `[ui] sidebar_*` config reload), so
/// the platform sandbox probe is consulted only once the channel gate has
/// passed: a negative probe is cached for just 30 seconds and re-probing can
/// spawn `bwrap` (bounded by a two-second timeout), which is wasted work when
/// the channel gate already decides the answer.
pub(crate) fn disabled_reason(cfg: &thegn_core::config::Config) -> Option<String> {
    disabled_reason_with(
        cfg,
        crate::channel_state::current(),
        crate::platform::lead_sandbox_available,
    )
}

fn disabled_reason_with(
    cfg: &thegn_core::config::Config,
    channel: thegn_core::channel::Channel,
    sandbox: impl FnOnce() -> Result<(), String>,
) -> Option<String> {
    if !thegn_core::channel::lead_enabled(cfg, channel) {
        return Some("disabled on stable; press Alt i to set up the preview".into());
    }
    if let Err(reason) = sandbox() {
        return Some(format!("disabled: {reason}; press Alt i"));
    }
    if !enabled(cfg) {
        return None;
    }
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn clamped_off_only_when_source_had_lead_and_channel_disallows() {
        for runtime in [false, true] {
            for allowed in [false, true] {
                for source in [false, true] {
                    assert_eq!(
                        super::clamped_off_with(runtime, allowed, source),
                        (runtime, allowed, source) == (false, false, true),
                        "runtime={runtime} allowed={allowed} source={source}"
                    );
                }
            }
        }
    }

    #[test]
    fn lead_docs_do_not_force_the_dev_channel() {
        for doc in [
            include_str!("../../../../docs/help/lead.md"),
            include_str!("../../../../extensions/skills/lead/SKILL.md"),
        ] {
            assert!(!doc.contains("THEGN_CHANNEL=dev"));
        }
    }

    #[test]
    fn sidebar_readiness_does_not_require_an_external_network_tool() {
        let reason = super::disabled_reason(&thegn_core::config::Config::default());
        assert!(reason.is_none_or(|text| !text.contains("pasta") && !text.contains("passt")));
    }

    #[test]
    fn disabled_reason_uses_the_injected_platform_sandbox_reason() {
        let cfg = thegn_core::config::Config {
            lead: Some(thegn_core::config_lead::LeadConfig {
                preview: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let reason = super::disabled_reason_with(&cfg, crate::channel_state::current(), || {
            Err("the Lead needs /usr/bin/sandbox-exec (macOS); not available here".into())
        })
        .unwrap();
        assert!(reason.contains("sandbox-exec"));
        assert!(!reason.contains("bwrap") && !reason.contains("pasta"));
        assert!(
            super::disabled_reason_with(&cfg, crate::channel_state::current(), || Ok(())).is_none()
        );
    }

    /// Regression: the sandbox probe (which can spawn `bwrap` on the loop when
    /// its 30-second negative cache has lapsed) ran eagerly on every call,
    /// even when the channel gate alone decided the answer.
    #[test]
    fn channel_gated_reason_never_probes_the_sandbox() {
        use thegn_core::channel::{Channel, Feature};
        let cfg = thegn_core::config::Config::default();
        assert!(!Feature::Lead.allowed_in(Channel::Stable));
        let probed = std::cell::Cell::new(false);
        let reason = super::disabled_reason_with(&cfg, Channel::Stable, || {
            probed.set(true);
            Ok(())
        });
        assert!(reason.is_some_and(|text| text.contains("disabled on stable")));
        assert!(
            !probed.get(),
            "a channel-gated answer must not probe the sandbox"
        );
    }
}
