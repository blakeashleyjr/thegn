//! Host-side trust-on-first-use for a repo `.thegn.*` overlay's sandbox
//! requests. The core clamp ([`thegn_core::config_resolve`]) decides *what*
//! a repo may request within the trusted bounds; this module supplies the
//! persisted approvals from the DB, resolves the effective environment with
//! them, and surfaces denials + pending requests to the user (a log line always,
//! plus one deduped notification per repo request-set).
//!
//! Approving a pending request is a deliberate, out-of-band act:
//! `thegn repo-trust --approve <id>` (see `cmd::repos`). Until then the
//! request is simply not applied — the worktree still opens.

use std::path::Path;

use thegn_core::config::{Config, SandboxConfig, SandboxProfile};
use thegn_core::config_resolve::{Approvals, ClampEvent, GatedRequest, summarize_events};
use thegn_core::db::Db;
use thegn_core::devcontainer::{self, ImageSource, SubstCtx};
use thegn_core::devcontainer_overlay;
use thegn_core::devcontainer_select;
use thegn_core::env::Environment;
use thegn_core::remote::GitLoc;
use thegn_core::sandbox_pin::EnvSelection;
use thegn_core::store::{NotificationStore, RepoTrustStore, WorkspaceStore, ZoneStore};

/// Notification kind for a clamped/pending repo overlay request.
pub(crate) const CLAMP_KIND: &str = "repo_config_trust";

#[derive(Debug, Clone)]
pub(crate) struct TrustedEnvironment {
    pub environment: Environment,
    pub devcontainer: Option<TrustedDevcontainer>,
    /// The per-worktree isolation pin this resolution honoured: the DB pin,
    /// or an explicit caller-supplied profile. `None` when the worktree
    /// inherits its profile. The launch path refuses a disabled sandbox for
    /// a sealed pin, so it needs the MERGED pin — the caller's argument alone
    /// (usually `profile: None`) cannot answer that.
    pub pin: Option<SandboxProfile>,
}

#[derive(Debug, Clone)]
pub(crate) struct TrustedDevcontainer {
    pub config_path: std::path::PathBuf,
    pub config_identity: thegn_core::devcontainer_select::SelectedIdentity,
    /// Digest of the parsed config content. The provider rechecks this before
    /// every use so a later repo-file replacement cannot bypass this trust
    /// decision while preserving config-relative path resolution.
    pub config_digest: [u8; 32],
    /// Exact bytes parsed and trust-gated. The provider runs against a
    /// snapshot of these bytes, never a later reopen of the repository path.
    pub config_content: Vec<u8>,
    pub provider_eligible: bool,
}

/// The approvals a repo currently has (from the `repo_trust` table). Empty
/// (fail-closed) on any DB error.
pub(crate) fn approvals_for(db: &Db, repo_root: &str) -> Approvals {
    Approvals::from_canonical(approved_canonical_for(db, repo_root))
}

fn approved_canonical_for(db: &Db, repo_root: &str) -> Vec<String> {
    approved_canonical_from(db.repo_trust_approved(repo_root), repo_root)
}

fn approved_canonical_from(result: anyhow::Result<Vec<String>>, repo_root: &str) -> Vec<String> {
    match result {
        Ok(list) => list,
        Err(e) => {
            tracing::warn!(
                target: "thegn::config_trust",
                repo = %repo_root,
                error = %e,
                "repo_trust read failed; deny-all"
            );
            Vec::new()
        }
    }
}

/// Resolve the same effective environment used by pane launch for a registered
/// worktree. Read-only status/provisioning callers must not stop at the base
/// repo sandbox: doing so drops the workspace/worktree env selection and its
/// `[env.<name>.sandbox]` overlay. A failed location or selection read is an
/// error; isolation and environment selections both fail closed. `db: None`
/// performs no reads.
pub(crate) fn effective_environment_for_worktree(
    cfg: &Config,
    db: Option<&Db>,
    repo_root: &Path,
    worktree: &Path,
    location: Option<&str>,
    approvals: &Approvals,
) -> anyhow::Result<Environment> {
    let worktree_s = worktree.to_string_lossy();
    let repo_s = repo_root.to_string_lossy();
    let location_read = match (location, db) {
        (Some(location), _) => Ok(Some(location.to_string())),
        (None, Some(db)) => db.location_for(&worktree_s),
        (None, None) => Ok(None),
    };
    let selection_read = match db {
        Some(db) => db.effective_env_selection(&worktree_s, &repo_s),
        None => Ok(EnvSelection::none()),
    };
    environment_from_reads(
        cfg,
        repo_root,
        worktree,
        location_read,
        selection_read,
        approvals,
    )
}

/// Resolve from already-performed reads; any failed read is an error.
fn environment_from_reads(
    cfg: &Config,
    repo_root: &Path,
    worktree: &Path,
    location: anyhow::Result<Option<String>>,
    selected: anyhow::Result<EnvSelection>,
    approvals: &Approvals,
) -> anyhow::Result<Environment> {
    use anyhow::Context;
    let location = location.context("the worktree's recorded location could not be read")?;
    let selected = match selected {
        Ok(selected) => selected,
        Err(error) => {
            return Err(unreadable_worktree_isolation(
                &worktree.to_string_lossy(),
                &error,
            ));
        }
    };
    let loc = GitLoc::from_db(&worktree.to_string_lossy(), location.as_deref());
    Ok(cfg
        .resolve_env_with(repo_root, &loc, worktree, &selected, approvals)
        .0)
}

/// Resolve the effective [`Environment`] for a worktree honouring persisted
/// trust-on-first-use approvals, and surface anything the clamp denied or gated.
/// A DB or selection read failure is a typed halt: the isolation pin cannot be
/// safely inferred when its storage is unreadable.
pub(crate) fn resolve_env_trusted(
    cfg: &Config,
    repo_root: &Path,
    loc: &GitLoc,
    worktree: &str,
    selected_env: &EnvSelection,
    db: Option<&Db>,
) -> anyhow::Result<TrustedEnvironment> {
    // Share the caller's already-open handle when it has one (a launch resolves
    // its whole spec through a single handle); only a caller without one pays
    // for the open here.
    let opened;
    let db = match db {
        Some(db) => db,
        None => {
            opened = Db::open().map_err(|error| unreadable_worktree_isolation(worktree, &error))?;
            &opened
        }
    };
    let root_s = repo_root.to_string_lossy().to_string();
    let worktree_selection = db
        .effective_env_selection(worktree, &root_s)
        .map_err(|error| unreadable_worktree_isolation(worktree, &error))?;
    let worktree_selection = EnvSelection {
        name: selected_env.name.clone().or(worktree_selection.name),
        profile: selected_env.profile.or(worktree_selection.profile),
    };
    let pin = worktree_selection.profile;
    let approved_canonical = approved_canonical_for(db, &root_s);
    let approvals = Approvals::from_canonical(approved_canonical.clone());
    let (mut env, resolved) = cfg.resolve_env_with(
        repo_root,
        loc,
        Path::new(worktree),
        &worktree_selection,
        &approvals,
    );
    let mut pending = resolved.pending.clone();
    if let Some(request) = crate::mise_provider::pending_request_for_target(
        cfg,
        worktree,
        repo_root,
        loc,
        &approved_canonical,
        false,
    ) {
        pending.push(request);
    }
    surface(db, &root_s, worktree, &resolved.events, &pending);
    // Fold a repo `devcontainer.json` onto the resolved sandbox, trust-gated
    // exactly like the `.thegn.toml` overlay above. The worktree is bind-
    // mounted at its real path, so the devcontainer's workspace folder is that
    // same path. No-op without a devcontainer.json.
    let devcontainer = if env.allows_devcontainer() {
        overlay_devcontainer(cfg, db, &approvals, repo_root, worktree, &mut env.sandbox)
    } else {
        None
    };
    apply_zone(db, cfg, worktree, &mut env)
        .map_err(|error| unreadable_worktree_isolation(worktree, &error))?;
    Ok(TrustedEnvironment {
        environment: env,
        devcontainer,
        pin,
    })
}

fn unreadable_worktree_isolation(worktree: &str, error: &anyhow::Error) -> anyhow::Error {
    crate::agent::worktree_isolation_read_failure(worktree, error)
}

/// A [`SubstCtx`] for a worktree that thegn bind-mounts at its **real path**
/// (the local-sandbox invariant): the host and in-container workspace folders
/// are the same path, so devcontainer `${localWorkspaceFolder}` and
/// `${containerWorkspaceFolder}` both resolve to `worktree`.
fn subst_ctx<'a>(
    worktree: &str,
    local_env: &'a dyn Fn(&str) -> Option<String>,
    container_env: &'a dyn Fn(&str) -> Option<String>,
) -> SubstCtx<'a> {
    let wt = worktree.to_string();
    SubstCtx {
        local_workspace_folder: wt.clone(),
        container_workspace_folder: wt,
        local_env,
        container_env,
    }
}

/// Overlay a repo's `devcontainer.json` onto the resolved sandbox, trust-gated.
/// Mutates `sb` (image/build/compose/mounts/ports/env/init_script/prepare),
/// logs any warnings, and surfaces pending `devcontainer.*` approvals the same
/// way a `.thegn.toml` overlay does. No-op when there's no devcontainer.json.
///
/// Uses the caller's DB handle and the approvals it already read, so a launch
/// neither reopens the state DB nor re-queries `repo_trust`, and the pending
/// notification lands in the same (profile's) DB as the overlay's.
fn overlay_devcontainer(
    cfg: &Config,
    db: &Db,
    approvals: &Approvals,
    repo_root: &Path,
    worktree: &str,
    sb: &mut SandboxConfig,
) -> Option<TrustedDevcontainer> {
    if sb.devcontainer == thegn_core::config::DevcontainerMode::Off {
        return None;
    }
    let selected = devcontainer_select::select_and_parse(
        Path::new(worktree),
        Some(&cfg.repo_devcontainer_selector(repo_root)),
    );
    if selected.candidates.is_empty() {
        return None;
    }
    let dc = match selected.config.as_ref() {
        Some(dc) => dc,
        None => {
            if let Some(error) = selected.error.as_ref() {
                tracing::warn!(target: "thegn::config_trust", "devcontainer.json ignored: {error}");
            }
            return None;
        }
    };
    let config_identity = selected.identity.clone()?;
    let root_s = repo_root.to_string_lossy().to_string();
    // A user-pinned source is authoritative. The provider consumes the raw
    // devcontainer file and cannot reproduce that image/build/compose choice,
    // so retain the native OCI path rather than silently replacing it.
    let user_source_pinned = !sb.image.is_empty() || sb.build.is_some() || sb.compose.is_some();
    let allowed = sb.env_passthrough.clone();
    let firewall = thegn_core::profile::CredentialFirewall::active();
    let local_env = |key: &str| {
        local_env_admitted(&allowed, key, |name| firewall.admits(name))
            .then(|| thegn_core::secret_env::var(key))
            .flatten()
    };
    let allow_local_env =
        |key: &str| local_env_admitted(&allowed, key, |name| firewall.admits(name));
    let container_env = |key: &str| dc.container_env.get(key).cloned();
    let ctx = subst_ctx(worktree, &local_env, &container_env);
    let outcome = devcontainer_overlay::apply_gated_with_policy(
        dc,
        sb,
        &ctx,
        worktree,
        approvals,
        &allow_local_env,
    );
    for w in &outcome.warnings {
        tracing::warn!(target: "thegn::config_trust", "{w}");
    }
    surface(db, &root_s, worktree, &[], &outcome.pending);
    for key in &outcome.substitution.blocked_local_env {
        tracing::warn!(
            target: "thegn::config_trust",
            "devcontainer: localEnv:{key} blocked (not in sandbox.env_passthrough or not shared with this profile)"
        );
    }
    let source_present = match &dc.source {
        ImageSource::Image(image) => !image.is_empty(),
        ImageSource::Build(_) => true,
        // The CLI may invoke a standalone docker-compose binary whose daemon
        // selection can diverge from host inspection and cleanup commands.
        ImageSource::Compose(_) => false,
    };
    let inventory = devcontainer::recognized_unapplied(dc);
    // The CLI consumes the original repo file, so it is only safe when every
    // execution-affecting key is in the applied subset. Otherwise refused,
    // reserved, or unknown keys could reach the vendor process despite the
    // core overlay correctly dropping them on the OCI fallback path.
    let provider_eligible = source_present
        && !user_source_pinned
        && outcome.pending.is_empty()
        && outcome.substitution.blocked_local_env.is_empty()
        && outcome.raw_cli_mount_eligibility.is_eligible()
        && inventory.refused.is_empty()
        && inventory.reserved.is_empty()
        && inventory.unknown.is_empty()
        // The CLI receives the original config, so a protected mount refused
        // by the native overlay must also keep this config off the CLI path.
        && !outcome.warnings.iter().any(|warning| warning.starts_with("refused:"));
    let config_path = selected.selected.unwrap_or_default();
    let Some(config_content) = selected.raw_content.as_ref() else {
        tracing::warn!(
            target: "thegn::config_trust",
            path = %config_path.display(),
            "selected devcontainer config has no parsed source snapshot"
        );
        return None;
    };
    let config_digest = match crate::devcontainer_provider::config_digest(&config_path) {
        Ok(digest) => digest,
        Err(error) => {
            tracing::warn!(
                target: "thegn::config_trust",
                path = %config_path.display(),
                "devcontainer config could not be verified: {error}"
            );
            return None;
        }
    };
    Some(TrustedDevcontainer {
        config_path,
        config_identity,
        config_digest,
        config_content: config_content.as_bytes().to_vec(),
        provider_eligible,
    })
}

/// The trust-gated devcontainer one-time lifecycle steps
/// (`onCreate`/`updateContent`/`postCreate`) for the provisioner to append
/// after `envplan::plan`. Empty when there's no devcontainer.json or the
/// lifecycle category isn't approved.
pub(crate) fn devcontainer_lifecycle_steps(
    repo_root: &Path,
    worktree: &str,
    workdir: &str,
) -> Vec<thegn_core::envplan::ProvisionStep> {
    let cfg = crate::hydrate::load_hydration_config();
    let Ok(db) = Db::open() else {
        return Vec::new();
    };
    let approvals = approvals_for(&db, &repo_root.to_string_lossy());
    let env = match effective_environment_for_worktree(
        &cfg,
        Some(&db),
        repo_root,
        Path::new(worktree),
        None,
        &approvals,
    ) {
        Ok(env) => env,
        Err(error) => {
            crate::launch_notice::post(
                worktree,
                &format!("devcontainer lifecycle steps skipped: {error:#}"),
            );
            thegn_core::msg::warn(&format!(
                "devcontainer lifecycle steps skipped for {worktree}: {error:#}"
            ));
            return Vec::new();
        }
    };
    if !env.allows_devcontainer() {
        return Vec::new();
    }
    let sb = env.sandbox;
    let selector = cfg.repo_devcontainer_selector(repo_root);
    let selected = devcontainer_select::select_and_parse(Path::new(worktree), Some(&selector));
    let Some(dc) = selected.config else {
        return Vec::new();
    };
    let allowed = sb.env_passthrough.clone();
    let firewall = thegn_core::profile::CredentialFirewall::active();
    let local_env = |key: &str| {
        local_env_admitted(&allowed, key, |name| firewall.admits(name))
            .then(|| thegn_core::secret_env::var(key))
            .flatten()
    };
    let container_env = |key: &str| dc.container_env.get(key).cloned();
    let ctx = subst_ctx(worktree, &local_env, &container_env);
    devcontainer_overlay::gated_steps(&dc, workdir, &ctx, &approvals)
}

/// The trust-gated devcontainer feature-install steps (run after the toolchain,
/// before lifecycle commands). Empty without a devcontainer.json, without
/// `features`, or until the `devcontainer.features` category is approved.
pub(crate) fn devcontainer_feature_steps(
    repo_root: &Path,
    worktree: &str,
) -> Vec<thegn_core::envplan::ProvisionStep> {
    let cfg = crate::hydrate::load_hydration_config();
    let Ok(db) = Db::open() else {
        return Vec::new();
    };
    let approvals = approvals_for(&db, &repo_root.to_string_lossy());
    let env = match effective_environment_for_worktree(
        &cfg,
        Some(&db),
        repo_root,
        Path::new(worktree),
        None,
        &approvals,
    ) {
        Ok(env) => env,
        Err(error) => {
            crate::launch_notice::post(
                worktree,
                &format!("devcontainer feature steps skipped: {error:#}"),
            );
            thegn_core::msg::warn(&format!(
                "devcontainer feature steps skipped for {worktree}: {error:#}"
            ));
            return Vec::new();
        }
    };
    if !env.allows_devcontainer() {
        return Vec::new();
    }
    let selector = cfg.repo_devcontainer_selector(repo_root);
    let selected = devcontainer_select::select_and_parse(Path::new(worktree), Some(&selector));
    let Some(dc) = selected.config else {
        return Vec::new();
    };
    let remote_user = dc.remote_user.as_deref().unwrap_or("root");
    devcontainer_overlay::gated_feature_steps(&dc, remote_user, &approvals)
}

/// Apply the worktree's zone ceilings (egress intersect, block union, sandbox
/// floor) to the resolved sandbox, and surface any egress entries the zone
/// dropped. No-op for an unzoned worktree or a zone with no `[zone.<name>]`
/// policy. Membership is DB-tracked (never path-inferred). See [`thegn_core::zone`].
///
/// An unreadable membership is an error, not "unzoned": the zone is a ceiling
/// and a floor, so silently skipping it would hand a zoned worktree more
/// egress and a weaker sandbox than its zone allows. With no `[zone.*]`
/// policy configured nothing could apply, so the read is skipped.
pub(crate) fn apply_zone(
    db: &Db,
    cfg: &Config,
    worktree: &str,
    env: &mut Environment,
) -> anyhow::Result<()> {
    use anyhow::Context;
    if cfg.zone.is_empty() {
        return Ok(());
    }
    let Some(zrow) = db
        .zone_of_worktree(worktree)
        .with_context(|| format!("thegn cannot read the zone membership of {worktree}"))?
    else {
        return Ok(());
    };
    let Some(zc) = cfg.zone.get(&zrow.name) else {
        return Ok(());
    };
    let dropped = thegn_core::zone::apply_zone_ceilings(&mut env.sandbox, &zrow.name, zc);
    for d in &dropped {
        tracing::warn!(
            target: "thegn::config_trust", zone = %d.zone,
            "egress {} dropped by zone ceiling", d.entry
        );
    }
    if !dropped.is_empty() {
        let msg = format!(
            "zone '{}' egress ceiling dropped {} destination(s) for this worktree",
            zrow.name,
            dropped.len()
        );
        let issue = format!("zone-egress:{}:{}", zrow.name, dropped.len());
        if !db.has_notification("zone_egress", &issue).unwrap_or(false) {
            let _ = crate::automation_events::emit(db, "zone_egress", &issue, &msg, worktree); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
        }
    }
    Ok(())
}

/// Log every clamp event + pending request, and record one deduped notification
/// per repo request-set so a dropped/blocked repo request is never silent.
fn surface(
    db: &Db,
    repo_root: &str,
    worktree: &str,
    events: &[ClampEvent],
    pending: &[GatedRequest],
) {
    for line in summarize_events(events) {
        tracing::warn!(target: "thegn::config_trust", "{line}");
    }
    for gr in pending {
        tracing::warn!(
            target: "thegn::config_trust", key = %gr.key,
            "repo overlay requests approval: {} ({})",
            gr.summary, thegn_core::repo_trust::request_id(&gr.canonical())
        );
    }
    if events.is_empty() && pending.is_empty() {
        return;
    }
    // Dedup key: a stable digest of the (denied, pending) request-set for this
    // repo, so re-launches don't re-notify until the set changes.
    let mut sig: Vec<String> = events.iter().map(|e| format!("d:{}", e.key)).collect();
    sig.extend(pending.iter().map(|p| format!("p:{}", p.canonical())));
    sig.sort();
    let issue_id = format!(
        "repo-trust:{}",
        thegn_core::repo_trust::request_id(&sig.join("\n"))
    );
    // Skip if we already recorded this exact set.
    if db.has_notification(CLAMP_KIND, &issue_id).unwrap_or(false) {
        return;
    }
    let denied = events.len();
    let need = pending.len();
    let msg = format!(
        "{}'s .thegn config: {denied} request(s) denied, {need} awaiting approval. \
         Review with `thegn repo-trust`.",
        Path::new(repo_root)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| repo_root.to_string())
    );
    let _ = crate::automation_events::emit(db, CLAMP_KIND, &issue_id, &msg, worktree); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
}

fn local_env_admitted(
    allowed: &[String],
    key: &str,
    firewall_admits: impl Fn(&str) -> bool,
) -> bool {
    allowed.iter().any(|allowed_key| allowed_key == key) && firewall_admits(key)
}

#[cfg(test)]
mod tests {
    use super::{
        apply_zone, devcontainer_overlay, environment_from_reads, local_env_admitted,
        resolve_env_trusted, subst_ctx, surface,
    };
    use thegn_core::config::SandboxConfig;
    use thegn_core::config_resolve::Approvals;
    use thegn_core::sandbox_pin::EnvSelection;

    #[test]
    fn native_overlay_substitutes_declared_and_missing_container_env_values() {
        let dc = thegn_core::devcontainer::parse(
            r#"{"containerEnv":{"COLOR":"red"},"remoteEnv":{
                "DECLARED":"${containerEnv:COLOR:blue}",
                "MISSING":"${containerEnv:MISSING:blue}"
            }}"#,
        )
        .unwrap();
        let local_env = |_: &str| None;
        let container_env = |key: &str| dc.container_env.get(key).cloned();
        let ctx = subst_ctx("/work/example", &local_env, &container_env);
        let mut sandbox = SandboxConfig::default();
        let result = devcontainer_overlay::apply_gated_with_policy(
            &dc,
            &mut sandbox,
            &ctx,
            "/work/example",
            &Approvals::deny_all(),
            &|_| true,
        );

        assert!(result.warnings.is_empty(), "{:?}", result.warnings);
        assert!(sandbox.init_script.contains("export DECLARED=red"));
        assert!(sandbox.init_script.contains("export MISSING=blue"));
    }

    #[test]
    fn shared_checkout_uses_target_profile_approval_and_named_identity() {
        use thegn_core::store::RepoTrustStore;

        let shared = tempfile::tempdir().unwrap();
        let source_profile = tempfile::tempdir().unwrap();
        let target_profile = tempfile::tempdir().unwrap();
        std::fs::write(
            shared.path().join(".thegn.toml"),
            "[sandbox]\nmounts = [\"/source-data\"]\n",
        )
        .unwrap();
        let source_git_config = source_profile.path().join("identity/gitconfig");
        let target_git_config = target_profile.path().join("identity/gitconfig");
        let config_text = format!(
            "[profiles.work]\nidentity = \"work-id\"\n\
             [profiles.personal]\nidentity = \"personal-id\"\n\
             [identities.work-id.git]\nconfig = {:?}\n\
             [identities.personal-id.git]\nconfig = {:?}\n",
            source_git_config.to_string_lossy(),
            target_git_config.to_string_lossy(),
        );
        let cfg: thegn_core::config::Config = toml::from_str(&config_text).unwrap();

        let source_db =
            thegn_core::db::Db::open_at(&source_profile.path().join("thegn.db")).unwrap();
        let target_db =
            thegn_core::db::Db::open_at(&target_profile.path().join("thegn.db")).unwrap();
        let shared_path = shared.path().to_string_lossy().into_owned();
        let source_vars = [
            ("THEGN_SESSION", shared_path.as_str()),
            ("GH_TOKEN", "source-token"),
            ("GITHUB_TOKEN", "source-token"),
            ("GIT_CONFIG_GLOBAL", "/source-profile/gitconfig"),
            ("SSH_AUTH_SOCK", "/tmp/source-agent.sock"),
        ];
        let clear = thegn_core::profile::switch_env_vars_to_clear(
            source_vars.iter().map(|(name, _)| (*name).to_string()),
        );
        let mut child = std::process::Command::new("thegn");
        for (name, value) in source_vars {
            child.env(name, value);
        }
        for name in clear {
            child.env_remove(name);
        }
        for (name, _) in source_vars {
            assert!(child.get_envs().any(|(child_name, value)| {
                child_name == std::ffi::OsStr::new(name) && value.is_none()
            }));
        }

        source_db
            .repo_trust_decide(
                &shared_path,
                "source-approval",
                r#"{"key":"sandbox.mounts","value":"/source-data"}"#,
                "approved",
                1,
            )
            .unwrap();
        target_db
            .repo_trust_decide(
                &shared_path,
                "target-different-approval",
                r#"{"key":"sandbox.mounts","value":"/target-data"}"#,
                "approved",
                1,
            )
            .unwrap();

        let source_environment = super::effective_environment_for_worktree(
            &cfg,
            Some(&source_db),
            shared.path(),
            shared.path(),
            None,
            &super::approvals_for(&source_db, &shared_path),
        )
        .unwrap();
        let target_environment = super::effective_environment_for_worktree(
            &cfg,
            Some(&target_db),
            shared.path(),
            shared.path(),
            None,
            &super::approvals_for(&target_db, &shared_path),
        )
        .unwrap();

        assert!(
            source_environment
                .sandbox
                .mounts
                .iter()
                .any(|mount| mount == "/source-data")
        );
        assert!(
            !target_environment
                .sandbox
                .mounts
                .iter()
                .any(|mount| mount == "/source-data")
        );
        let source_identity = thegn_core::identity::resolve(&cfg, &cfg.profiles["work"].identity)
            .expect("source profile has its named identity");
        let target_identity =
            thegn_core::identity::resolve(&cfg, &cfg.profiles["personal"].identity)
                .expect("target profile has its named identity");
        assert_eq!(
            thegn_core::identity::resolved(source_identity)
                .git_config
                .as_deref(),
            Some(source_git_config.to_string_lossy().as_ref())
        );
        assert_eq!(
            thegn_core::identity::resolved(target_identity)
                .git_config
                .as_deref(),
            Some(target_git_config.to_string_lossy().as_ref())
        );
        let target_credentials = thegn_core::profile::credential_env(target_profile.path(), None);
        assert!(target_credentials.iter().any(|(name, value)| {
            *name == "GIT_CONFIG_GLOBAL"
                && value.as_deref()
                    == Some(
                        target_profile
                            .path()
                            .join("config/git/config")
                            .to_string_lossy()
                            .as_ref(),
                    )
        }));
    }

    #[test]
    fn environment_from_reads_refuses_an_unreadable_selection() {
        let root = tempfile::tempdir().unwrap();
        let cfg = thegn_core::config::Config {
            env: std::collections::BTreeMap::from([(
                "box".into(),
                thegn_core::config::EnvConfig {
                    placement: thegn_core::config::PlacementMode::Local,
                    ..thegn_core::config::EnvConfig::default()
                },
            )]),
            ..thegn_core::config::Config::default()
        };
        let error = environment_from_reads(
            &cfg,
            root.path(),
            root.path(),
            Ok(None),
            Err(anyhow::anyhow!("database is locked")),
            &thegn_core::config_resolve::Approvals::deny_all(),
        )
        .unwrap_err();

        // The error is `WorktreeIsolationReadFailure` wrapping the halt;
        // `downcast_ref` does not follow `source()`, so walk the chain.
        let halt = crate::handlers::provision::sandbox_halt_in(&error)
            .expect("unreadable selection is a typed launch halt");
        let message = halt.to_string();
        assert!(message.contains("thegn cannot read this worktree's isolation setting"));
        assert!(message.contains("thegn doctor"));
        assert!(message.contains("database is locked"));
    }

    #[test]
    fn environment_from_reads_refuses_an_unreadable_pin_even_without_named_envs() {
        let root = tempfile::tempdir().unwrap();
        let error = environment_from_reads(
            &thegn_core::config::Config::default(),
            root.path(),
            root.path(),
            Ok(None),
            Err(anyhow::anyhow!("database is locked")),
            &thegn_core::config_resolve::Approvals::deny_all(),
        )
        .unwrap_err();
        let halt = crate::handlers::provision::sandbox_halt_in(&error)
            .expect("unreadable isolation pin is a typed launch halt");
        assert!(
            halt.reason
                .contains("thegn cannot read this worktree's isolation setting")
        );
    }

    #[test]
    fn environment_from_reads_refuses_an_unreadable_location() {
        let root = tempfile::tempdir().unwrap();
        let error = environment_from_reads(
            &thegn_core::config::Config::default(),
            root.path(),
            root.path(),
            Err(anyhow::anyhow!("disk I/O error")),
            Ok(EnvSelection::none()),
            &thegn_core::config_resolve::Approvals::deny_all(),
        )
        .unwrap_err();

        let message = format!("{error:#}");
        assert!(message.contains("recorded location could not be read"));
        assert!(message.contains("disk I/O error"));
    }

    #[test]
    fn environment_from_reads_resolves_a_read_selection() {
        let root = tempfile::tempdir().unwrap();
        let cfg = thegn_core::config::Config {
            env: std::collections::BTreeMap::from([(
                "box".into(),
                thegn_core::config::EnvConfig {
                    placement: thegn_core::config::PlacementMode::Local,
                    ..thegn_core::config::EnvConfig::default()
                },
            )]),
            ..thegn_core::config::Config::default()
        };
        let environment = environment_from_reads(
            &cfg,
            root.path(),
            root.path(),
            Ok(None),
            Ok(EnvSelection::named("box")),
            &thegn_core::config_resolve::Approvals::deny_all(),
        )
        .unwrap();

        assert_eq!(environment.name, "box");
    }

    fn zoned_config() -> thegn_core::config::Config {
        thegn_core::config::Config {
            zone: std::collections::BTreeMap::from([(
                "corp".into(),
                thegn_core::zone::ZoneConfig {
                    network_allow: vec!["corp.example".into()],
                    ..Default::default()
                },
            )]),
            ..thegn_core::config::Config::default()
        }
    }

    fn plain_env(
        cfg: &thegn_core::config::Config,
        root: &std::path::Path,
    ) -> thegn_core::env::Environment {
        environment_from_reads(
            cfg,
            root,
            root,
            Ok(None),
            Ok(EnvSelection::none()),
            &thegn_core::config_resolve::Approvals::deny_all(),
        )
        .unwrap()
    }

    #[test]
    fn apply_zone_refuses_an_unreadable_zone_membership() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("thegn.db");
        let db = thegn_core::db::Db::open_at(&path).unwrap();
        // Break the membership read the way a damaged state DB would.
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch("ALTER TABLE zones RENAME TO zones_unreadable;")
            .unwrap();
        let cfg = zoned_config();
        let mut env = plain_env(&cfg, dir.path());
        env.sandbox.network_allow = vec!["anywhere.example".into()];

        let error = super::apply_zone(&db, &cfg, "/wt/zoned", &mut env)
            .expect_err("an unreadable zone membership must not read as unzoned");
        assert!(format!("{error:#}").contains("zone membership"));
        assert_eq!(env.sandbox.network_allow, vec!["anywhere.example"]);
    }

    #[test]
    fn apply_zone_without_zone_policy_skips_the_membership_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("thegn.db");
        let db = thegn_core::db::Db::open_at(&path).unwrap();
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch("ALTER TABLE zones RENAME TO zones_unreadable;")
            .unwrap();
        let cfg = thegn_core::config::Config::default();
        let mut env = plain_env(&cfg, dir.path());
        super::apply_zone(&db, &cfg, "/wt/plain", &mut env)
            .expect("no [zone.*] policy means nothing to read");
    }

    #[test]
    fn named_profile_does_not_substitute_unshared_credential() {
        let allowed = vec!["ANTHROPIC_API_KEY".to_owned(), "SSH_AUTH_SOCK".to_owned()];
        let named_profile_admits = |key: &str| {
            key.starts_with("LC_") || key.starts_with("THEGN_") || key == "SSH_AUTH_SOCK"
        };

        assert!(!local_env_admitted(
            &allowed,
            "ANTHROPIC_API_KEY",
            named_profile_admits
        ));
        assert!(local_env_admitted(
            &allowed,
            "SSH_AUTH_SOCK",
            named_profile_admits
        ));
    }

    #[test]
    fn repo_trust_dedup_finds_an_old_source_after_newer_notifications() {
        use thegn_core::store::NotificationStore;

        let db = thegn_core::db::Db::open_memory().unwrap();
        let pending = [thegn_core::config_resolve::GatedRequest {
            key: "sandbox.network".into(),
            value: serde_json::json!("host"),
            summary: "network access".into(),
        }];
        surface(&db, "/repo", "/worktree", &[], &pending);
        for index in 0..205 {
            db.put_notification("other", &format!("newer-{index}"), "newer", "/worktree")
                .unwrap();
        }

        surface(&db, "/repo", "/worktree", &[], &pending);

        let notes = db.get_all_notifications(usize::MAX).unwrap();
        let trust_notes = notes
            .iter()
            .filter(|note| note.source_ref.starts_with("repo-trust:"))
            .count();
        assert_eq!(trust_notes, 1);
    }

    #[test]
    fn zone_egress_dedup_finds_an_old_source_after_newer_notifications() {
        use thegn_core::store::{NotificationStore, WorkspaceStore, ZoneStore};

        let db = thegn_core::db::Db::open_memory().unwrap();
        let zone_id = db.create_zone("restricted", 1).unwrap();
        db.put_workspace("/repo", "repo", "repo").unwrap();
        db.assign_workspace_zone("/repo", Some(zone_id)).unwrap();
        let cfg = thegn_core::config::Config {
            zone: std::collections::BTreeMap::from([(
                "restricted".into(),
                thegn_core::zone::ZoneConfig {
                    network_allow: vec!["allowed.example".into()],
                    ..Default::default()
                },
            )]),
            ..thegn_core::config::Config::default()
        };
        let mut env = thegn_core::env::Environment {
            name: "default".into(),
            placement: thegn_core::placement::Placement::Local,
            sandbox: SandboxConfig {
                network_allow: vec!["blocked.example".into()],
                ..Default::default()
            },
            data: thegn_core::config::DataMode::LocalExec,
            unresolved_selection: false,
        };
        apply_zone(&db, &cfg, "/repo", &mut env).unwrap();
        for index in 0..205 {
            db.put_notification("other", &format!("newer-{index}"), "newer", "/repo")
                .unwrap();
        }

        env.sandbox.network_allow = vec!["blocked.example".into()];
        apply_zone(&db, &cfg, "/repo", &mut env).unwrap();

        let notes = db.get_all_notifications(usize::MAX).unwrap();
        let zone_notes = notes
            .iter()
            .filter(|note| note.source_ref.starts_with("zone-egress:"))
            .count();
        assert_eq!(zone_notes, 1);
    }

    #[test]
    fn devcontainer_overlay_reuses_the_callers_db_handle() {
        use thegn_core::store::NotificationStore;

        // The default state DB is isolated (and empty): before the fix the
        // devcontainer overlay reopened it, so its pending notification landed
        // there instead of in the handle the launch passed in.
        let state = crate::testenv::IsolatedState::new();
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".devcontainer")).unwrap();
        std::fs::write(
            root.path().join(".devcontainer/devcontainer.json"),
            r#"{"image":"node:20","forwardPorts":[3000]}"#,
        )
        .unwrap();
        let mut cfg = thegn_core::config::Config::default();
        cfg.sandbox.enabled = true;
        let root_path = root.path().to_path_buf();
        let loc = thegn_core::remote::GitLoc::from_db(&root_path.to_string_lossy(), None);
        let db = thegn_core::db::Db::open_memory().unwrap();

        resolve_env_trusted(
            &cfg,
            &root_path,
            &loc,
            &root_path.to_string_lossy(),
            &EnvSelection::none(),
            Some(&db),
        )
        .unwrap();

        let notes = db.get_all_notifications(usize::MAX).unwrap();
        assert!(
            notes
                .iter()
                .any(|note| note.source_ref.starts_with("repo-trust:")),
            "devcontainer pending request is surfaced through the caller's DB: {notes:?}"
        );
        assert!(
            !state.state_home().join("thegn/thegn.db").exists(),
            "the default state DB is never opened when a handle is supplied"
        );
    }

    #[test]
    fn resolver_logs_missing_repo_trust_table_and_keeps_overlay_gated() {
        use std::io::{self, Write};
        use std::sync::{Arc, Mutex};

        #[derive(Clone)]
        struct Capture(Arc<Mutex<Vec<u8>>>);

        impl Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
            type Writer = Self;

            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join(".thegn.toml"),
            "[sandbox]\nnetwork_allow = [\"blocked.example\"]\n",
        )
        .unwrap();
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.conn_for_test()
            .execute_batch("DROP TABLE repo_trust")
            .unwrap();
        // A narrowing allow list is sanctioned without trust when the base is
        // the universe, so give the base a ceiling the overlay host falls outside.
        let mut cfg = thegn_core::config::Config::default();
        cfg.sandbox.network_allow = vec!["allowed.example".into()];
        let root_path = root.path().to_path_buf();
        let loc = thegn_core::remote::GitLoc::from_db(&root_path.to_string_lossy(), None);
        let capture = Capture(Arc::new(Mutex::new(Vec::new())));
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .without_time()
            .with_ansi(false)
            .with_writer(capture.clone())
            .finish();
        let resolved = tracing::subscriber::with_default(subscriber, || {
            resolve_env_trusted(
                &cfg,
                &root_path,
                &loc,
                &root_path.to_string_lossy(),
                &EnvSelection::none(),
                Some(&db),
            )
            .unwrap()
        });

        assert!(
            !resolved
                .environment
                .sandbox
                .network_allow
                .contains(&"blocked.example".to_owned())
        );
        let log = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        assert!(log.contains("repo_trust read failed; deny-all"));
        assert!(log.contains("no such table: repo_trust"));
    }
}
