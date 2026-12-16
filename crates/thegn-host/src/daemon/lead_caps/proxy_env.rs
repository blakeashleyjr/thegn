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
        profile = %profile,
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
    let fresh = current()
        .map_err(|error| ControlError::Unavailable(format!("configuration refused: {error}")))?;
    let cfg = match fresh {
        Some(fresh) => with_fresh_profile_sections(boot, fresh),
        None => boot.clone(),
    };
    let kind = authorize(&cfg, caller, profile)?;
    let reply = crate::mcp_proxy::resolve_profile_env(&cfg, profile)
        .map_err(|error| ControlError::NotFound(error.to_string()))?;
    Ok((kind, reply))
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
    tracing::info!(
        profile = %profile,
        lead = is_lead,
        "mcp_proxy.profile_env refused: the profile is bound to the Lead"
    );
    Err(ControlError::NoScope { need: Scope::Admin })
}

#[cfg(test)]
mod tests {
    use super::{authorize, serve, validate_profile_name};
    use thegn_core::config::Config;
    use thegn_core::control::{Scope, ScopeSet, TokenKind};
    use thegn_core::db::Db;
    use thegn_core::store::ControlStore;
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
    fn profile_env_without_a_config_source_uses_the_boot_snapshot() {
        // Unit-test processes have no admitted store and no legacy source.
        let boot = cfg_serving("lead", "old");
        let (kind, reply) =
            serve(&boot, || Ok(None), &caller(Some("lead"), false), "lead").expect("served");
        assert_eq!(kind, "lead");
        assert!(reply.servers.contains_key("old"));
    }

    #[test]

    fn pairing_code_cannot_redeem_a_token_that_reads_the_lead_profile_env() {
        let db = Db::open_memory().unwrap();
        let code = thegn_svc::control::auth::mint(
            TokenKind::PairingCode,
            ScopeSet::parse("read"),
            "",
            None,
            None,
            1_000,
        );
        db.put_pairing(&code.row).unwrap();

        let minted = thegn_svc::control::auth::redeem(&db, &code.token, "lead", false, 2_000)
            .unwrap()
            .expect("valid pairing code redeems");
        let ctx = thegn_svc::control::auth::verify(&db, &minted.token, 3_000)
            .expect("redeemed token verifies");
        let caller = ProfileEnvCaller {
            lead_label: ctx.lead_confined.then(|| ctx.label.clone()),
            admin: !ctx.lead_confined && ctx.scopes.allows(Scope::Admin),
        };

        assert!(refused(authorize(&cfg_with_lead(), &caller, "lead")));
    }

    #[test]
    fn legacy_code_derived_lead_token_cannot_read_lead_profile_env() {
        let db = Db::open_memory().unwrap();
        let code = thegn_svc::control::auth::mint(
            TokenKind::PairingCode,
            ScopeSet::parse("read"),
            "",
            None,
            None,
            1_000,
        );
        db.put_pairing(&code.row).unwrap();

        // Model a pre-upgrade approved token row: the label was not rewritten,
        // but its parent records that it came from pairing-code redemption.
        let legacy = thegn_svc::control::auth::mint(
            TokenKind::Control,
            ScopeSet::parse("read"),
            "lead",
            Some(&code.row.pairing_id),
            None,
            2_000,
        );
        db.put_pairing(&legacy.row).unwrap();

        assert!(thegn_svc::control::auth::verify(&db, &legacy.token, 3_000).is_none());
        assert!(refused(authorize(
            &cfg_with_lead(),
            &caller(None, false),
            "lead"
        )));

        // Host-minted Lead credentials have no parent and remain authorized.
        let direct = thegn_svc::control::auth::mint(
            TokenKind::Control,
            ScopeSet::parse("read"),
            "lead",
            None,
            None,
            2_000,
        );
        db.put_pairing(&direct.row).unwrap();
        let ctx = thegn_svc::control::auth::verify(&db, &direct.token, 3_000)
            .expect("directly minted Lead token verifies");
        assert!(ctx.lead_confined);
        let direct_caller = caller(Some(&ctx.label), false);
        assert_eq!(
            authorize(&cfg_with_lead(), &direct_caller, "lead").unwrap(),
            "lead"
        );
    }

    #[test]
    fn profile_env_rejects_invalid_profile_names() {
        assert!(validate_profile_name("lead").is_ok());
        for bad in ["", "lead\nforged line", &"x".repeat(129)] {
            assert!(matches!(
                validate_profile_name(bad),
                Err(ControlError::InvalidArgument(_))
            ));
        }
    }
}
