//! `mcp_proxy.profile_env` (b155 THE-2222): a `[mcp_proxy.profiles]` entry's
//! resolved server env, for `thegn mcp proxy --profile` inside the Lead
//! sandbox. Returned only to a Lead-labelled token for `[lead] mcp_profile`,
//! or to an admin caller.
//!
//! A worker has no Lead token, so it cannot obtain a profile's secrets
//! through thegn. Values never reach a log: the audit line names the profile
//! and the caller kind only.

use super::{JsonResult, decode, encode};
use crate::daemon::service::DaemonService;
use crate::mcp_proxy::ProfileEnvReply;
use thegn_core::config::Config;
use thegn_core::control::Scope;
use thegn_core::control_wire::ProfileEnvRequest;
use thegn_svc::control::{ControlError, ProfileEnvCaller};

/// Answer `mcp_proxy.profile_env` (`{profile}`).
///
/// Authorization and resolution read `[lead]`, `[mcp_proxy]` and
/// `[mcp_servers]` from the current admitted config generation, not the
/// daemon's boot snapshot (THE-3422): the daemon outlives config edits, so a
/// changed `[lead] mcp_profile` or `[mcp_proxy.profiles]` must stop serving
/// the old profile's secrets at once. A generation that fails to reload is
/// refused, never answered from the stale snapshot.
pub(crate) async fn profile_env(
    svc: &DaemonService,
    req: serde_json::Value,
    caller: ProfileEnvCaller,
) -> JsonResult {
    let request: ProfileEnvRequest = decode(req)?;
    let profile = request.profile;
    validate_profile_name(&profile)?;
    let audit_profile = audit_profile_name(&profile);
    preauthorize(&caller)?;
    let boot = std::sync::Arc::clone(&svc.config);
    let name = profile.clone();
    // Re-admitting config and resolving secrets are file/DB/keyring I/O.
    let (kind, reply) = tokio::task::spawn_blocking(move || {
        serve(&boot, crate::config_source::admitted_now, &caller, &name)
    })
    .await
    .map_err(|error| ControlError::Internal(error.into()))??;
    tracing::info!(
        profile = %audit_profile,
        caller = kind,
        servers = reply.servers.len(),
        "mcp_proxy.profile_env served"
    );
    encode(&reply)
}

/// Authorize and resolve `profile` against the config `current` admits now
/// (the boot snapshot only when the process has no config source at all).
fn serve(
    boot: &Config,
    current: impl FnOnce() -> Result<Option<Config>, String>,
    caller: &ProfileEnvCaller,
    profile: &str,
) -> Result<(&'static str, ProfileEnvReply), ControlError> {
    preauthorize(caller)?;
    let fresh = current().map_err(|error| {
        if caller.admin {
            // Operators see the located admission diagnostic.
            ControlError::Unavailable(format!("configuration refused: {error}"))
        } else {
            // A confined Lead gets no host paths or unrelated config details.
            ControlError::Unavailable("configuration refused".into())
        }
    })?;
    let cfg = match fresh {
        Some(fresh) => with_fresh_profile_sections(boot, fresh),
        None => boot.clone(),
    };
    let kind = authorize(&cfg, caller, profile)?;
    let reply = crate::mcp_proxy::resolve_profile_env(&cfg, profile)
        .map_err(|error| not_found_for(kind, profile, &error))?;
    Ok((kind, reply))
}

/// The refusal for a profile that does not resolve. An admin sees the full
/// error, which lists every declared profile; the confined Lead learns only
/// that its own profile is undeclared, never the names of the others.
fn not_found_for(kind: &str, profile: &str, error: &anyhow::Error) -> ControlError {
    if kind == "admin" {
        ControlError::NotFound(error.to_string())
    } else {
        ControlError::NotFound(format!(
            "unknown MCP proxy profile {:?}: declare it in [mcp_proxy.profiles]",
            audit_profile_name(profile)
        ))
    }
}

/// Refuse callers that cannot ever read a profile before reloading config.
/// Profile-name binding still happens against the fresh generation below.
fn preauthorize(caller: &ProfileEnvCaller) -> Result<(), ControlError> {
    let is_lead = caller
        .lead_label
        .as_deref()
        .is_some_and(thegn_core::lead_confine::is_lead_label);
    if caller.admin || is_lead {
        Ok(())
    } else {
        Err(ControlError::NoScope { need: Scope::Admin })
    }
}

/// `boot` with the sections `profile_env` consults taken from `fresh`:
/// `[lead]` (which profile the Lead may read), `[mcp_proxy]` (the profile
/// lists) and `[mcp_servers]` (the servers and env a profile resolves to).
fn with_fresh_profile_sections(boot: &Config, fresh: Config) -> Config {
    let mut out = boot.clone();
    out.lead = fresh.lead;
    out.mcp_proxy = fresh.mcp_proxy;
    out.mcp_servers = fresh.mcp_servers;
    out
}

/// Refuse a profile name that is empty, longer than 128 bytes, or carries a
/// control character: it reaches the served and refused log lines verbatim.
fn validate_profile_name(profile: &str) -> Result<(), ControlError> {
    if profile.is_empty() || profile.len() > 128 || profile.chars().any(char::is_control) {
        return Err(ControlError::InvalidArgument("invalid profile name".into()));
    }
    Ok(())
}

/// Escape terminal-sensitive scalars before including a profile name in an
/// audit event. The original name remains available for authorization/lookup.
fn audit_profile_name(profile: &str) -> String {
    let mut safe = String::with_capacity(profile.len());
    for ch in profile.chars() {
        if thegn_core::terminal_text::is_terminal_sensitive(ch) {
            safe.push_str(&format!("\\u{{{:x}}}", ch as u32));
        } else {
            safe.push(ch);
        }
    }
    safe
}

/// Who may read `profile`'s env: an admin caller (any profile), or a
/// Lead-labelled token for exactly `[lead] mcp_profile`. Returns the caller
/// kind for the audit line. Everyone else is refused with `NoScope`, and the
/// refusal is logged with the profile name only.
fn authorize(
    cfg: &Config,
    caller: &ProfileEnvCaller,
    profile: &str,
) -> Result<&'static str, ControlError> {
    if caller.admin {
        return Ok("admin");
    }
    let lead_profile = cfg.lead.as_ref().map(|lead| lead.mcp_profile.as_str());
    let is_lead = caller
        .lead_label
        .as_deref()
        .is_some_and(thegn_core::lead_confine::is_lead_label);
    if is_lead && lead_profile == Some(profile) {
        return Ok("lead");
    }
    let audit_profile = audit_profile_name(profile);
    tracing::info!(
        profile = %audit_profile,
        lead = is_lead,
        "mcp_proxy.profile_env refused: the profile is bound to the Lead"
    );
    Err(ControlError::NoScope { need: Scope::Admin })
}

#[cfg(test)]
mod tests {
    use super::{audit_profile_name, authorize, serve, validate_profile_name};
    use thegn_core::config::Config;
    use thegn_svc::control::{ControlError, ProfileEnvCaller};

    fn cfg_with_lead() -> Config {
        Config {
            lead: Some(thegn_core::config_lead::LeadConfig::default()),
            ..Config::default()
        }
    }

    fn caller(lead_label: Option<&str>, admin: bool) -> ProfileEnvCaller {
        ProfileEnvCaller {
            lead_label: lead_label.map(str::to_string),
            admin,
        }
    }

    fn refused(r: Result<&'static str, ControlError>) -> bool {
        matches!(r, Err(ControlError::NoScope { .. }))
    }

    #[test]
    fn profile_env_authorization_table() {
        let cfg = cfg_with_lead();
        // Admin: any profile, even with no [lead].
        assert_eq!(
            authorize(&cfg, &caller(None, true), "lead").unwrap(),
            "admin"
        );
        assert_eq!(
            authorize(&cfg, &caller(None, true), "other").unwrap(),
            "admin"
        );
        assert_eq!(
            authorize(&Config::default(), &caller(None, true), "x").unwrap(),
            "admin"
        );
        // Lead token for its own profile (bare and per-tab labels).
        assert_eq!(
            authorize(&cfg, &caller(Some("lead"), false), "lead").unwrap(),
            "lead"
        );
        assert_eq!(
            authorize(&cfg, &caller(Some("lead:lead/0"), false), "lead").unwrap(),
            "lead"
        );
        // Lead token for another profile: refused.
        assert!(refused(authorize(
            &cfg,
            &caller(Some("lead"), false),
            "other"
        )));
        // A non-Lead label that slipped through confinement: refused.
        assert!(refused(authorize(
            &cfg,
            &caller(Some("phone"), false),
            "lead"
        )));
        // Plain (unconfined, non-admin) token: refused.
        assert!(refused(authorize(&cfg, &caller(None, false), "lead")));
        // No [lead] configured: a Lead token gets nothing.
        assert!(refused(authorize(
            &Config::default(),
            &caller(Some("lead"), false),
            "lead"
        )));
    }

    #[test]
    fn ordinary_read_caller_is_refused_before_loading_config() {
        let caller = caller(None, false);
        let mut loaded = false;
        let result = serve(
            &Config::default(),
            || {
                loaded = true;
                Ok(None)
            },
            &caller,
            "lead",
        );
        assert!(matches!(result, Err(ControlError::NoScope { .. })));
        assert!(!loaded, "unauthorized Read callers must not reload config");
    }

    /// `[lead] mcp_profile = profile`, one literal-env proxied server, and
    /// `[mcp_proxy.profiles] profile = [server]`.
    fn cfg_serving(profile: &str, server: &str) -> Config {
        let mut cfg = cfg_with_lead();
        if let Some(lead) = cfg.lead.as_mut() {
            lead.mcp_profile = profile.into();
        }
        // A bare string is a literal value: no keyring is touched.
        cfg.mcp_servers.insert(
            server.into(),
            serde_json::from_value(serde_json::json!({
                "command": ["true"],
                "env": { "K": format!("{server}-secret") },
                "proxy": { "tools": ["*"] },
            }))
            .unwrap(),
        );
        cfg.mcp_proxy.profiles =
            std::collections::BTreeMap::from([(profile.to_string(), vec![server.to_string()])]);
        cfg
    }

    #[test]
    fn profile_env_follows_a_reloaded_lead_profile_not_the_boot_snapshot() {
        // THE-3422: the daemon booted with `[lead] mcp_profile = "lead"`;
        // the config was since changed to "ops" and reloaded. The Lead must
        // be refused the old profile and served the new one.
        let boot = cfg_serving("lead", "old");
        let reloaded = cfg_serving("ops", "new");
        let lead = caller(Some("lead"), false);

        let old = serve(&boot, || Ok(Some(reloaded.clone())), &lead, "lead");
        assert!(
            matches!(old, Err(ControlError::NoScope { .. })),
            "the old profile must be refused after the reload: {old:?}"
        );

        let (kind, reply) =
            serve(&boot, || Ok(Some(reloaded.clone())), &lead, "ops").expect("new profile");
        assert_eq!(kind, "lead");
        let names: Vec<&str> = reply.servers.keys().map(String::as_str).collect();
        assert_eq!(names, ["new"], "resolved against the reloaded servers");
    }

    #[test]
    fn profile_env_returns_updated_env_for_the_same_profile() {
        let boot = cfg_serving("lead", "server");
        let mut reloaded = cfg_serving("lead", "server");
        reloaded
            .mcp_servers
            .get_mut("server")
            .unwrap()
            .env
            .insert("K".into(), "server-rotated-secret".into());
        let (kind, reply) = serve(
            &boot,
            || Ok(Some(reloaded)),
            &caller(Some("lead"), false),
            "lead",
        )
        .expect("same profile remains authorized");
        assert_eq!(kind, "lead");
        assert_eq!(reply.servers["server"].env["K"], "server-rotated-secret");
    }

    #[test]
    fn profile_env_refuses_when_the_config_reload_fails() {
        // A failed reload never falls back to the stale boot snapshot.
        let boot = cfg_serving("lead", "old");
        let result = serve(
            &boot,
            || Err("bad config".into()),
            &caller(Some("lead"), false),
            "lead",
        );
        assert!(matches!(result, Err(ControlError::Unavailable(_))));
    }

    #[test]
    fn profile_env_reload_failure_withholds_operator_diagnostics_from_the_lead() {
        let boot = cfg_serving("lead", "old");
        let detail = "configuration admission failed: config file: /home/test/thegn.toml: \
            unknown grant kind at mcp_servers.git.grants[0].kind";
        let unavailable = |caller: &ProfileEnvCaller| match serve(
            &boot,
            || Err(detail.into()),
            caller,
            "lead",
        ) {
            Err(ControlError::Unavailable(message)) => message,
            other => panic!("expected Unavailable, got {other:?}"),
        };

        let lead = unavailable(&caller(Some("lead"), false));
        assert!(
            !lead.contains("mcp_servers.git"),
            "the confined Lead must not learn unrelated config names: {lead}"
        );
        assert!(
            !lead.contains("/home/test/thegn.toml"),
            "the confined Lead must not learn the host config path: {lead}"
        );

        let admin = unavailable(&caller(None, true));
        assert!(
            admin.contains("mcp_servers.git"),
            "an admin keeps the operator diagnostic: {admin}"
        );
        assert!(
            admin.contains("/home/test/thegn.toml"),
            "an admin keeps the source path: {admin}"
        );
    }

    #[test]
    fn profile_env_without_a_config_source_uses_the_boot_snapshot() {
        // Unit-test processes have no admitted store and no legacy source.
        let boot = cfg_serving("lead", "old");
        let (kind, reply) =
            serve(&boot, || Ok(None), &caller(Some("lead"), false), "lead").expect("served");
        assert_eq!(kind, "lead");
        assert!(reply.servers.contains_key("old"));
    }

    #[test]
    fn lead_refusal_for_an_undeclared_profile_does_not_list_other_profiles() {
        // `[lead] mcp_profile = "lead"` is not declared; another profile is.
        let mut cfg = cfg_serving("ops", "todoist");
        if let Some(lead) = cfg.lead.as_mut() {
            lead.mcp_profile = "lead".into();
        }
        let message = |result: Result<_, ControlError>| match result {
            Err(ControlError::NotFound(message)) => message,
            other => panic!("expected NotFound, got {other:?}"),
        };

        let lead = message(serve(
            &cfg,
            || Ok(None),
            &caller(Some("lead"), false),
            "lead",
        ));
        assert!(lead.contains("\"lead\""), "names its own profile: {lead}");
        assert!(
            !lead.contains("ops"),
            "the confined Lead must not learn other profile names: {lead}"
        );

        // The operator keeps the full diagnostic.
        let admin = message(serve(&cfg, || Ok(None), &caller(None, true), "lead"));
        assert!(admin.contains("ops"), "admin sees known profiles: {admin}");
    }

    #[test]
    fn profile_env_rejects_invalid_profile_names() {
        assert!(validate_profile_name("lead").is_ok());
        for bad in ["", &"x".repeat(129)] {
            assert!(matches!(
                validate_profile_name(bad),
                Err(ControlError::InvalidArgument(_))
            ));
        }
    }

    #[test]
    fn profile_env_escapes_audit_name_and_preserves_admin_profile_lookup() {
        let profile = "lead\u{00ad}";
        assert_eq!(audit_profile_name(profile), r"lead\u{ad}");
        assert!(validate_profile_name(profile).is_ok());
        assert_eq!(
            authorize(&Config::default(), &caller(None, true), profile).unwrap(),
            "admin"
        );

        let server: thegn_core::mcp::config::McpServerConfig =
            serde_json::from_value(serde_json::json!({
                "command": ["true"],
                "env": { "K": "literal" },
                "proxy": { "tools": ["*"] },
            }))
            .unwrap();
        let mut cfg = Config::default();
        cfg.mcp_servers.insert("todoist".into(), server);
        cfg.mcp_proxy
            .profiles
            .insert(profile.into(), vec!["todoist".into()]);
        let reply = crate::mcp_proxy::resolve_profile_env(&cfg, profile).unwrap();
        assert_eq!(reply.env_for("todoist").unwrap()["K"], "literal");
    }
}
