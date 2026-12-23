//! Environment **bundles** — the composition seam (roadmap group AU).
//!
//! A [`crate::config::Bundle`] is a named, declarative unit of env vars +
//! credential/config-dir redirection + per-provider account selection (+ opt-in
//! dotfiles/`.env`/secrets, wired in later phases). This module resolves the
//! bundle(s) bound to a scope and folds them into a [`ResolvedEnv`] that maps
//! 1:1 onto the existing [`crate::sandbox::SandboxSpec`] env fields — **no new
//! sandbox mechanism**.
//!
//! Bundles are the "soft middle" between [`crate::account`] (one env var, one
//! provider, per scope) and heavyweight process-profiles (a whole-process
//! firewall). [`compose`] is called for **every** pane spawn (`choice = None`
//! for a plain shell), so a shell in the `work` worktree sees the work identity,
//! not just agents.
//!
//! **Binding & precedence** mirror [`crate::account`] verbatim, generalized from
//! `account:<p>:…` to `bundle:…` over the `ui_state` KV table. Two composition
//! axes, both low→high with per-key override:
//! - **scope layering** — the bundles bound at global → workspace → worktree are
//!   *merged* (not replaced), so a worktree bundle refines the workspace one.
//! - **`extends`** — within a bundle, named parents merge first.
//!
//! Effective env = curated base ◁ extends chain ◁ global ◁ workspace ◁ worktree.

use crate::account;
use crate::config::{Bundle, Config, expand_env_ref};
use crate::db::Db;
use crate::sandbox::Mount;
use crate::store::{WorkspaceStore, ZoneStore};
use crate::util;
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;

/// The resolved product of composing the active bundle(s) for a pane. Maps 1:1
/// onto [`crate::sandbox::SandboxSpec`]`.{env_overrides, env_block, mounts}`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedEnv {
    /// `KEY=VALUE` to set in the child (deterministically ordered by key).
    pub overrides: Vec<(String, String)>,
    /// Keys to unset inside the child (e.g. master API key masked by a scoped
    /// one). Empty for a pure bundle; agent-launch may add to it.
    pub block: Vec<String>,
    /// Path-preserving credential/home mounts for the sandbox.
    pub mounts: Vec<Mount>,
    /// Roots whose mounts were carved for provider credential homes. Kept
    /// separately from `overrides`: a later config-dir value can replace the
    /// home override while the earlier account's mounts still remain.
    pub provider_home_mounts: Vec<String>,
    /// Credential-home dirs the caller must `create_dir_all` before launch (the
    /// agent CLI writes tokens/history there). Distinct from `config_dirs`, which
    /// are user-owned and only mounted when they already exist.
    pub ensure_dirs: Vec<String>,
    /// Zone-owned bundles skipped because this worktree isn't in their zone (the
    /// credential sub-vault firewall). Each entry is `(bundle_name, owner_zone)`.
    /// The launch continues without them; the caller surfaces the denial.
    pub denied: Vec<(String, String)>,
    /// Bundle names that passed zone visibility and were folded, in fold order.
    /// Launch-time bundle effects must use this authorization result.
    pub authorized: Vec<String>,
    /// State reads that failed while composing (a bundle binding, an identity
    /// binding or an account pointer). Non-empty means the result may be missing
    /// the identity the user bound; launches gate on it.
    pub unreadable: Vec<String>,
    /// Managed HOME paths resolved during composition for bundles that needed
    /// one (managed HOME or dotfiles). Reused by `dotfile_targets` so it does
    /// not rescan the bundle table or re-hash inherited chains.
    pub(crate) managed_homes: BTreeMap<String, Option<std::path::PathBuf>>,
}

impl ResolvedEnv {
    /// The overrides as plain `(KEY, VALUE)` pairs — for a non-sandboxed pane's
    /// caller env (layered on top of the curated base by `spawn_with_env`).
    pub fn env_pairs(&self) -> Vec<(String, String)> {
        self.overrides.clone()
    }

    /// Fold this resolution into an existing sandbox spec: override env wins over
    /// passthrough, blocked keys are unset, mounts appended (dedup by dest).
    ///
    /// A non-local placement (a sprite, a provider VM, an ssh host) never gets
    /// a provider credential home (`CODEX_HOME`, `CLAUDE_CONFIG_DIR`, …) from
    /// here: every value this resolution holds for one is a host path (an
    /// account dir, a bundle `config_dirs` entry, or the inherited `~/.codex`
    /// fallback), and that path does not exist on the target. Exporting it made
    /// codex on Sprites exit at once with "CODEX_HOME points to
    /// /home/<user>/.codex, but that path does not exist" (THE-3123). The agent
    /// then uses the target's own default home, which is where an uploaded
    /// login lands. The path-preserving mounts carved for those homes are
    /// dropped with them.
    pub fn merge_into_spec(&self, spec: &mut crate::sandbox::SandboxSpec) {
        let remote = !spec.placement.is_local();
        let mut host_homes: Vec<&std::path::Path> = self
            .provider_home_mounts
            .iter()
            .map(std::path::Path::new)
            .collect();
        for (k, v) in &self.overrides {
            if remote && is_provider_home_key(k) {
                if !v.is_empty() {
                    host_homes.push(std::path::Path::new(v));
                }
                continue;
            }
            spec.env_overrides.insert(k.clone(), v.clone());
        }
        for k in &self.block {
            if !spec.env_block.contains(k) {
                spec.env_block.push(k.clone());
            }
        }
        for m in &self.mounts {
            if remote
                && host_homes
                    .iter()
                    .any(|home| std::path::Path::new(&m.dest).starts_with(home))
            {
                continue;
            }
            if !spec.mounts.iter().any(|e| e.dest == m.dest) {
                spec.mounts.push(m.clone());
            }
        }
    }
}

/// Whether `key` is a provider's credential-home env var (`CODEX_HOME`, …).
fn is_provider_home_key(key: &str) -> bool {
    account::providers().iter().any(|p| p.home_env == key)
}

// --- scope pointers (over the ui_state KV store) ---------------------------

fn scope_global() -> String {
    "bundle".to_string()
}
fn scope_ws(slug: &str) -> String {
    format!("bundle:ws:{slug}")
}
fn scope_wt(worktree: &str) -> String {
    format!("bundle:wt:{worktree}")
}

/// The bundle bound at the global scope (`ui_state["bundle"].active`).
// best-effort: used by the legacy chip/display path; composition uses the checked reader.
fn global_binding(db: &Db) -> Option<String> {
    db.get_ui_state(&scope_global(), "active").ok().flatten()
}

fn global_binding_checked(db: &Db) -> anyhow::Result<Option<String>> {
    db.get_ui_state(&scope_global(), "active")
}

/// The bundle bound at the workspace scope: `[workspace.<slug>].env_bundle`
/// (config) wins over the `ui_state` pointer, matching `account.rs`.
/// `Err(())` = the trusted overlay is refused (THE-515): the caller must not
/// substitute the workspace pointer or the global binding for it.
// best-effort: used by legacy display callers; launch composition preserves the ui_state error.
fn workspace_binding(cfg: &Config, db: &Db, slug: Option<&str>) -> Result<Option<String>, ()> {
    let Some(slug) = slug else {
        return Ok(None);
    };
    let overlay = cfg.workspace_overlay_for_tab_slug(db, slug);
    if overlay.is_refused() {
        return Err(());
    }
    if let Some(name) = overlay.overlay().and_then(|w| w.env_bundle.clone()) {
        return Ok(Some(name));
    }
    Ok(db.get_ui_state(&scope_ws(slug), "active").ok().flatten())
}

/// Workspace state reads are nested under the overlay refusal: `Err(())`
/// means the trusted overlay refused the scope, while the inner error is a
/// failed `ui_state` read that must be surfaced to launch callers.
fn workspace_binding_checked(
    cfg: &Config,
    db: &Db,
    slug: Option<&str>,
) -> Result<anyhow::Result<Option<String>>, ()> {
    let Some(slug) = slug else {
        return Ok(Ok(None));
    };
    let overlay = cfg.workspace_overlay_for_tab_slug(db, slug);
    if overlay.is_refused() {
        return Err(());
    }
    if let Some(name) = overlay.overlay().and_then(|w| w.env_bundle.clone()) {
        return Ok(Ok(Some(name)));
    }
    Ok(db.get_ui_state(&scope_ws(slug), "active"))
}

/// The bundle bound at the worktree scope (strongest single binding).
// best-effort: used by the legacy chip/display path; composition uses the checked reader.
fn worktree_binding(db: &Db, worktree: &str) -> Option<String> {
    db.get_ui_state(&scope_wt(worktree), "active")
        .ok()
        .flatten()
}

fn worktree_binding_checked(db: &Db, worktree: &str) -> anyhow::Result<Option<String>> {
    db.get_ui_state(&scope_wt(worktree), "active")
}

/// The single most-specific bound bundle name (worktree → workspace → global),
/// for the switcher chip + display. `None` ⇒ no bundle bound anywhere.
pub fn active_name(cfg: &Config, db: &Db, worktree: &str, slug: Option<&str>) -> Option<String> {
    if let Some(name) = worktree_binding(db, worktree) {
        return Some(name);
    }
    match workspace_binding(cfg, db, slug) {
        Err(()) => None,
        Ok(Some(name)) => Some(name),
        Ok(None) => global_binding(db),
    }
}

/// Where an active bundle selection can be pinned. Same shape as
/// [`crate::account::Bind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bind {
    Global,
    Workspace,
    Worktree,
}

/// Bind `name` as the active bundle at the given scope.
pub fn set_active(
    db: &Db,
    bind: Bind,
    worktree: &str,
    slug: Option<&str>,
    name: &str,
) -> anyhow::Result<()> {
    let scope = bind_scope(bind, worktree, slug)?;
    db.set_ui_state(&scope, "active", name)?;
    Ok(())
}

/// Clear the active-bundle binding at the given scope.
pub fn clear_active(db: &Db, bind: Bind, worktree: &str, slug: Option<&str>) -> anyhow::Result<()> {
    let scope = bind_scope(bind, worktree, slug)?;
    db.del_ui_state(&scope, "active")?;
    Ok(())
}

/// The ui_state scope for a binding. A workspace bind needs a non-empty slug:
/// storing under `bundle:ws:` would bind nothing anyone reads.
fn bind_scope(bind: Bind, worktree: &str, slug: Option<&str>) -> anyhow::Result<String> {
    Ok(match bind {
        Bind::Global => scope_global(),
        Bind::Workspace => match slug {
            Some(slug) if !slug.is_empty() => scope_ws(slug),
            _ => anyhow::bail!("bundle: a workspace binding needs a workspace slug"),
        },
        Bind::Worktree => scope_wt(worktree),
    })
}

// --- composition -----------------------------------------------------------

/// Depth-first expand `name`'s `extends` chain into `out` (parents before self),
/// each bundle exactly once (`seen` guards cycles + cross-scope duplicates), in
/// low→high precedence order. Unknown names are skipped with a warning.
fn collect_chain(cfg: &Config, name: &str, seen: &mut HashSet<String>, out: &mut Vec<String>) {
    if !seen.insert(name.to_string()) {
        return;
    }
    match cfg.bundle.get(name) {
        Some(b) => {
            for parent in &b.extends {
                collect_chain(cfg, parent, seen, out);
            }
            out.push(name.to_string());
        }
        None => crate::msg::warn(&format!("bundle: unknown bundle {name:?} (ignored)")),
    }
}

/// Return a stable alias key for names that differ only by Unicode composition,
/// case, or punctuation/separator spelling.
fn normalized_bundle_name(name: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    let mut normalized = String::new();
    let mut separator = false;
    for ch in name.nfc().flat_map(char::to_lowercase) {
        if ch.is_alphanumeric() {
            if separator && !normalized.is_empty() {
                normalized.push('-');
            }
            separator = false;
            normalized.push(ch);
        } else {
            separator = true;
        }
    }
    normalized
}

/// Validate the complete bundle table and active inheritance graph before any
/// bundle resolver or filesystem effect is allowed to run.
fn validate_bundle_graph(cfg: &Config, active: &[String]) -> Result<(), String> {
    let mut aliases = std::collections::BTreeMap::<String, String>::new();
    for name in cfg.bundle.keys() {
        let alias = normalized_bundle_name(name);
        if name.trim().is_empty() || alias.is_empty() || name.len() > 255 {
            return Err(format!("invalid bundle name {name:?}"));
        }
        if name.starts_with(".thegn-") || name == "managed" {
            return Err(format!("reserved bundle name {name:?}"));
        }
        if let Some(previous) = aliases.insert(alias, name.clone()) {
            return Err(format!(
                "bundle names {previous:?} and {name:?} are aliases"
            ));
        }
        let bundle = &cfg.bundle[name];
        if !bundle.identity.is_empty() && !cfg.identities.contains_key(&bundle.identity) {
            return Err(format!(
                "bundle {name:?} references unknown identity {:?}",
                bundle.identity
            ));
        }
        for parent in &bundle.extends {
            if !cfg.bundle.contains_key(parent) {
                return Err(format!("bundle {name:?} extends unknown bundle {parent:?}"));
            }
        }
    }

    fn visit(
        cfg: &Config,
        name: &str,
        visiting: &mut HashSet<String>,
        visited: &mut HashSet<String>,
    ) -> Result<(), String> {
        if visited.contains(name) {
            return Ok(());
        }
        if !visiting.insert(name.to_string()) {
            return Err(format!("bundle inheritance cycle includes {name:?}"));
        }
        let bundle = cfg
            .bundle
            .get(name)
            .ok_or_else(|| format!("unknown bundle {name:?}"))?;
        for parent in &bundle.extends {
            let parent_bundle = cfg
                .bundle
                .get(parent)
                .ok_or_else(|| format!("bundle {name:?} extends unknown bundle {parent:?}"))?;
            if !parent_bundle.zone.is_empty() && parent_bundle.zone != bundle.zone {
                return Err(format!(
                    "bundle {name:?} extends bundle {parent:?} across credential zones"
                ));
            }
            visit(cfg, parent, visiting, visited)?;
        }
        visiting.remove(name);
        visited.insert(name.to_string());
        Ok(())
    }

    let mut visiting = HashSet::new();
    let mut visited = HashSet::new();
    for name in cfg.bundle.keys() {
        visit(cfg, name, &mut visiting, &mut visited)?;
    }
    for name in active {
        if !cfg.bundle.contains_key(name) {
            return Err(format!("active binding references unknown bundle {name:?}"));
        }
    }
    Ok(())
}

/// Resolve one raw bundle value.
///
/// - `env:VAR` / `file:PATH` → `expand_env_ref`.
/// - `<scheme>:<ref>` where `<scheme>` is a configured `[secrets.resolvers]`
///   entry → run the resolver command (only when `allow_secrets`; otherwise the
///   key is *skipped*, never injected as the raw `pass:…` reference). Resolvers
///   run a subprocess, so `allow_secrets` is true only at launch (off the event
///   loop) — unit-test/static callers pass `false`.
/// - anything else → the literal string.
pub fn resolve_value(raw: &str, cfg: &Config, allow_secrets: bool) -> Option<String> {
    let v = raw.trim();
    if v.is_empty() {
        return None;
    }
    if v.starts_with("env:") || v.starts_with("file:") {
        return expand_env_ref(v);
    }
    if let Some((scheme, rest)) = v.split_once(':')
        && let Some(template) = cfg.secrets.resolvers.get(scheme)
    {
        return allow_secrets
            .then(|| run_resolver(scheme, template, v, rest))
            .flatten();
    }
    Some(v.to_string())
}

/// Back-compat static resolver (no subprocess): secret schemes are skipped.
pub fn resolve_value_static(raw: &str, cfg: &Config) -> Option<String> {
    resolve_value(raw, cfg, false)
}

/// Run a `[secrets.resolvers]` command template, substituting placeholders, and
/// return trimmed stdout. Placeholders: `{ref}` (the part after `<scheme>:`),
/// `{value}` (the full raw value incl. scheme — for `op://…`), and `{file}` /
/// `{key}` (`{ref}` split on its last `:`, for `sops`-style refs). Runs via
/// `sh -c` (config is trusted, user-authored). The result is **never persisted
/// or logged**; failure degrades gracefully (warn + `None`) so a launch never
/// blocks on a missing secret backend.
fn run_resolver(scheme: &str, template: &str, value: &str, rest: &str) -> Option<String> {
    let (file, key) = rest.rsplit_once(':').unwrap_or((rest, ""));
    let cmd = template
        .replace("{ref}", rest)
        .replace("{value}", value)
        .replace("{file}", file)
        .replace("{key}", key);
    // D4: bound the resolver subprocess. `launch_spec` runs on the event loop, so
    // a hung secret backend (1password/keyring/dbus) would freeze the compositor
    // indefinitely; cap it so the worst case is a bounded stall + graceful skip.
    let argv = ["sh".to_string(), "-c".to_string(), cmd];
    let (ok, stdout) =
        crate::sandbox::output_with_timeout(&argv, std::time::Duration::from_secs(8)).ok()?;
    if !ok {
        crate::msg::warn(&format!(
            "bundle: secret resolver {scheme:?} failed or timed out; skipping"
        ));
        return None;
    }
    let s = stdout.trim().to_string();
    if s.is_empty() {
        crate::msg::warn(&format!(
            "bundle: secret resolver {scheme:?} returned empty; skipping"
        ));
        return None;
    }
    Some(s)
}

fn push_mount(mounts: &mut Vec<Mount>, path: &str) {
    if path.is_empty() || mounts.iter().any(|m| m.dest == path) {
        return;
    }
    // Path-preserving, read-write: credential homes (agent login, `git config
    // --global`, `gh` token refresh) are written in place.
    mounts.push(Mount {
        host: path.to_string(),
        dest: path.to_string(),
        ro: false,
        cache: false,
    });
}

fn push_mount_if_exists(mounts: &mut Vec<Mount>, path: &str) {
    if !path.is_empty() && std::path::Path::new(path).exists() {
        push_mount(mounts, path);
    }
}

/// Fold a credential-home dir (account selection): set the provider's home env
/// var, request the dir be created, and mount it path-preserving.
fn fold_cred_dir(
    home_env: &str,
    dir: &str,
    overrides: &mut BTreeMap<String, String>,
    mounts: &mut Vec<Mount>,
    ensure_dirs: &mut Vec<String>,
    provider_home_mounts: &mut Vec<String>,
) {
    push_mount(mounts, dir);
    if let Some(provider) = account::providers()
        .iter()
        .find(|provider| provider.home_env == home_env)
    {
        if !dir.is_empty() && !provider_home_mounts.iter().any(|root| root == dir) {
            provider_home_mounts.push(dir.to_string());
        }
        // Managed provider homes are mounted writable for login/runtime
        // updates. Re-bind their host-executed configuration read-only after
        // that parent mount, just like inherited config dirs in the XDG plan.
        mounts.extend(crate::sandbox_mounts::agent_exec_config_mounts(
            provider.id,
            std::path::Path::new(dir),
        ));
    }
    if !ensure_dirs.iter().any(|d| d == dir) {
        ensure_dirs.push(dir.to_string());
    }
    overrides.insert(home_env.to_string(), dir.to_string());
}

/// Batch resolver for managed HOME paths, sharing the slug-collision scan and
/// each bundle's serialized generation across the names it resolves. The
/// display prefix and digest are unchanged from the single-name calculation.
struct ManagedHomes<'a> {
    cfg: &'a Config,
    slug_counts: std::collections::HashMap<String, usize>,
    generations: std::collections::HashMap<String, Option<Vec<u8>>>,
    bundles: std::path::PathBuf,
}

impl<'a> ManagedHomes<'a> {
    fn new(cfg: &'a Config) -> Self {
        let mut slug_counts = std::collections::HashMap::new();
        for name in cfg.bundle.keys() {
            *slug_counts.entry(util::slugify(name)).or_insert(0) += 1;
        }
        Self {
            cfg,
            slug_counts,
            generations: std::collections::HashMap::new(),
            bundles: util::xdg_state_home().join("thegn").join("bundles"),
        }
    }

    /// Resolve a managed HOME under a versioned identity derived from the exact
    /// bundle name, owning zone, and serialized bundle generation. The display
    /// prefix is readable; the digest is the path identity. Legacy slug homes
    /// are deliberately left untouched because their owner cannot be proven.
    fn resolve(&mut self, bundle_name: &str) -> Option<std::path::PathBuf> {
        let slug = util::slugify(bundle_name);
        if slug.is_empty()
            || slug.len() > 255
            || self.slug_counts.get(&slug).copied().unwrap_or(0) > 1
        {
            return None;
        }
        let cfg = self.cfg;
        let bundle = cfg.bundle.get(bundle_name)?;
        let mut chain = Vec::new();
        collect_chain(cfg, bundle_name, &mut HashSet::new(), &mut chain);
        use sha2::{Digest, Sha256};
        let mut identity = Sha256::new();
        identity.update(b"thegn-managed-bundle-home-v1\0");
        identity.update(bundle_name.as_bytes());
        identity.update([0]);
        identity.update(bundle.zone.as_bytes());
        identity.update([0]);
        for member in chain {
            let generation = self.generations.entry(member.clone()).or_insert_with(|| {
                let inherited = cfg.bundle.get(&member)?;
                let mut bytes = Vec::new();
                bytes.extend_from_slice(member.as_bytes());
                bytes.push(0);
                bytes.extend_from_slice(&serde_json::to_vec(inherited).ok()?);
                if !inherited.identity.is_empty() {
                    bytes.extend_from_slice(
                        &serde_json::to_vec(cfg.identities.get(&inherited.identity)?).ok()?,
                    );
                }
                bytes.push(0);
                Some(bytes)
            });
            identity.update(generation.as_deref()?);
        }
        let digest = util::hex_lower(identity.finalize());
        let prefix = &slug[..slug.len().min(40)];
        let component = format!("v1-{prefix}-{}", &digest[..32]);
        let legacy = self.bundles.join(&slug);
        match std::fs::symlink_metadata(&legacy) {
            Ok(_) => return None,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        Some(
            self.bundles
                .join(".thegn-managed-v1")
                .join(component)
                .join("home"),
        )
    }
}

/// Resolve a managed HOME under a versioned identity derived from the exact
/// bundle name, owning zone, and serialized bundle generation. The display
/// prefix is readable; the digest is the path identity. Legacy slug homes are
/// deliberately left untouched because their owner cannot be proven.
pub fn managed_home_checked(cfg: &Config, bundle_name: &str) -> Option<std::path::PathBuf> {
    ManagedHomes::new(cfg).resolve(bundle_name)
}

/// Dotfile effects for exactly the bundles authorized by composition.
pub fn dotfile_targets(
    cfg: &Config,
    resolved: &ResolvedEnv,
) -> Vec<(crate::config::DotfilesSpec, std::path::PathBuf)> {
    let mut managed: Option<ManagedHomes<'_>> = None;
    resolved
        .authorized
        .iter()
        .filter_map(|name| {
            let spec = cfg.bundle.get(name)?.dotfiles.as_ref()?;
            let home = match resolved.managed_homes.get(name) {
                Some(home) => home.clone(),
                None => managed
                    .get_or_insert_with(|| ManagedHomes::new(cfg))
                    .resolve(name),
            };
            let Some(home) = home else {
                crate::msg::warn(&format!(
                    "bundle: dotfiles HOME for {name:?} is ambiguous or invalid; skipped"
                ));
                return None;
            };
            Some((spec.clone(), home))
        })
        .collect()
}

/// Compose the active bundle(s) for a pane into a [`ResolvedEnv`], resolving
/// secret refs via subprocess. Call at launch (off the event loop). `choice` is
/// the agent name, or `None` for a plain shell pane.
pub fn compose_at_launch(
    cfg: &Config,
    db: &Db,
    worktree: &str,
    slug: Option<&str>,
    choice: Option<&str>,
) -> ResolvedEnv {
    compose_inner(cfg, db, worktree, slug, choice, true)
}

/// Compose the active bundle(s) for a pane into a [`ResolvedEnv`]. `choice` is
/// the agent name, or `None` for a plain shell pane (still gets the bundle
/// identity). Folds env / accounts / config_dirs / Tier-3 `home`; secret refs
/// are **not** dispatched (use [`compose_at_launch`] for that). `.env` opt-in
/// layers on in Phase 1d. `worktree` is the absolute worktree path; `slug` its
/// repo slug.
pub fn compose(
    cfg: &Config,
    db: &Db,
    worktree: &str,
    slug: Option<&str>,
    choice: Option<&str>,
) -> ResolvedEnv {
    compose_inner(cfg, db, worktree, slug, choice, false)
}

/// The ordered, deduped list of bundle names that apply to a scope, low→high:
/// global, then workspace, then worktree — each expanding its `extends` chain
/// first (parents before self). This is the exact fold order [`compose`] uses;
/// exposed so launch-time side effects (Tier-2 dotfile materialization) can
/// iterate the same set.
pub fn active_chain(cfg: &Config, db: &Db, worktree: &str, slug: Option<&str>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut order: Vec<String> = Vec::new();
    // THE-515: a refused trusted overlay drops the global and workspace
    // layers; only the explicit per-worktree binding still applies.
    let workspace = workspace_binding(cfg, db, slug);
    if workspace.is_ok()
        && let Some(g) = global_binding(db)
    {
        collect_chain(cfg, &g, &mut seen, &mut order);
    }
    if let Ok(Some(w)) = workspace {
        collect_chain(cfg, &w, &mut seen, &mut order);
    }
    if let Some(t) = worktree_binding(db, worktree) {
        collect_chain(cfg, &t, &mut seen, &mut order);
    }
    order
}

fn active_chain_checked(
    cfg: &Config,
    db: &Db,
    worktree: &str,
    slug: Option<&str>,
) -> (Vec<String>, Vec<String>) {
    let mut seen = HashSet::new();
    let mut order = Vec::new();
    let mut unreadable = Vec::new();
    let workspace = workspace_binding_checked(cfg, db, slug);
    let workspace_refused = workspace.is_err();
    if !workspace_refused {
        match global_binding_checked(db) {
            Ok(Some(name)) => collect_chain(cfg, &name, &mut seen, &mut order),
            Ok(None) => {}
            Err(error) => unreadable.push(format!("read the global env-bundle binding: {error:#}")),
        }
        match workspace {
            Ok(Ok(Some(name))) => collect_chain(cfg, &name, &mut seen, &mut order),
            Ok(Ok(None)) | Err(()) => {}
            Ok(Err(error)) => {
                unreadable.push(format!("read the workspace env-bundle binding: {error:#}"))
            }
        }
    }
    match worktree_binding_checked(db, worktree) {
        Ok(Some(name)) => collect_chain(cfg, &name, &mut seen, &mut order),
        Ok(None) => {}
        Err(error) => unreadable.push(format!("read the worktree env-bundle binding: {error:#}")),
    }
    (order, unreadable)
}

fn compose_inner(
    cfg: &Config,
    db: &Db,
    worktree: &str,
    slug: Option<&str>,
    choice: Option<&str>,
    allow_secrets: bool,
) -> ResolvedEnv {
    let (order, mut unreadable) = active_chain_checked(cfg, db, worktree, slug);

    // Resolve the zone and validate all names/edges before identity folding can
    // invoke a resolver or any launch code can prepare a HOME.
    let worktree_zone = db
        .zone_of_worktree(worktree)
        .ok()
        .flatten()
        .map(|z| z.name)
        .unwrap_or_default();
    if let Err(error) = validate_bundle_graph(cfg, &order) {
        return ResolvedEnv {
            unreadable: vec![format!("bundle admission failed: {error}")],
            ..ResolvedEnv::default()
        };
    }
    let mut managed = ManagedHomes::new(cfg);
    let mut managed_homes: BTreeMap<String, Option<std::path::PathBuf>> = BTreeMap::new();
    for name in &order {
        let Some(bundle) = cfg.bundle.get(name) else {
            continue;
        };
        // Admission and HOME preparation apply only to bundles this worktree
        // can compose. A foreign zone's managed HOME must not block launch.
        if !crate::zone::bundle_visible(&bundle.zone, &worktree_zone) {
            continue;
        }
        let needs_admission = bundle.home == "managed";
        let needs_dotfiles = bundle.dotfiles.is_some();
        if !needs_admission && !needs_dotfiles {
            continue;
        }
        let home = managed.resolve(name);
        if needs_admission && home.is_none() {
            return ResolvedEnv {
                unreadable: vec![format!(
                    "bundle admission failed: managed HOME for {name:?} has an ambiguous legacy owner or invalid identity"
                )],
                ..ResolvedEnv::default()
            };
        }
        managed_homes.insert(name.clone(), home);
    }

    let mut overrides: BTreeMap<String, String> = BTreeMap::new();
    let mut mounts: Vec<Mount> = Vec::new();
    let mut provider_home_mounts: Vec<String> = Vec::new();
    let mut ensure_dirs: Vec<String> = Vec::new();
    let mut denied: Vec<(String, String)> = Vec::new();
    let mut authorized: Vec<String> = Vec::new();

    // The worktree's zone (DB-tracked). A zone-owned bundle is a credential
    // sub-vault: only worktrees in that zone may compose it. Checked at fold
    // time so it covers direct, workspace, global, AND `extends`-reachable
    // bindings uniformly. See [`crate::zone`].
    // Profile-base identity (lowest precedence): the active profile may resolve
    // its credentials from a named identity (`[profiles.<p>] identity = "…"`).
    // Fold it first so bound bundles layer on top per scope; any tool the identity
    // leaves unset falls back to the profile-root default (pinned into the process
    // env at reroot and carried into the pane via the host-env allowlist).
    if let Some(id_name) = cfg
        .profiles
        .get(&crate::profile::name())
        .map(|p| p.identity.clone())
        .filter(|s| !s.is_empty())
    {
        fold_identity(
            cfg,
            db,
            &id_name,
            &mut overrides,
            &mut mounts,
            &mut ensure_dirs,
            &mut unreadable,
            &mut provider_home_mounts,
        );
    }

    for name in &order {
        let Some(b) = cfg.bundle.get(name) else {
            continue;
        };
        if !crate::zone::bundle_visible(&b.zone, &worktree_zone) {
            crate::msg::warn(&format!(
                "bundle: {name:?} is owned by zone {:?}; skipped for this worktree (zone {:?})",
                b.zone, worktree_zone
            ));
            denied.push((name.clone(), b.zone.clone()));
            continue;
        }
        authorized.push(name.clone());
        fold_bundle(
            cfg,
            db,
            name,
            b,
            managed_homes.get(name).and_then(|home| home.as_deref()),
            allow_secrets,
            &mut overrides,
            &mut mounts,
            &mut ensure_dirs,
            &mut unreadable,
            &mut provider_home_mounts,
        );
    }

    // Directly-bound identities (the identity switcher), highest-precedence per
    // scope (global → workspace → worktree), folded after the bundle chain so an
    // explicit identity switch wins over a bundle-referenced one. Each tool it
    // leaves unset still falls through to the bundle/profile-base identity below.
    let (identities, identity_failures) =
        crate::identity::bound_in_order_checked(db, worktree, slug);
    unreadable.extend(identity_failures);
    for id_name in identities {
        fold_identity(
            cfg,
            db,
            &id_name,
            &mut overrides,
            &mut mounts,
            &mut ensure_dirs,
            &mut unreadable,
            &mut provider_home_mounts,
        );
    }

    // Back-compat: fold the legacy per-provider active account for `choice` if a
    // bundle didn't already select that provider's credential home. Keeps the
    // account-switcher (item 656) working through the unified seam. `.or_else`
    // covers an ad-hoc `claude` launch with no matching `[[agents]]` entry.
    if let Some(choice) = choice
        && let Some(p) =
            account::provider_for(cfg, choice).or_else(|| account::infer_provider(choice))
        && !overrides.contains_key(p.home_env)
    {
        match account::launch_env_checked(cfg, db, worktree, slug, choice) {
            Ok(Some((var, dir))) => fold_cred_dir(
                &var,
                &dir.to_string_lossy(),
                &mut overrides,
                &mut mounts,
                &mut ensure_dirs,
                &mut provider_home_mounts,
            ),
            Ok(None) => {
                if let Some(dir) = account::effective_config_dir(p) {
                    // No thegn-managed account, but the agent still writes runtime
                    // state (session-env, todos, shell snapshots) into its inherited
                    // config dir. Under a read-only $HOME that fails EROFS, so carve
                    // that state read-write path-preserving. THE-2695: only the
                    // runtime state; the user's settings, hooks and plugins in the
                    // inherited dir stay read-only.
                    overrides.insert(p.home_env.to_string(), dir.clone());
                    if !provider_home_mounts.iter().any(|root| root == &dir) {
                        provider_home_mounts.push(dir.clone());
                    }
                    for path in crate::sandbox_mounts::agent_runtime_state_paths(
                        p.id,
                        p.auth_marker,
                        std::path::Path::new(&dir),
                    ) {
                        push_mount(&mut mounts, &path.to_string_lossy());
                    }
                    mounts.extend(crate::sandbox_mounts::agent_exec_config_mounts(
                        p.id,
                        std::path::Path::new(&dir),
                    ));
                }
            }
            Err(error) => {
                unreadable.push(format!("read the {} account selection: {error:#}", p.id))
            }
        }
    }

    // Opt-in `.env` (lowest precedence): only when an active bundle set
    // `dotenv = true`, the worktree `.env` has been allow-listed by content
    // hash, and per-key it (a) is not credential-shaped and (b) does not
    // override a bundle-set value. Fills gaps only.
    if authorized
        .iter()
        .any(|n| cfg.bundle.get(n).is_some_and(|b| b.dotenv))
    {
        fold_dotenv(db, worktree, &mut overrides);
    }

    ResolvedEnv {
        overrides: overrides.into_iter().collect(),
        block: Vec::new(),
        mounts,
        provider_home_mounts,
        ensure_dirs,
        denied,
        authorized,
        unreadable,
        managed_homes,
    }
}

/// Fold one bundle's `env` / `accounts` / `config_dirs` / Tier-3 `home` into the
/// accumulators. (Tier-2 dotfile *materialization* is done separately, off-loop,
/// by [`materialize_dotfiles`]; `.env` folds in Phase 1d.)
#[allow(clippy::too_many_arguments)]
fn fold_bundle(
    cfg: &Config,
    db: &Db,
    name: &str,
    b: &Bundle,
    managed_home: Option<&std::path::Path>,
    allow_secrets: bool,
    overrides: &mut BTreeMap<String, String>,
    mounts: &mut Vec<Mount>,
    ensure_dirs: &mut Vec<String>,
    unreadable: &mut Vec<String>,
    provider_home_mounts: &mut Vec<String>,
) {
    // A bundle-referenced identity folds first, so the bundle's own explicit
    // `env`/`config_dirs`/`accounts` below override the named identity per key.
    if !b.identity.is_empty() {
        fold_identity(
            cfg,
            db,
            &b.identity,
            overrides,
            mounts,
            ensure_dirs,
            unreadable,
            provider_home_mounts,
        );
    }
    for (k, v) in &b.env {
        if let Some(val) = resolve_value(v, cfg, allow_secrets) {
            overrides.insert(k.clone(), val);
        }
    }
    for (provider, acct) in &b.accounts {
        if let Some(p) = account::provider(provider) {
            match account::account_dir(cfg, db, provider, acct) {
                Some(dir) => fold_cred_dir(
                    p.home_env,
                    &dir.to_string_lossy(),
                    overrides,
                    mounts,
                    ensure_dirs,
                    provider_home_mounts,
                ),
                None => unreadable.push(format!(
                    "resolve the selected {provider} account {acct:?} for bundle {name:?}"
                )),
            }
        }
    }
    for (k, v) in &b.config_dirs {
        let path = util::expand_tilde(v);
        push_mount_if_exists(mounts, &path);
        if is_provider_home_key(k)
            && !path.is_empty()
            && !provider_home_mounts.iter().any(|root| root == &path)
        {
            provider_home_mounts.push(path.clone());
        }
        overrides.insert(k.clone(), path);
    }
    // Tier-3 synthetic HOME: `"managed"` roots panes at the bundle's managed
    // HOME (materialized separately); `"<path>"` at an explicit dir.
    if !b.home.is_empty() {
        let home = if b.home == "managed" {
            match managed_home {
                Some(home) => home.to_string_lossy().into_owned(),
                None => {
                    crate::msg::warn(&format!(
                        "bundle: managed HOME for {name:?} is ambiguous or invalid; skipped"
                    ));
                    String::new()
                }
            }
        } else {
            util::expand_tilde(&b.home)
        };
        if !home.is_empty() {
            fold_cred_dir(
                "HOME",
                &home,
                overrides,
                mounts,
                ensure_dirs,
                provider_home_mounts,
            );
        }
    }
}

/// Fold a named [`crate::config::IdentityConfig`] into the accumulators. Each
/// per-tool binding it sets overrides the matching credential env var and
/// path-preservingly mounts the dir/file when it already exists; tools it leaves
/// unset are untouched, so a less specific layer (or the profile-root fallback
/// the pane inherits) fills them — the per-tool mix-and-match. Agent `accounts`
/// fold exactly like a bundle's. An unknown identity name warns and is skipped.
#[allow(clippy::too_many_arguments)]
fn fold_identity(
    cfg: &Config,
    db: &Db,
    name: &str,
    overrides: &mut BTreeMap<String, String>,
    mounts: &mut Vec<Mount>,
    ensure_dirs: &mut Vec<String>,
    unreadable: &mut Vec<String>,
    provider_home_mounts: &mut Vec<String>,
) {
    let Some(id) = crate::identity::resolve(cfg, name) else {
        crate::msg::warn(&format!("identity: unknown identity {name:?} (ignored)"));
        return;
    };
    let r = crate::identity::resolved(id);
    if let Some(p) = &r.git_config {
        push_mount_if_exists(mounts, p);
        overrides.insert("GIT_CONFIG_GLOBAL".to_string(), p.clone());
    }
    if let Some(cmd) = r.git_ssh_command() {
        if let Some(key) = &r.git_ssh_key {
            push_mount_if_exists(mounts, key);
        }
        overrides.insert("GIT_SSH_COMMAND".to_string(), cmd);
    }
    if let Some(p) = &r.gh_config {
        push_mount_if_exists(mounts, p);
        overrides.insert("GH_CONFIG_DIR".to_string(), p.clone());
    }
    if let Some(p) = &r.gpg_home {
        push_mount_if_exists(mounts, p);
        overrides.insert("GNUPGHOME".to_string(), p.clone());
    }
    // Per-provider agent accounts (`accounts = { claude = "school" }`) resolve
    // through `account.rs` to the provider home env var + path-preserving mount,
    // identically to a bundle's `accounts`.
    for (provider, acct) in &id.accounts {
        if let Some(p) = account::provider(provider) {
            match account::account_dir(cfg, db, provider, acct) {
                Some(dir) => fold_cred_dir(
                    p.home_env,
                    &dir.to_string_lossy(),
                    overrides,
                    mounts,
                    ensure_dirs,
                    provider_home_mounts,
                ),
                None => unreadable.push(format!(
                    "resolve the selected {provider} account {acct:?} for identity {name:?}"
                )),
            }
        }
    }
}

#[derive(Debug)]
pub enum DotfilesError {
    SourceNotDirectory {
        path: std::path::PathBuf,
    },
    HomeUnusable {
        path: std::path::PathBuf,
        error: std::io::Error,
    },
    SignatureNotRegular {
        path: std::path::PathBuf,
    },
    SignatureWrite {
        path: std::path::PathBuf,
        error: std::io::Error,
    },
    Sweep(std::io::Error),
    ReadSource(std::io::Error),
    Stage(String),
    Publish(String),
}

impl std::fmt::Display for DotfilesError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SourceNotDirectory { path } => write!(
                f,
                "bundle: dotfiles source {} is not a directory; skipping",
                path.display()
            ),
            Self::HomeUnusable { path, error } => {
                write!(
                    f,
                    "bundle: cannot create managed HOME {}: {error}",
                    path.display()
                )
            }
            Self::SignatureNotRegular { path } => write!(
                f,
                "bundle: dotfiles signature {} is not a regular file",
                path.display()
            ),
            Self::SignatureWrite { path, error } => write!(
                f,
                "bundle: cannot write dotfiles signature {}: {error}",
                path.display()
            ),
            Self::Sweep(error) => {
                write!(f, "bundle: cannot sweep dotfile staging residue: {error}")
            }
            Self::ReadSource(error) => write!(f, "bundle: cannot read dotfiles source: {error}"),
            Self::Stage(detail) => write!(f, "bundle: dotfiles staging failed: {detail}"),
            Self::Publish(detail) => write!(f, "bundle: dotfiles publish failed: {detail}"),
        }
    }
}

impl std::error::Error for DotfilesError {}

/// Materialize a bundle's Tier-2 dotfiles into its managed HOME, idempotently.
/// I/O — call off the event loop (launch time). Symlinks (or copies, for
/// `template` mode) each top-level entry of `source` into `dest_home`; a
/// `meta.json` records the source content-signature so an unchanged source is a
/// no-op. A caller must refuse a configured agent/tool launch if this returns
/// an error.
pub fn materialize_dotfiles(
    spec: &crate::config::DotfilesSpec,
    dest_home: &std::path::Path,
    residue_owner_alive: &dyn Fn(u32) -> bool,
) -> Result<usize, DotfilesError> {
    materialize_dotfiles_with(spec, dest_home, residue_owner_alive, &|from, to| {
        std::fs::rename(from, to)
    })
}

/// [`materialize_dotfiles`] with the publish-step rename injectable (tests
/// fault it to exercise the publish-failure path).
fn materialize_dotfiles_with(
    spec: &crate::config::DotfilesSpec,
    dest_home: &std::path::Path,
    residue_owner_alive: &dyn Fn(u32) -> bool,
    rename: &dyn Fn(&std::path::Path, &std::path::Path) -> std::io::Result<()>,
) -> Result<usize, DotfilesError> {
    use crate::config::DotfileMode;
    let source = std::path::PathBuf::from(util::expand_tilde(&spec.source));
    if !source.is_dir() {
        return Err(DotfilesError::SourceNotDirectory { path: source });
    }
    ensure_managed_home_directories(dest_home).map_err(|error| DotfilesError::HomeUnusable {
        path: dest_home.to_path_buf(),
        error,
    })?;
    // Idempotency: skip when the source signature (symlink mode: top-level
    // names + mtimes; template mode: a hash of the whole bounded tree) is
    // unchanged since the last materialization.
    let sig = dotfiles_signature(&source, spec.mode);
    let meta = dest_home.join(".thegn-dotfiles.json");
    if let Ok(metadata) = std::fs::symlink_metadata(&meta)
        && (!metadata.is_file() || metadata.file_type().is_symlink())
    {
        return Err(DotfilesError::SignatureNotRegular { path: meta });
    }
    sweep_dotfile_residue(dest_home, residue_owner_alive).map_err(DotfilesError::Sweep)?;
    if std::fs::read_to_string(&meta).ok().as_deref() == Some(sig.as_str()) {
        return Ok(0);
    }
    let generation = dotfile_generation();
    let mut staged = Vec::new();
    let mut first_error = None;
    let mut budget = CopyBudget { entries: 0 };
    let entries = match std::fs::read_dir(&source) {
        Ok(e) => e,
        Err(e) => return Err(DotfilesError::ReadSource(e)),
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                first_error = Some(format!("cannot read dotfiles source entry: {error}"));
                break;
            }
        };
        let from = entry.path();
        let Some(base) = from.file_name() else {
            continue;
        };
        let source_name = base.to_string_lossy();
        if source_name == ".thegn-dotfiles.json"
            || source_name.starts_with(".thegn-stage-")
            || source_name.starts_with(".thegn-old-")
        {
            first_error = Some(format!(
                "refusing reserved dotfile source name {}",
                from.display()
            ));
            break;
        }
        let to = dest_home.join(base);
        let stage = dest_home.join(format!(
            ".thegn-stage-{generation}-{}",
            base.to_string_lossy()
        ));
        if spec.mode == DotfileMode::Template {
            match std::fs::symlink_metadata(&from) {
                Ok(metadata)
                    if metadata.file_type().is_symlink()
                        || (!metadata.is_file() && !metadata.is_dir()) =>
                {
                    first_error = Some(format!(
                        "refusing unsupported template entry {}",
                        from.display()
                    ));
                    break;
                }
                Ok(_) => {}
                Err(error) => {
                    first_error = Some(format!(
                        "cannot inspect template entry {}: {error}",
                        from.display()
                    ));
                    break;
                }
            }
        }
        staged.push((stage.clone(), to, from.clone()));
        let res = match spec.mode {
            DotfileMode::Symlink => symlink(&from, &stage),
            DotfileMode::Template => copy_tree_bounded(&from, &stage, 0, &mut budget),
        };
        if let Err(error) = res {
            first_error = Some(format!("dotfile {}: {error}", from.display()));
            break;
        }
    }
    if let Some(error) = first_error.take() {
        remove_dotfile_stages(&staged);
        return Err(DotfilesError::Stage(error));
    }
    let mut published = 0;
    for (stage, target, from) in &staged {
        let Some(target_name) = target.file_name() else {
            first_error = Some(format!("dotfile target has no name: {}", target.display()));
            break;
        };
        let old = dest_home.join(format!(
            ".thegn-old-{generation}-{}",
            target_name.to_string_lossy()
        ));
        let stage_is_directory = match std::fs::symlink_metadata(stage) {
            Ok(metadata) => metadata.is_dir() && !metadata.file_type().is_symlink(),
            Err(error) => {
                first_error = Some(format!(
                    "cannot inspect staged dotfile {}: {error}",
                    stage.display()
                ));
                break;
            }
        };
        // rename(2) only replaces an existing *directory* target with a
        // directory, and never a non-empty one — so a real directory target is
        // always moved aside first (a template→symlink switch, or a source
        // directory that became a file), as is any target of a directory stage.
        let old_target_moved = match (stage_is_directory, std::fs::symlink_metadata(target)) {
            (stage_is_dir, Ok(metadata))
                if stage_is_dir || (metadata.is_dir() && !metadata.file_type().is_symlink()) =>
            {
                if let Err(error) = rename(target, &old) {
                    first_error = Some(format!(
                        "cannot move dotfile target {} aside: {error}",
                        target.display()
                    ));
                    break;
                }
                true
            }
            (_, Ok(_)) => false,
            (_, Err(error)) if error.kind() == std::io::ErrorKind::NotFound => false,
            (_, Err(error)) => {
                first_error = Some(format!(
                    "cannot inspect dotfile target {}: {error}",
                    target.display()
                ));
                break;
            }
        };
        if let Err(error) = rename(stage, target) {
            let mut publish_error = format!("cannot publish dotfile {}: {error}", from.display());
            if old_target_moved && let Err(restore_error) = rename(&old, target) {
                tracing::warn!(target: "thegn::bundle", %restore_error, path = %target.display(), old_path = %old.display(), "could not restore dotfile target after publish failure");
                write!(
                    publish_error,
                    "; also could not restore previous target {} from {}: {restore_error}",
                    target.display(),
                    old.display()
                )
                .expect("writing to String cannot fail");
            }
            first_error = Some(publish_error);
            break;
        }
        published += 1;
        if old_target_moved && let Err(error) = remove_path_nofollow(&old) {
            tracing::debug!(target: "thegn::bundle", %error, path = %old.display(), "could not remove replaced dotfile directory");
        }
    }
    if let Some(error) = first_error.take() {
        remove_dotfile_stages(&staged);
        return Err(DotfilesError::Publish(error));
    }
    write_dotfiles_signature(&meta, &sig)?;
    Ok(published)
}

fn write_dotfiles_signature(path: &std::path::Path, signature: &str) -> Result<(), DotfilesError> {
    std::fs::write(path, signature).map_err(|error| DotfilesError::SignatureWrite {
        path: path.to_path_buf(),
        error,
    })
}

fn dotfile_generation() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_GENERATION: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!(
        "{:x}-{:x}-{:x}",
        std::process::id(),
        nanos,
        NEXT_GENERATION.fetch_add(1, Ordering::Relaxed)
    )
}

fn remove_path_nofollow(path: &std::path::Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            std::fs::remove_dir_all(path)
        }
        Ok(_) => std::fs::remove_file(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn sweep_dotfile_residue(
    home: &std::path::Path,
    residue_owner_alive: &dyn Fn(u32) -> bool,
) -> std::io::Result<()> {
    for entry in std::fs::read_dir(home)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let generation = name
            .strip_prefix(".thegn-stage-")
            .or_else(|| name.strip_prefix(".thegn-old-"));
        if let Some(generation) = generation {
            let owner_pid = generation
                .split_once('-')
                .and_then(|(pid, _)| u32::from_str_radix(pid, 16).ok());
            if owner_pid.is_some_and(residue_owner_alive) {
                continue;
            }
            remove_path_nofollow(&entry.path())?;
        }
    }
    Ok(())
}

fn remove_dotfile_stages(staged: &[(std::path::PathBuf, std::path::PathBuf, std::path::PathBuf)]) {
    for (stage, _, _) in staged {
        if let Err(error) = remove_path_nofollow(stage) {
            tracing::debug!(target: "thegn::bundle", %error, path = %stage.display(), "could not remove dotfile staging entry");
        }
    }
}

const MAX_DOTFILE_DEPTH: usize = 32;
const MAX_DOTFILE_ENTRIES: usize = 10_000;

fn collect_bounded_entries<T>(
    entries: impl IntoIterator<Item = std::io::Result<T>>,
    queued: &mut usize,
    mut overflow: impl FnMut(),
) -> Option<Vec<T>> {
    let mut collected = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else { continue };
        if *queued >= MAX_DOTFILE_ENTRIES {
            overflow();
            return None;
        }
        *queued += 1;
        collected.push(entry);
    }
    Some(collected)
}

pub fn is_managed_home_path(path: &std::path::Path) -> bool {
    let namespace = util::xdg_state_home()
        .join("thegn")
        .join("bundles")
        .join(".thegn-managed-v1");
    path.starts_with(&namespace)
        && path.file_name().is_some_and(|name| name == "home")
        && path.parent().and_then(std::path::Path::file_name).is_some()
}

/// Prepare a managed HOME without following its namespace, generation, or HOME
/// directory if any of those entries has been replaced by a symlink.
pub fn prepare_managed_home(path: &std::path::Path) -> std::io::Result<()> {
    if !is_managed_home_path(path) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path is outside the managed HOME namespace",
        ));
    }
    ensure_managed_home_directories(path)
}

fn ensure_managed_home_directories(path: &std::path::Path) -> std::io::Result<()> {
    let slug = path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "managed HOME has no bundle dir",
        )
    })?;
    let bundles = slug.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "managed HOME has no bundles dir",
        )
    })?;
    if is_managed_home_path(path) {
        let namespace = bundles;
        let bundles_root = namespace.parent().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "managed HOME has no bundle root",
            )
        })?;
        let state_root = bundles_root
            .parent()
            .and_then(std::path::Path::parent)
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "managed HOME has no state root",
                )
            })?;
        std::fs::create_dir_all(state_root)?;
        ensure_directory_nofollow(&state_root.join("thegn"))?;
        ensure_directory_nofollow(bundles_root)?;
        ensure_directory_nofollow(namespace)?;
    } else {
        std::fs::create_dir_all(bundles)?;
    }
    ensure_directory_nofollow(slug)?;
    ensure_directory_nofollow(path)
}

fn ensure_directory_nofollow(path: &std::path::Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => Ok(()),
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "directory path is a non-directory or symlink",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => std::fs::create_dir(path),
        Err(error) => Err(error),
    }
}

fn dotfiles_signature(source: &std::path::Path, mode: crate::config::DotfileMode) -> String {
    if mode == crate::config::DotfileMode::Template {
        return template_signature(source);
    }
    let mut items: Vec<String> = std::fs::read_dir(source)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let mtime = e
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            format!("{name}:{mtime}")
        })
        .collect();
    items.sort();
    format!("{}|{}", mode.as_str(), items.join(","))
}

/// Template-mode signature: a SHA-256 over the bounded tree walk of `source`
/// (lossless filesystem name, kind, size and signed nanosecond mtime of every
/// entry, traversed in sorted order), so an edit anywhere below the top level
/// — even within the same second — changes it. Walks within `MAX_DOTFILE_DEPTH` /
/// `MAX_DOTFILE_ENTRIES`; past either bound the walk stops and records an
/// overflow marker (the copy itself then fails on the same bound).
fn template_signature(source: &std::path::Path) -> String {
    use sha2::{Digest, Sha256};
    fn field(digest: &mut Sha256, bytes: &[u8]) {
        digest.update((bytes.len() as u64).to_be_bytes());
        digest.update(bytes);
    }
    fn walk(
        dir: &std::path::Path,
        depth: usize,
        entries: &mut usize,
        queued: &mut usize,
        digest: &mut Sha256,
    ) -> bool {
        if depth > MAX_DOTFILE_DEPTH {
            field(digest, b"overflow");
            return false;
        }
        let Ok(read) = std::fs::read_dir(dir) else {
            field(digest, b"unreadable");
            return true;
        };
        // Keep the queued set bounded too: a very wide single directory must
        // not be fully allocated before we notice that the walk is over budget.
        let Some(mut children) = collect_bounded_entries(read, queued, || {
            field(digest, b"overflow");
        }) else {
            return false;
        };
        children.sort_by_key(|e| e.file_name());
        for child in children {
            if *entries >= MAX_DOTFILE_ENTRIES {
                field(digest, b"overflow");
                return false;
            }
            *entries += 1;
            field(digest, &os_str_bytes(&child.file_name()));
            let Ok(metadata) = std::fs::symlink_metadata(child.path()) else {
                field(digest, b"missing");
                continue;
            };
            let kind: &[u8] = if metadata.file_type().is_symlink() {
                b"l"
            } else if metadata.is_dir() {
                b"d"
            } else if metadata.is_file() {
                b"f"
            } else {
                b"o"
            };
            field(digest, kind);
            field(digest, &metadata.len().to_be_bytes());
            let mtime = metadata.modified().ok().map(|time| {
                match time.duration_since(std::time::UNIX_EPOCH) {
                    Ok(duration) => duration.as_nanos() as i128,
                    Err(error) => -(error.duration().as_nanos() as i128),
                }
            });
            match mtime {
                Some(mtime) => {
                    field(digest, b"time");
                    field(digest, &mtime.to_be_bytes());
                }
                None => field(digest, b"time-unknown"),
            }
            if kind == b"d" && !walk(&child.path(), depth + 1, entries, queued, digest) {
                return false;
            }
        }
        true
    }
    let mut digest = Sha256::new();
    let mut entries = 0;
    let mut queued = 0;
    walk(source, 0, &mut entries, &mut queued, &mut digest);
    format!("template|v3|{}", util::hex_lower(digest.finalize()))
}

#[cfg(unix)]
fn os_str_bytes(value: &std::ffi::OsStr) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    value.as_bytes().to_vec()
}

#[cfg(windows)]
fn os_str_bytes(value: &std::ffi::OsStr) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt;
    value.encode_wide().flat_map(u16::to_be_bytes).collect()
}

#[cfg(not(any(unix, windows)))]
fn os_str_bytes(value: &std::ffi::OsStr) -> Vec<u8> {
    value.to_string_lossy().as_bytes().to_vec()
}

#[cfg(unix)]
fn symlink(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(from, to)
}
#[cfg(not(unix))]
fn symlink(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    copy_tree_bounded(from, to, 0, &mut CopyBudget { entries: 0 })
}

struct CopyBudget {
    entries: usize,
}

fn copy_tree_bounded(
    from: &std::path::Path,
    to: &std::path::Path,
    depth: usize,
    budget: &mut CopyBudget,
) -> std::io::Result<()> {
    if depth > MAX_DOTFILE_DEPTH || budget.entries >= MAX_DOTFILE_ENTRIES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "dotfile template exceeds traversal bounds",
        ));
    }
    budget.entries += 1;
    let metadata = std::fs::symlink_metadata(from)?;
    if metadata.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "template symlinks are not followed",
        ));
    }
    if metadata.is_dir() {
        std::fs::create_dir(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            copy_tree_bounded(
                &entry.path(),
                &to.join(entry.file_name()),
                depth + 1,
                budget,
            )?;
        }
        Ok(())
    } else if metadata.is_file() {
        std::fs::copy(from, to).map(|_| ())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "unsupported template entry type",
        ))
    }
}

// --- opt-in .env ------------------------------------------------------------

/// Env-var name suffixes treated as credential-shaped and **dropped** from a
/// `.env` (a repo's `.env` cannot inject a token into a pane's environment).
const CRED_SUFFIXES: &[&str] = &["_TOKEN", "_KEY", "_SECRET", "_PASSWORD"];

/// Whether `key` looks like a credential (case-insensitive suffix match).
pub fn is_credential_key(key: &str) -> bool {
    let u = key.to_ascii_uppercase();
    CRED_SUFFIXES.iter().any(|s| u.ends_with(s))
}

/// Parse `.env` content into `(KEY, VALUE)` pairs: skips blanks/`#` comments,
/// tolerates a leading `export `, requires a `KEY=VALUE` shape with an
/// identifier-safe key, and strips one layer of matching surrounding quotes.
pub fn parse_dotenv(content: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in content.lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let l = l.strip_prefix("export ").unwrap_or(l);
        let Some((k, v)) = l.split_once('=') else {
            continue;
        };
        let k = k.trim();
        if k.is_empty() || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let v = v.trim();
        let v = v
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| v.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
            .unwrap_or(v);
        out.push((k.to_string(), v.to_string()));
    }
    out
}

/// Content identity for the `.env` allowlist: lowercase hex SHA-256 of the
/// file content (64 chars). Stable across toolchains, unlike std's
/// `DefaultHasher`. Values stored by older builds (16-hex SipHash) never equal
/// a 64-hex digest, so they read as "not allowed" and the user re-approves once.
fn content_hash(s: &str) -> String {
    use sha2::{Digest, Sha256};
    util::hex_lower(Sha256::digest(s.as_bytes()))
}

fn dotenv_scope(path: &str) -> String {
    format!("dotenv:allow:{path}")
}

/// Whether the worktree `.env` at `path` (with the given `content`) has been
/// allow-listed at its *current* content hash. A changed file needs re-allowing.
pub fn dotenv_allowed(db: &Db, path: &str, content: &str) -> bool {
    db.get_ui_state(&dotenv_scope(path), "hash")
        .ok()
        .flatten()
        .as_deref()
        == Some(content_hash(content).as_str())
}

/// Allow-list a worktree `.env` at its current content hash (called by the UI on
/// explicit user approval).
pub fn allow_dotenv(db: &Db, path: &str, content: &str) -> anyhow::Result<()> {
    db.set_ui_state(&dotenv_scope(path), "hash", &content_hash(content))?;
    Ok(())
}

/// Largest worktree `.env` that is read at all.
const MAX_DOTENV_BYTES: u64 = 1 << 20;

/// Read a worktree `.env` only when it is a regular file within
/// `MAX_DOTENV_BYTES`. The file comes from the repository, so a FIFO (whose
/// open would block) or any final symlink is skipped. The open is non-blocking
/// and the type is checked on the opened handle, so the path cannot be swapped
/// between the check and the read.
fn read_dotenv(path: &std::path::Path) -> Option<String> {
    use std::io::Read as _;
    let path_metadata = std::fs::symlink_metadata(path).ok()?;
    if path_metadata.file_type().is_symlink() {
        return None;
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(
            nix::fcntl::OFlag::O_NONBLOCK.bits() | nix::fcntl::OFlag::O_NOFOLLOW.bits(),
        );
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_DOTENV_BYTES {
        return None;
    }
    let mut content = String::new();
    file.take(MAX_DOTENV_BYTES + 1)
        .read_to_string(&mut content)
        .ok()?;
    (content.len() as u64 <= MAX_DOTENV_BYTES).then_some(content)
}

/// Fold an allow-listed worktree `.env` into `overrides` at lowest precedence:
/// credential-shaped keys dropped, existing (bundle-set) keys never overridden.
fn fold_dotenv(db: &Db, worktree: &str, overrides: &mut BTreeMap<String, String>) {
    let path = std::path::Path::new(worktree).join(".env");
    let Some(content) = read_dotenv(&path) else {
        return;
    };
    let path_s = path.to_string_lossy();
    if !dotenv_allowed(db, &path_s, &content) {
        return;
    }
    for (k, v) in parse_dotenv(&content) {
        if is_credential_key(&k) {
            continue;
        }
        overrides.entry(k).or_insert(v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Account, Bundle, NamedCommand};

    #[test]
    fn refused_overlay_drops_global_and_workspace_bundles() {
        // THE-515: a shared `foo` key refuses the trusted env bundle, and the
        // global binding must not stand in for it.
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_memory().unwrap();
        for name in ["a/foo", "b/foo"] {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.join(".git")).unwrap();
            db.slug_for_repo(&path.to_string_lossy(), "foo").unwrap();
        }
        let mut cfg = Config::default();
        cfg.workspace.entry("foo".into()).or_default().env_bundle = Some("work".into());
        set_active(&db, Bind::Global, "/wt", Some("foo"), "global").unwrap();
        assert_eq!(active_name(&cfg, &db, "/wt", Some("foo")), None);
        assert!(active_chain(&cfg, &db, "/wt", Some("foo")).is_empty());
        set_active(&db, Bind::Worktree, "/wt", Some("foo"), "pinned").unwrap();
        assert_eq!(
            active_name(&cfg, &db, "/wt", Some("foo")).as_deref(),
            Some("pinned")
        );
    }

    #[test]
    fn secret_resolver_timeout_kills_a_hung_backend() {
        // D4: `run_resolver` bounds the secret-backend subprocess via
        // `output_with_timeout` so a wedged resolver can't freeze the loop. A
        // command that outlives the deadline is killed → graceful `None`; a fast
        // one returns its stdout.
        use std::time::Duration;
        let hung = ["sh".to_string(), "-c".to_string(), "sleep 5".to_string()];
        assert!(crate::sandbox::output_with_timeout(&hung, Duration::from_millis(150)).is_err());
        let fast = ["sh".to_string(), "-c".to_string(), "printf hi".to_string()];
        let (ok, out) = crate::sandbox::output_with_timeout(&fast, Duration::from_secs(5)).unwrap();
        assert!(ok);
        assert_eq!(out, "hi");
    }

    fn get<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
        env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    fn bundle_with_env(pairs: &[(&str, &str)]) -> Bundle {
        let mut b = Bundle::default();
        for (k, v) in pairs {
            b.env.insert(k.to_string(), v.to_string());
        }
        b
    }

    #[test]
    fn empty_when_nothing_bound() {
        let db = Db::open_memory().unwrap();
        let cfg = Config::default();
        let r = compose(&cfg, &db, "/wt", Some("repo"), None);
        assert!(r.overrides.is_empty() && r.mounts.is_empty() && r.block.is_empty());
    }

    #[test]
    fn resolved_env_pairs_returns_overrides() {
        let r = ResolvedEnv {
            overrides: vec![("A".into(), "1".into())],
            ..Default::default()
        };
        assert_eq!(r.env_pairs(), r.overrides);
    }

    /// THE-3123: a sprite (any non-local placement) must not receive the host
    /// path of a provider credential home, or the mounts carved for it. Other
    /// overrides still reach it, and a local spec keeps the home.
    #[test]
    fn merge_into_spec_keeps_host_provider_homes_off_remote_placements() {
        let host_home = "/home/someone/.codex";
        let resolved = ResolvedEnv {
            overrides: vec![
                ("CODEX_HOME".into(), host_home.into()),
                ("CLAUDE_CONFIG_DIR".into(), "/home/someone/.claude".into()),
                ("API_BASE".into(), "https://proxy.internal".into()),
            ],
            mounts: vec![
                Mount {
                    host: host_home.into(),
                    dest: host_home.into(),
                    ro: false,
                    cache: false,
                },
                Mount {
                    host: format!("{host_home}/config.toml"),
                    dest: format!("{host_home}/config.toml"),
                    ro: true,
                    cache: false,
                },
                Mount {
                    host: "/srv/shared".into(),
                    dest: "/srv/shared".into(),
                    ro: true,
                    cache: false,
                },
            ],
            ..Default::default()
        };

        let mut sprite = crate::sandbox::SandboxSpec {
            placement: crate::placement::Placement::Provider(crate::placement::ProviderPlacement {
                provider: "sprites".into(),
                id: "dev".into(),
                interactive_prefix: vec!["sprite".into(), "exec".into()],
                control_prefix: vec!["sprite".into(), "exec".into()],
                up_command: Vec::new(),
                down_command: Vec::new(),
            }),
            ..Default::default()
        };
        resolved.merge_into_spec(&mut sprite);
        assert!(!sprite.env_overrides.contains_key("CODEX_HOME"));
        assert!(!sprite.env_overrides.contains_key("CLAUDE_CONFIG_DIR"));
        assert_eq!(
            sprite.env_overrides.get("API_BASE").map(String::as_str),
            Some("https://proxy.internal")
        );
        let dests: Vec<&str> = sprite.mounts.iter().map(|m| m.dest.as_str()).collect();
        assert_eq!(dests, ["/srv/shared"]);

        let mut local = crate::sandbox::SandboxSpec::default();
        resolved.merge_into_spec(&mut local);
        assert_eq!(
            local.env_overrides.get("CODEX_HOME").map(String::as_str),
            Some(host_home)
        );
        assert_eq!(local.mounts.len(), 3);
    }

    #[test]
    fn remote_merge_drops_superseded_provider_home_mounts_but_keeps_local_mounts() {
        let root = tempfile::tempdir().unwrap();
        let old_home = root.path().join("account-codex");
        let replacement = root.path().join("bundle-codex");
        let shared = root.path().join("shared");
        for dir in [&old_home, &replacement, &shared] {
            std::fs::create_dir(dir).unwrap();
        }
        let old_home = old_home.to_string_lossy().into_owned();
        let replacement = replacement.to_string_lossy().into_owned();
        let shared = shared.to_string_lossy().into_owned();
        let resolved = ResolvedEnv {
            overrides: vec![
                ("CODEX_HOME".into(), replacement.clone()),
                ("API_BASE".into(), "https://proxy.internal".into()),
            ],
            mounts: vec![
                Mount {
                    host: old_home.clone(),
                    dest: old_home.clone(),
                    ro: false,
                    cache: false,
                },
                Mount {
                    host: format!("{old_home}/config.toml"),
                    dest: format!("{old_home}/config.toml"),
                    ro: true,
                    cache: false,
                },
                Mount {
                    host: shared.clone(),
                    dest: shared.clone(),
                    ro: true,
                    cache: false,
                },
            ],
            provider_home_mounts: vec![old_home.clone()],
            ..Default::default()
        };
        let mut remote = crate::sandbox::SandboxSpec {
            placement: crate::placement::Placement::Provider(crate::placement::ProviderPlacement {
                provider: "sprites".into(),
                id: "dev".into(),
                interactive_prefix: Vec::new(),
                control_prefix: Vec::new(),
                up_command: Vec::new(),
                down_command: Vec::new(),
            }),
            ..Default::default()
        };
        resolved.merge_into_spec(&mut remote);
        assert!(!remote.env_overrides.contains_key("CODEX_HOME"));
        assert_eq!(
            remote.env_overrides.get("API_BASE").map(String::as_str),
            Some("https://proxy.internal")
        );
        assert_eq!(
            remote
                .mounts
                .iter()
                .map(|mount| mount.dest.as_str())
                .collect::<Vec<_>>(),
            [shared.as_str()]
        );

        let mut local = crate::sandbox::SandboxSpec::default();
        resolved.merge_into_spec(&mut local);
        assert_eq!(local.env_overrides.get("CODEX_HOME"), Some(&replacement));
        assert_eq!(local.mounts.len(), 3);
    }

    #[test]
    fn empty_provider_home_override_does_not_drop_unrelated_mounts() {
        let root = tempfile::tempdir().unwrap();
        let account_home = root.path().join("account-codex");
        let shared = root.path().join("shared");
        std::fs::create_dir(&account_home).unwrap();
        std::fs::create_dir(&shared).unwrap();
        let account_home = account_home.to_string_lossy().into_owned();
        let shared = shared.to_string_lossy().into_owned();
        let resolved = ResolvedEnv {
            overrides: vec![("CODEX_HOME".into(), String::new())],
            mounts: vec![
                Mount {
                    host: account_home.clone(),
                    dest: account_home.clone(),
                    ro: false,
                    cache: false,
                },
                Mount {
                    host: shared.clone(),
                    dest: shared.clone(),
                    ro: true,
                    cache: false,
                },
            ],
            provider_home_mounts: vec![account_home],
            ..Default::default()
        };
        let mut remote = crate::sandbox::SandboxSpec {
            placement: crate::placement::Placement::Provider(crate::placement::ProviderPlacement {
                provider: "sprites".into(),
                id: "dev".into(),
                interactive_prefix: Vec::new(),
                control_prefix: Vec::new(),
                up_command: Vec::new(),
                down_command: Vec::new(),
            }),
            ..Default::default()
        };
        resolved.merge_into_spec(&mut remote);
        assert!(remote.mounts.iter().all(|mount| mount.dest == shared));
        assert_eq!(remote.mounts.len(), 1);
    }

    #[test]
    fn composition_tracks_superseded_provider_homes_and_empty_overrides() {
        let root = tempfile::tempdir().unwrap();
        let old_home = root.path().join("account-codex");
        let replacement = root.path().join("bundle-codex");
        let shared = root.path().join("shared");
        for dir in [&old_home, &replacement, &shared] {
            std::fs::create_dir(dir).unwrap();
        }
        let old_home = old_home.to_string_lossy().into_owned();
        let replacement = replacement.to_string_lossy().into_owned();
        let shared = shared.to_string_lossy().into_owned();
        let db = Db::open_memory().unwrap();
        let mut base = Bundle::default();
        base.config_dirs
            .insert("CODEX_HOME".into(), old_home.clone());
        base.config_dirs
            .insert("GH_CONFIG_DIR".into(), shared.clone());
        let mut later = Bundle::default();
        later.extends.push("base".into());
        later
            .config_dirs
            .insert("CODEX_HOME".into(), replacement.clone());
        let mut cfg = Config::default();
        cfg.bundle.insert("base".into(), base);
        cfg.bundle.insert("later".into(), later);
        set_active(&db, Bind::Worktree, "/wt", None, "later").unwrap();

        let resolved = compose(&cfg, &db, "/wt", None, None);
        assert_eq!(
            get(&resolved.overrides, "CODEX_HOME"),
            Some(replacement.as_str())
        );
        assert!(resolved.provider_home_mounts.contains(&old_home));
        assert!(resolved.provider_home_mounts.contains(&replacement));
        let mut remote = crate::sandbox::SandboxSpec {
            placement: crate::placement::Placement::Provider(crate::placement::ProviderPlacement {
                provider: "sprites".into(),
                id: "dev".into(),
                interactive_prefix: Vec::new(),
                control_prefix: Vec::new(),
                up_command: Vec::new(),
                down_command: Vec::new(),
            }),
            ..Default::default()
        };
        resolved.merge_into_spec(&mut remote);
        assert!(remote.mounts.iter().all(|mount| mount.dest == shared));
        assert_eq!(remote.mounts.len(), 1);

        let mut empty_override = Bundle::default();
        empty_override.extends.push("base".into());
        empty_override
            .config_dirs
            .insert("CODEX_HOME".into(), String::new());
        cfg.bundle.insert("empty".into(), empty_override);
        set_active(&db, Bind::Worktree, "/wt", None, "empty").unwrap();
        let resolved = compose(&cfg, &db, "/wt", None, None);
        assert_eq!(get(&resolved.overrides, "CODEX_HOME"), Some(""));
        assert!(resolved.provider_home_mounts.contains(&old_home));
        let mut remote = crate::sandbox::SandboxSpec {
            placement: crate::placement::Placement::Provider(crate::placement::ProviderPlacement {
                provider: "sprites".into(),
                id: "dev".into(),
                interactive_prefix: Vec::new(),
                control_prefix: Vec::new(),
                up_command: Vec::new(),
                down_command: Vec::new(),
            }),
            ..Default::default()
        };
        resolved.merge_into_spec(&mut remote);
        assert!(remote.mounts.iter().all(|mount| mount.dest == shared));
        assert_eq!(remote.mounts.len(), 1);
    }

    #[test]
    fn compose_records_an_unreadable_bundle_binding() {
        let db = Db::open_memory().unwrap();
        db.conn().execute_batch("DROP TABLE ui_state;").unwrap();

        let resolved = compose(&Config::default(), &db, "/wt", None, None);

        assert!(!resolved.unreadable.is_empty());
        assert!(
            resolved
                .unreadable
                .iter()
                .any(|line| line.contains("env-bundle binding"))
        );

        let db = Db::open_memory().unwrap();
        db.conn().execute_batch("DROP TABLE ui_state;").unwrap();
        let resolved = compose(&Config::default(), &db, "/wt", Some("repo"), None);
        assert!(
            resolved
                .unreadable
                .iter()
                .any(|line| line.contains("workspace env-bundle binding"))
        );
    }

    #[test]
    fn compose_records_an_unreadable_identity_binding() {
        let db = Db::open_memory().unwrap();
        db.conn().execute_batch("DROP TABLE ui_state;").unwrap();

        let resolved = compose(&Config::default(), &db, "/wt", None, None);

        assert!(
            resolved
                .unreadable
                .iter()
                .any(|line| line.contains("identity binding"))
        );
    }

    #[test]
    fn compose_never_folds_the_default_home_for_an_unreadable_account_pointer() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.agents.push(NamedCommand {
            backends: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
            name: "claude".into(),
            command: "claude".into(),
            hints: vec![],
            provider: None,
            harness: None,
            resume: false,
            route_via_proxy: false,
            model: None,
            env: Default::default(),
            permissions: Vec::new(),
            drawer_scope: None,
            drawer_cwd: None,
        });
        db.conn().execute_batch("DROP TABLE ui_state;").unwrap();

        let resolved = compose(&cfg, &db, "/wt", None, Some("claude"));

        assert!(
            !resolved
                .overrides
                .iter()
                .any(|(key, _)| key == "CLAUDE_CONFIG_DIR")
        );
        assert!(resolved.mounts.is_empty());
        assert!(
            resolved
                .unreadable
                .iter()
                .any(|line| line.contains("claude account selection"))
        );
    }

    #[test]
    fn compose_refuses_an_empty_adopted_account_dir_without_mounting_config_dir() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.agents.push(NamedCommand {
            backends: Vec::new(),
            name: "codex".into(),
            command: "codex".into(),
            hints: vec![],
            provider: None,
            harness: None,
            resume: false,
            route_via_proxy: false,
            model: None,
            env: Default::default(),
            permissions: Vec::new(),
            drawer_scope: None,
            drawer_cwd: None,
            failover: Default::default(),
            params: Default::default(),
        });
        cfg.accounts.push(Account {
            name: "empty".into(),
            provider: "codex".into(),
            dir: Some(String::new()),
        });
        account::set_active(&db, account::Bind::Global, "/wt", None, "codex", "empty").unwrap();

        let resolved = compose(&cfg, &db, "/wt", None, Some("codex"));
        let config_dir = crate::util::thegn_config_dir()
            .to_string_lossy()
            .into_owned();

        assert!(resolved.mounts.iter().all(|mount| mount.host != config_dir));
        assert!(
            resolved
                .overrides
                .iter()
                .all(|(key, _)| key != "CODEX_HOME")
        );
        assert!(
            resolved
                .unreadable
                .iter()
                .any(|line| line.contains("codex account selection"))
        );
    }

    #[test]
    fn compose_never_falls_back_to_default_home_for_a_shared_selected_account() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.agents.push(NamedCommand {
            backends: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
            name: "claude".into(),
            command: "claude".into(),
            hints: vec![],
            provider: None,
            harness: None,
            resume: false,
            route_via_proxy: false,
            model: None,
            env: Default::default(),
            permissions: Vec::new(),
            drawer_scope: None,
            drawer_cwd: None,
        });
        cfg.accounts.extend([
            account::Account {
                name: "first".into(),
                provider: "claude".into(),
                dir: Some("/creds/shared".into()),
            },
            account::Account {
                name: "second".into(),
                provider: "claude".into(),
                dir: Some("/creds/shared".into()),
            },
        ]);
        account::set_active(&db, account::Bind::Global, "/wt", None, "claude", "first").unwrap();

        let resolved = compose(&cfg, &db, "/wt", None, Some("claude"));

        assert!(
            !resolved
                .overrides
                .iter()
                .any(|(key, _)| key == "CLAUDE_CONFIG_DIR")
        );
        assert!(resolved.mounts.is_empty());
        assert!(resolved.unreadable.iter().any(|line| {
            line.contains("claude account selection")
                && line.contains("uniquely owned credential home")
        }));
    }

    #[test]
    fn compose_surfaces_an_ambiguous_legacy_bundle_account() {
        let _state = crate::testenv::IsolatedState::new();
        let legacy = account::managed_root().join("claude/work");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join(".credentials.json"), b"legacy").unwrap();
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.accounts.extend([
            account::Account {
                name: "Work".into(),
                provider: "claude".into(),
                dir: None,
            },
            account::Account {
                name: "work".into(),
                provider: "claude".into(),
                dir: None,
            },
        ]);
        let mut bundle = Bundle::default();
        bundle.accounts.insert("claude".into(), "Work".into());
        cfg.bundle.insert("selected".into(), bundle);
        set_active(&db, Bind::Global, "/wt", None, "selected").unwrap();

        let resolved = compose(&cfg, &db, "/wt", None, None);

        assert!(
            !resolved
                .overrides
                .iter()
                .any(|(key, _)| key == "CLAUDE_CONFIG_DIR")
        );
        assert!(
            resolved
                .unreadable
                .iter()
                .any(|line| line.contains("selected claude account") && line.contains("bundle"))
        );
        assert!(legacy.join(".credentials.json").exists());
    }

    #[test]
    fn compose_with_readable_state_records_nothing_unreadable() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.bundle
            .insert("g".into(), bundle_with_env(&[("THEGN_BUNDLE_TEST", "yes")]));
        set_active(&db, Bind::Global, "/wt", None, "g").unwrap();

        let resolved = compose(&cfg, &db, "/wt", None, None);

        assert!(resolved.unreadable.is_empty());
        assert_eq!(get(&resolved.overrides, "THEGN_BUNDLE_TEST"), Some("yes"));
    }

    #[test]
    fn bound_but_undefined_bundle_is_ignored() {
        // A binding to a name with no `[bundle.<name>]` definition warns and
        // composes to the identity (no keys), never panics.
        let db = Db::open_memory().unwrap();
        let cfg = Config::default();
        set_active(&db, Bind::Global, "/wt", None, "ghost").unwrap();
        let r = compose(&cfg, &db, "/wt", None, None);
        assert!(r.overrides.is_empty());
    }

    #[test]
    fn materialize_template_copies_tree_and_skips_missing_source() {
        use crate::config::{DotfileMode, DotfilesSpec};
        // Missing source → no-op (0), no panic.
        let missing = DotfilesSpec {
            source: "/no/such/dotfiles/dir".into(),
            mode: DotfileMode::Template,
        };
        assert!(matches!(
            materialize_dotfiles(&missing, std::path::Path::new("/tmp/tg-none"), &|_| false),
            Err(DotfilesError::SourceNotDirectory { .. })
        ));

        // Template mode copies a nested tree into the managed HOME.
        let root = std::env::temp_dir().join(format!("tg-tmpl-{}", util::now()));
        let src = root.join("src");
        std::fs::create_dir_all(src.join("nested")).unwrap();
        std::fs::write(src.join("nested").join("f"), b"hi").unwrap();
        let dest = root.join("home");
        let spec = DotfilesSpec {
            source: src.to_string_lossy().into_owned(),
            mode: DotfileMode::Template,
        };
        assert_eq!(materialize_dotfiles(&spec, &dest, &|_| false).unwrap(), 1);
        assert_eq!(std::fs::read(dest.join("nested").join("f")).unwrap(), b"hi");
        std::fs::remove_dir_all(&root).ok(); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn scope_layering_worktree_refines_workspace_and_global() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.bundle
            .insert("g".into(), bundle_with_env(&[("A", "g"), ("B", "g")]));
        cfg.bundle
            .insert("w".into(), bundle_with_env(&[("B", "w"), ("C", "w")]));
        cfg.bundle
            .insert("t".into(), bundle_with_env(&[("C", "t")]));
        set_active(&db, Bind::Global, "/wt", Some("repo"), "g").unwrap();
        set_active(&db, Bind::Workspace, "/wt", Some("repo"), "w").unwrap();
        set_active(&db, Bind::Worktree, "/wt", Some("repo"), "t").unwrap();

        let r = compose(&cfg, &db, "/wt", Some("repo"), None);
        // A only in global; B overridden by workspace; C overridden by worktree.
        assert_eq!(get(&r.overrides, "A"), Some("g"));
        assert_eq!(get(&r.overrides, "B"), Some("w"));
        assert_eq!(get(&r.overrides, "C"), Some("t"));
    }

    #[test]
    fn workspace_config_env_bundle_beats_pointer() {
        let db = Db::open_memory().unwrap();
        db.slug_for_repo("/src/repo", "repo").unwrap();
        let mut cfg = Config::default();
        cfg.bundle
            .insert("cfg".into(), bundle_with_env(&[("X", "cfg")]));
        cfg.bundle
            .insert("ptr".into(), bundle_with_env(&[("X", "ptr")]));
        let workspace = cfg.workspace.entry("repo".into()).or_default();
        workspace.repo_path = Some("/src/repo".into());
        workspace.env_bundle = Some("cfg".into());
        // A ui_state workspace pointer also exists, but config wins.
        set_active(&db, Bind::Workspace, "/wt", Some("repo"), "ptr").unwrap();
        let r = compose(&cfg, &db, "/wt", Some("repo"), None);
        assert_eq!(get(&r.overrides, "X"), Some("cfg"));
    }

    #[test]
    fn extends_chain_merges_parents_first() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.bundle.insert(
            "base".into(),
            bundle_with_env(&[("A", "base"), ("B", "base")]),
        );
        let mut work = bundle_with_env(&[("B", "work"), ("C", "work")]);
        work.extends = vec!["base".into()];
        cfg.bundle.insert("work".into(), work);
        set_active(&db, Bind::Global, "/wt", None, "work").unwrap();
        let r = compose(&cfg, &db, "/wt", None, None);
        assert_eq!(get(&r.overrides, "A"), Some("base")); // inherited
        assert_eq!(get(&r.overrides, "B"), Some("work")); // child overrides parent
        assert_eq!(get(&r.overrides, "C"), Some("work"));
    }

    #[test]
    fn extends_cycle_fails_bundle_admission() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        let mut a = bundle_with_env(&[("A", "a")]);
        a.extends = vec!["b".into()];
        let mut b = bundle_with_env(&[("B", "b")]);
        b.extends = vec!["a".into()];
        cfg.bundle.insert("a".into(), a);
        cfg.bundle.insert("b".into(), b);
        set_active(&db, Bind::Global, "/wt", None, "a").unwrap();
        let r = compose(&cfg, &db, "/wt", None, None);
        assert!(r.overrides.is_empty());
        assert!(r.unreadable.iter().any(|error| error.contains("cycle")));
    }

    #[test]
    fn accounts_fold_to_provider_home_var() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.accounts.push(Account {
            name: "work".into(),
            provider: "claude".into(),
            dir: Some("/creds/claude-work".into()),
        });
        let mut b = Bundle::default();
        b.accounts.insert("claude".into(), "work".into());
        cfg.bundle.insert("work".into(), b);
        set_active(&db, Bind::Global, "/wt", None, "work").unwrap();
        let r = compose(&cfg, &db, "/wt", None, None);
        assert_eq!(
            get(&r.overrides, "CLAUDE_CONFIG_DIR"),
            Some("/creds/claude-work")
        );
        // Credential home is path-preservingly mounted and requested for creation
        // even though it doesn't exist on disk yet.
        assert!(
            r.mounts
                .iter()
                .any(|m| m.dest == "/creds/claude-work" && !m.ro)
        );
        assert!(r.ensure_dirs.iter().any(|d| d == "/creds/claude-work"));
    }

    #[test]
    fn legacy_account_selection_folds_when_no_bundle_sets_it() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.agents.push(NamedCommand {
            backends: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
            name: "claude".into(),
            command: "claude".into(),
            hints: vec![],
            provider: None,
            harness: None,
            resume: false,
            route_via_proxy: false,
            model: None,
            env: Default::default(),
            permissions: Vec::new(),
            drawer_scope: None,
            drawer_cwd: None,
        });
        cfg.accounts.push(Account {
            name: "work".into(),
            provider: "claude".into(),
            dir: Some("/creds/claude-work".into()),
        });
        account::set_active(&db, account::Bind::Global, "/wt", None, "claude", "work").unwrap();
        // No bundle bound at all — the legacy account still reaches the child.
        let r = compose(&cfg, &db, "/wt", None, Some("claude"));
        assert_eq!(
            get(&r.overrides, "CLAUDE_CONFIG_DIR"),
            Some("/creds/claude-work")
        );
    }

    #[test]
    fn unmanaged_agent_carves_inherited_config_dir_writable() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.agents.push(NamedCommand {
            backends: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
            name: "claude".into(),
            command: "claude".into(),
            hints: vec![],
            provider: None,
            harness: None,
            resume: false,
            route_via_proxy: false,
            model: None,
            env: Default::default(),
            permissions: Vec::new(),
            drawer_scope: None,
            drawer_cwd: None,
        });
        // No `[[accounts]]` for claude and no active pointer: thegn doesn't
        // manage it. The agent's runtime state in its inherited config dir
        // (existing on disk) must still be folded read-write so it can write
        // session-env etc. under a read-only $HOME; its settings must not.
        let dir = std::env::temp_dir().join(format!("tg-unmanaged-cfg-{}", crate::util::now()));
        std::fs::create_dir_all(dir.join("todos")).unwrap();
        std::fs::create_dir_all(dir.join("hooks")).unwrap();
        std::fs::write(dir.join("settings.json"), b"{}").unwrap();
        std::fs::write(dir.join(".credentials.json"), b"{}").unwrap();
        let dir_s = dir.to_string_lossy().into_owned();
        let r = {
            let _env = crate::testenv::EnvGuard::set(&[("CLAUDE_CONFIG_DIR", dir_s.as_str())]);
            compose(&cfg, &db, "/wt", None, Some("claude"))
        };
        std::fs::remove_dir_all(&dir).ok(); // best-effort: test cleanup: scratch removal must never fail the test

        assert_eq!(get(&r.overrides, "CLAUDE_CONFIG_DIR"), Some(dir_s.as_str()));
        let rw = |name: &str| {
            let path = dir.join(name).to_string_lossy().into_owned();
            r.mounts.iter().any(|m| m.dest == path && !m.ro)
        };
        assert!(rw("todos"), "runtime state must be a read-write overmount");
        assert!(
            rw(".credentials.json"),
            "the login file is refreshed in place"
        );
        assert!(!rw("settings.json"), "settings stay read-only");
        assert!(!rw("hooks"), "hooks stay read-only");
        assert!(
            !r.mounts.iter().any(|m| m.dest == dir_s),
            "the whole config dir is never carved"
        );
    }

    #[test]
    fn config_dirs_redirect_and_secret_scheme_is_skipped() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.secrets
            .resolvers
            .insert("pass".into(), "pass show {ref}".into());
        let mut b = Bundle::default();
        b.config_dirs
            .insert("GIT_CONFIG_GLOBAL".into(), "/etc/gitconfig-work".into());
        b.env.insert("TOK".into(), "pass:work/tok".into()); // needs Phase 1c → skipped now
        b.env.insert("URL".into(), "https://proxy.internal".into()); // scheme not a resolver
        cfg.bundle.insert("work".into(), b);
        set_active(&db, Bind::Global, "/wt", None, "work").unwrap();
        let r = compose(&cfg, &db, "/wt", None, None);
        assert_eq!(
            get(&r.overrides, "GIT_CONFIG_GLOBAL"),
            Some("/etc/gitconfig-work")
        );
        assert_eq!(get(&r.overrides, "URL"), Some("https://proxy.internal"));
        assert_eq!(
            get(&r.overrides, "TOK"),
            None,
            "unresolved secret must not inject raw ref"
        );
    }

    #[test]
    fn secret_resolver_runs_at_launch_and_degrades_on_failure() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        // A safe resolver that just echoes its ref — proves dispatch + capture.
        cfg.secrets
            .resolvers
            .insert("echoref".into(), "printf '%s' 'val-{ref}'".into());
        // A resolver that always fails — must degrade (skip), never block.
        cfg.secrets.resolvers.insert("boom".into(), "exit 3".into());
        let mut b = Bundle::default();
        b.env.insert("TOK".into(), "echoref:secret/id".into());
        b.env.insert("BAD".into(), "boom:whatever".into());
        cfg.bundle.insert("work".into(), b);
        set_active(&db, Bind::Global, "/wt", None, "work").unwrap();

        // Static compose skips secret schemes entirely.
        let stat = compose(&cfg, &db, "/wt", None, None);
        assert_eq!(get(&stat.overrides, "TOK"), None);

        // Launch compose dispatches the resolver…
        let launched = compose_at_launch(&cfg, &db, "/wt", None, None);
        assert_eq!(get(&launched.overrides, "TOK"), Some("val-secret/id"));
        // …and a failing resolver is skipped, not fatal.
        assert_eq!(get(&launched.overrides, "BAD"), None);
    }

    #[test]
    fn tier3_managed_home_folds_home_override_and_ensure() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        let b = Bundle {
            home: "managed".into(),
            ..Bundle::default()
        };
        cfg.bundle.insert("work".into(), b);
        set_active(&db, Bind::Global, "/wt", None, "work").unwrap();
        let r = compose(&cfg, &db, "/wt", None, None);
        let home = managed_home_checked(&cfg, "work")
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(get(&r.overrides, "HOME"), Some(home.as_str()));
        assert!(r.ensure_dirs.iter().any(|d| d == &home));
        assert!(r.mounts.iter().any(|m| m.dest == home));
    }

    #[test]
    fn ambiguous_managed_home_aliases_are_not_folded() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        let spec = crate::config::DotfilesSpec {
            source: "/templates".into(),
            ..Default::default()
        };
        for name in ["work/a", "work-a"] {
            cfg.bundle.insert(
                name.into(),
                Bundle {
                    home: "managed".into(),
                    dotfiles: Some(spec.clone()),
                    ..Bundle::default()
                },
            );
        }
        set_active(&db, Bind::Global, "/wt", None, "work/a").unwrap();
        let resolved = compose(&cfg, &db, "/wt", None, None);
        assert_eq!(get(&resolved.overrides, "HOME"), None);
        assert!(resolved.ensure_dirs.is_empty());
        assert!(managed_home_checked(&cfg, "work/a").is_none());
        assert!(dotfile_targets(&cfg, &resolved).is_empty());

        let mut punctuation = Config::default();
        punctuation.bundle.insert("!!!".into(), Bundle::default());
        assert!(managed_home_checked(&punctuation, "!!!").is_none());
        let overlong = "a".repeat(300);
        let mut overlong_cfg = Config::default();
        overlong_cfg
            .bundle
            .insert(overlong.clone(), Bundle::default());
        assert!(managed_home_checked(&overlong_cfg, &overlong).is_none());
        let mut valid = Config::default();
        valid.bundle.insert("work".into(), Bundle::default());
        assert!(managed_home_checked(&valid, "work").is_some());
    }

    #[test]
    fn managed_home_identity_is_versioned_and_zone_bound() {
        let mut cfg = Config::default();
        cfg.bundle.insert(
            "client-a".into(),
            Bundle {
                zone: "client-a".into(),
                ..Bundle::default()
            },
        );
        cfg.bundle.insert(
            "client-b".into(),
            Bundle {
                zone: "client-b".into(),
                ..Bundle::default()
            },
        );

        let client_a = managed_home_checked(&cfg, "client-a").unwrap();
        let client_b = managed_home_checked(&cfg, "client-b").unwrap();
        assert_ne!(client_a, client_b);
        assert!(
            client_a
                .parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("v1-client-a-")
        );

        cfg.bundle.get_mut("client-a").unwrap().zone = "renamed-zone".into();
        assert_ne!(client_a, managed_home_checked(&cfg, "client-a").unwrap());
    }

    #[test]
    fn managed_home_identity_tracks_inherited_policy() {
        let mut cfg = Config::default();
        cfg.bundle.insert("base".into(), Bundle::default());
        cfg.bundle.insert(
            "leaf".into(),
            Bundle {
                extends: vec!["base".into()],
                ..Bundle::default()
            },
        );
        let before = managed_home_checked(&cfg, "leaf").unwrap();
        cfg.bundle
            .get_mut("base")
            .unwrap()
            .env
            .insert("POLICY".into(), "changed".into());
        assert_ne!(before, managed_home_checked(&cfg, "leaf").unwrap());

        cfg.identities.insert(
            "credentials".into(),
            crate::config::IdentityConfig {
                gh: crate::config::IdentityGh {
                    config: "~/.config/gh/a".into(),
                },
                ..Default::default()
            },
        );
        cfg.bundle.get_mut("leaf").unwrap().identity = "credentials".into();
        let before_identity_change = managed_home_checked(&cfg, "leaf").unwrap();
        cfg.identities.get_mut("credentials").unwrap().gh.config = "~/.config/gh/b".into();
        assert_ne!(
            before_identity_change,
            managed_home_checked(&cfg, "leaf").unwrap()
        );
    }

    #[test]
    fn managed_home_refuses_existing_legacy_slug_tree() {
        let state = tempfile::tempdir().unwrap();
        let state_path = state.path().to_string_lossy().into_owned();
        let _env = crate::testenv::EnvGuard::set(&[("XDG_STATE_HOME", &state_path)]);
        let mut cfg = Config::default();
        cfg.bundle.insert("client-a".into(), Bundle::default());
        let legacy_slug = util::slugify("client-a");
        let legacy = util::xdg_state_home()
            .join("thegn")
            .join("bundles")
            .join(legacy_slug)
            .join("home");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("keep"), b"legacy owner data").unwrap();

        assert!(managed_home_checked(&cfg, "client-a").is_none());
        assert_eq!(
            std::fs::read(legacy.join("keep")).unwrap(),
            b"legacy owner data"
        );
    }

    #[test]
    fn composed_managed_homes_are_reused_for_dotfile_targets() {
        let state = tempfile::tempdir().unwrap();
        let state_path = state.path().to_string_lossy().into_owned();
        let _env = crate::testenv::EnvGuard::set(&[("XDG_STATE_HOME", &state_path)]);
        let db = Db::open_memory().unwrap();
        let spec = crate::config::DotfilesSpec {
            source: "/templates".into(),
            ..Default::default()
        };
        let mut cfg = Config::default();
        cfg.bundle.insert(
            "base".into(),
            Bundle {
                home: "managed".into(),
                dotfiles: Some(spec.clone()),
                ..Bundle::default()
            },
        );
        cfg.bundle.insert(
            "leaf".into(),
            Bundle {
                extends: vec!["base".into()],
                home: "managed".into(),
                dotfiles: Some(spec),
                ..Bundle::default()
            },
        );
        set_active(&db, Bind::Global, "/wt", None, "leaf").unwrap();

        let resolved = compose(&cfg, &db, "/wt", None, None);
        let base_home = managed_home_checked(&cfg, "base").unwrap();
        let leaf_home = managed_home_checked(&cfg, "leaf").unwrap();
        assert_ne!(base_home, leaf_home);
        let base_s = base_home.to_string_lossy().into_owned();
        let leaf_s = leaf_home.to_string_lossy().into_owned();
        assert_eq!(get(&resolved.overrides, "HOME"), Some(leaf_s.as_str()));
        assert!(resolved.ensure_dirs.iter().any(|d| d == &base_s));
        assert!(resolved.ensure_dirs.iter().any(|d| d == &leaf_s));
        assert!(resolved.mounts.iter().any(|m| m.dest == base_s));
        assert!(resolved.mounts.iter().any(|m| m.dest == leaf_s));

        let targets = dotfile_targets(&cfg, &resolved);
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].1, base_home);
        assert_eq!(targets[1].1, leaf_home);

        // dotfile_targets consumes the composition snapshot instead of
        // re-resolving each authorized HOME against a changed bundle table.
        cfg.bundle.insert("base!".into(), Bundle::default());
        cfg.bundle.insert("leaf!".into(), Bundle::default());
        let cached = dotfile_targets(&cfg, &resolved);
        assert_eq!(cached.len(), 2);
        assert_eq!(cached[0].1, base_home);
        assert_eq!(cached[1].1, leaf_home);
    }

    #[test]
    fn composed_managed_chain_refuses_existing_legacy_parent_home() {
        let state = tempfile::tempdir().unwrap();
        let state_path = state.path().to_string_lossy().into_owned();
        let _env = crate::testenv::EnvGuard::set(&[("XDG_STATE_HOME", &state_path)]);
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.bundle.insert(
            "base".into(),
            Bundle {
                home: "managed".into(),
                ..Bundle::default()
            },
        );
        cfg.bundle.insert(
            "leaf".into(),
            Bundle {
                extends: vec!["base".into()],
                home: "managed".into(),
                ..Bundle::default()
            },
        );
        let legacy = util::xdg_state_home()
            .join("thegn")
            .join("bundles")
            .join(util::slugify("base"))
            .join("home");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("keep"), b"legacy owner data").unwrap();
        set_active(&db, Bind::Global, "/wt", None, "leaf").unwrap();

        let resolved = compose(&cfg, &db, "/wt", None, None);
        assert!(
            resolved
                .unreadable
                .iter()
                .any(|error| error.contains("managed HOME"))
        );
        assert!(resolved.authorized.is_empty());
        assert!(resolved.overrides.is_empty());
        assert!(dotfile_targets(&cfg, &resolved).is_empty());
        assert_eq!(
            std::fs::read(legacy.join("keep")).unwrap(),
            b"legacy owner data"
        );
    }

    #[test]
    fn namespaced_home_does_not_overwrite_version_shaped_legacy_slug() {
        let state = tempfile::tempdir().unwrap();
        let state_path = state.path().to_string_lossy().into_owned();
        let _env = crate::testenv::EnvGuard::set(&[("XDG_STATE_HOME", &state_path)]);
        let mut cfg = Config::default();
        cfg.bundle.insert("client-a".into(), Bundle::default());
        let legacy = util::xdg_state_home()
            .join("thegn")
            .join("bundles")
            .join("v1-client-a-0123456789abcdef")
            .join("home");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("keep"), b"version-shaped legacy data").unwrap();

        let managed = managed_home_checked(&cfg, "client-a").unwrap();
        assert_ne!(managed, legacy);
        assert_eq!(
            std::fs::read(legacy.join("keep")).unwrap(),
            b"version-shaped legacy data"
        );
    }

    #[test]
    fn bundle_graph_rejects_invalid_references_cycles_and_normalized_aliases() {
        let mut cfg = Config::default();
        cfg.bundle.insert(
            "a".into(),
            Bundle {
                extends: vec!["missing".into()],
                ..Bundle::default()
            },
        );
        assert!(validate_bundle_graph(&cfg, &["a".into()]).is_err());

        cfg.bundle.clear();
        cfg.bundle.insert(
            "a".into(),
            Bundle {
                extends: vec!["b".into()],
                ..Bundle::default()
            },
        );
        cfg.bundle.insert(
            "b".into(),
            Bundle {
                extends: vec!["a".into()],
                ..Bundle::default()
            },
        );
        assert!(validate_bundle_graph(&cfg, &["a".into()]).is_err());

        cfg.bundle.clear();
        cfg.bundle.insert("work/a".into(), Bundle::default());
        cfg.bundle.insert("work-a".into(), Bundle::default());
        assert!(validate_bundle_graph(&cfg, &["work/a".into()]).is_err());

        cfg.bundle.clear();
        cfg.bundle.insert("Build".into(), Bundle::default());
        cfg.bundle.insert("build".into(), Bundle::default());
        assert!(validate_bundle_graph(&cfg, &["Build".into()]).is_err());

        cfg.bundle.clear();
        cfg.bundle.insert("café".into(), Bundle::default());
        cfg.bundle.insert("cafe\u{301}".into(), Bundle::default());
        assert!(validate_bundle_graph(&cfg, &["café".into()]).is_err());
    }

    #[test]
    fn bundle_graph_rejects_reserved_names_and_cross_zone_ancestry() {
        let mut cfg = Config::default();
        cfg.bundle
            .insert(".thegn-dotfiles.json".into(), Bundle::default());
        assert!(validate_bundle_graph(&cfg, &[".thegn-dotfiles.json".into()]).is_err());

        cfg.bundle.clear();
        let marker_dir = tempfile::tempdir().unwrap();
        let marker = marker_dir.path().join("resolver-ran");
        let marker_s = marker.to_string_lossy().into_owned();
        cfg.secrets
            .resolvers
            .insert("touchmark".into(), format!("touch {marker_s}"));
        cfg.bundle.insert(
            "private".into(),
            Bundle {
                zone: "a".into(),
                env: [("TOKEN".into(), "touchmark:secret".into())].into(),
                ..Bundle::default()
            },
        );
        cfg.bundle.insert(
            "child".into(),
            Bundle {
                extends: vec!["private".into()],
                zone: "b".into(),
                ..Bundle::default()
            },
        );
        let db = Db::open_memory().unwrap();
        set_active(&db, Bind::Global, "/wt", None, "child").unwrap();
        let result = compose_at_launch(&cfg, &db, "/wt", None, None);
        assert!(
            result
                .unreadable
                .iter()
                .any(|error| error.contains("across credential zones"))
        );
        assert!(
            !marker.exists(),
            "rejected ancestry must not run its resolver"
        );
    }

    #[cfg(unix)]
    #[test]
    fn materialize_refuses_symlinked_home_without_touching_target() {
        use crate::config::{DotfileMode, DotfilesSpec};
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let outside = root.path().join("outside");
        let home = root.path().join("home");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(source.join(".bashrc"), "test").unwrap();
        symlink(&outside, &home).unwrap();
        let spec = DotfilesSpec {
            source: source.to_string_lossy().into_owned(),
            mode: DotfileMode::Template,
        };

        assert!(matches!(
            materialize_dotfiles(&spec, &home, &|_| false),
            Err(DotfilesError::HomeUnusable { .. })
        ));
        assert!(std::fs::read_dir(&outside).unwrap().next().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn materialize_allows_symlinked_ancestor_above_bundles() {
        use crate::config::{DotfileMode, DotfilesSpec};
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("real");
        let link = root.path().join("link");
        let source = root.path().join("source");
        std::fs::create_dir(&real).unwrap();
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join(".bashrc"), "test").unwrap();
        symlink(&real, &link).unwrap();
        let home = link.join("bundles").join("work").join("home");
        let spec = DotfilesSpec {
            source: source.to_string_lossy().into_owned(),
            mode: DotfileMode::Template,
        };

        assert_eq!(materialize_dotfiles(&spec, &home, &|_| false).unwrap(), 1);
        assert_eq!(
            std::fs::read_to_string(real.join("bundles/work/home/.bashrc")).unwrap(),
            "test"
        );
    }

    #[cfg(unix)]
    #[test]
    fn materialize_accepts_symlinked_configured_source_root() {
        use crate::config::{DotfileMode, DotfilesSpec};
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let source_link = root.path().join("dotfiles");
        let home = root.path().join("bundles/work/home");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join(".bashrc"), "test").unwrap();
        symlink(&source, &source_link).unwrap();
        let spec = DotfilesSpec {
            source: source_link.to_string_lossy().into_owned(),
            mode: DotfileMode::Template,
        };

        assert_eq!(materialize_dotfiles(&spec, &home, &|_| false).unwrap(), 1);
        assert_eq!(
            std::fs::read_to_string(home.join(".bashrc")).unwrap(),
            "test"
        );
    }

    #[cfg(unix)]
    #[test]
    fn materialize_refuses_signature_symlink_without_touching_target() {
        use crate::config::{DotfileMode, DotfilesSpec};
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let home = root.path().join("bundles/work/home");
        let target = root.path().join("signature-target");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(source.join(".bashrc"), "test").unwrap();
        std::fs::write(&target, "keep").unwrap();
        symlink(&target, &home.join(".thegn-dotfiles.json")).unwrap();
        let spec = DotfilesSpec {
            source: source.to_string_lossy().into_owned(),
            mode: DotfileMode::Template,
        };

        assert!(matches!(
            materialize_dotfiles(&spec, &home, &|_| false),
            Err(DotfilesError::SignatureNotRegular { .. })
        ));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        assert!(!home.join(".bashrc").exists());
    }

    #[test]
    fn dotfiles_signature_write_failure_is_reported() {
        let root = tempfile::tempdir().unwrap();
        let signature = root.path().join("signature");
        std::fs::create_dir(&signature).unwrap();

        assert!(matches!(
            write_dotfiles_signature(&signature, "signature"),
            Err(DotfilesError::SignatureWrite { .. })
        ));
    }

    #[test]
    fn materialize_refuses_regular_file_bundle_component() {
        use crate::config::{DotfileMode, DotfilesSpec};
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let bundles = root.path().join("bundles");
        let slug = bundles.join("work");
        let home = slug.join("home");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&bundles).unwrap();
        std::fs::write(source.join(".bashrc"), "test").unwrap();
        std::fs::write(&slug, "keep").unwrap();
        let spec = DotfilesSpec {
            source: source.to_string_lossy().into_owned(),
            mode: DotfileMode::Template,
        };

        assert!(matches!(
            materialize_dotfiles(&spec, &home, &|_| false),
            Err(DotfilesError::HomeUnusable { .. })
        ));
        assert_eq!(std::fs::read_to_string(&slug).unwrap(), "keep");
    }

    #[cfg(unix)]
    #[test]
    fn template_copy_skips_symlinks_and_does_not_cache_partial_success() {
        use crate::config::{DotfileMode, DotfilesSpec};
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let outside = root.path().join("outside");
        let home = root.path().join("home");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(source.join(".bashrc"), "export X=1\n").unwrap();
        std::fs::write(outside.join("secret.txt"), "secret").unwrap();
        symlink(&outside, &source.join("link")).unwrap();
        let spec = DotfilesSpec {
            source: source.to_string_lossy().into_owned(),
            mode: DotfileMode::Template,
        };

        assert!(matches!(
            materialize_dotfiles(&spec, &home, &|_| false),
            Err(DotfilesError::Stage(_))
        ));
        assert!(!home.join(".bashrc").exists());
        assert!(!home.join("link/secret.txt").exists());
        assert!(!home.join(".thegn-dotfiles.json").exists());
        assert!(matches!(
            materialize_dotfiles(&spec, &home, &|_| false),
            Err(DotfilesError::Stage(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn unsupported_template_entry_preserves_existing_target() {
        use crate::config::{DotfileMode, DotfilesSpec};
        use std::os::unix::net::UnixListener;
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let home = root.path().join("home");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&home).unwrap();
        std::fs::write(source.join(".bashrc"), "new").unwrap();
        std::fs::write(home.join("unsupported"), "keep").unwrap();
        let listener = UnixListener::bind(source.join("unsupported")).unwrap();
        let spec = DotfilesSpec {
            source: source.to_string_lossy().into_owned(),
            mode: DotfileMode::Template,
        };

        assert!(matches!(
            materialize_dotfiles(&spec, &home, &|_| false),
            Err(DotfilesError::Stage(_))
        ));
        assert_eq!(
            std::fs::read_to_string(home.join("unsupported")).unwrap(),
            "keep"
        );
        assert!(!home.join(".thegn-dotfiles.json").exists());
        drop(listener);
    }

    #[cfg(unix)]
    #[test]
    fn dangling_template_symlink_does_not_write_signature() {
        use crate::config::{DotfileMode, DotfilesSpec};
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let home = root.path().join("home");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join(".bashrc"), "export X=1\n").unwrap();
        symlink(&root.path().join("missing"), &source.join("dangling")).unwrap();
        let spec = DotfilesSpec {
            source: source.to_string_lossy().into_owned(),
            mode: DotfileMode::Template,
        };

        assert!(matches!(
            materialize_dotfiles(&spec, &home, &|_| false),
            Err(DotfilesError::Stage(_))
        ));
        assert!(!home.join(".bashrc").exists());
        assert!(!home.join(".thegn-dotfiles.json").exists());
        assert!(std::fs::read_dir(&home).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".thegn-stage-")
        }));
        assert!(matches!(
            materialize_dotfiles(&spec, &home, &|_| false),
            Err(DotfilesError::Stage(_))
        ));
        assert!(!home.join(".bashrc").exists());
        assert!(!home.join(".thegn-dotfiles.json").exists());
        assert!(std::fs::read_dir(&home).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".thegn-stage-")
        }));
    }

    #[test]
    fn dotfiles_source_cannot_publish_internal_metadata_name() {
        use crate::config::{DotfileMode, DotfilesSpec};
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let home = root.path().join("home");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join(".thegn-dotfiles.json"), b"attacker metadata").unwrap();
        let spec = DotfilesSpec {
            source: source.to_string_lossy().into_owned(),
            mode: DotfileMode::Symlink,
        };

        assert!(matches!(
            materialize_dotfiles(&spec, &home, &|_| false),
            Err(DotfilesError::Stage(_))
        ));
        assert!(!home.join(".thegn-dotfiles.json").exists());
    }

    #[test]
    fn template_copy_enforces_depth_and_entry_limits() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let dest = root.path().join("dest");
        std::fs::write(&source, "content").unwrap();

        let mut full_budget = CopyBudget {
            entries: MAX_DOTFILE_ENTRIES,
        };
        assert!(copy_tree_bounded(&source, &dest, 0, &mut full_budget).is_err());

        let mut empty_budget = CopyBudget { entries: 0 };
        assert!(
            copy_tree_bounded(&source, &dest, MAX_DOTFILE_DEPTH + 1, &mut empty_budget).is_err()
        );
    }

    #[test]
    fn signature_entry_enumeration_stops_at_limit_plus_one() {
        let mut queued = 0;
        let mut enumerated = 0;
        let mut overflow = 0;
        let result = collect_bounded_entries(
            (0..MAX_DOTFILE_ENTRIES + 100).map(|n| {
                enumerated += 1;
                Ok(n)
            }),
            &mut queued,
            || overflow += 1,
        );

        assert!(result.is_none());
        assert_eq!(queued, MAX_DOTFILE_ENTRIES);
        assert_eq!(enumerated, MAX_DOTFILE_ENTRIES + 1);
        assert_eq!(overflow, 1);
    }

    #[test]
    fn dotfile_targets_only_authorized_bundles_and_rejects_ambiguous_homes() {
        use crate::config::DotfilesSpec;
        let mut foreign = zoned_bundle("clientA", "A_KEY", "secret");
        foreign.dotfiles = Some(DotfilesSpec {
            source: "/foreign".into(),
            ..Default::default()
        });
        let mut shared = bundle_with_env(&[("EDITOR", "vim")]);
        shared.dotfiles = Some(DotfilesSpec {
            source: "/shared".into(),
            ..Default::default()
        });
        let (db, cfg) = zoned_setup(
            &[("foreign", foreign), ("shared", shared)],
            "/repo",
            "/repo/wt",
            Some("clientB"),
        );
        set_active(&db, Bind::Worktree, "/repo/wt", Some("repo"), "foreign").unwrap();
        set_active(&db, Bind::Global, "/repo/wt", Some("repo"), "shared").unwrap();
        let resolved = compose(&cfg, &db, "/repo/wt", Some("repo"), None);
        let targets = dotfile_targets(&cfg, &resolved);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].0.source, "/shared");
        assert_eq!(resolved.authorized, vec!["shared"]);
    }

    #[test]
    fn materialize_dotfiles_symlinks_and_is_idempotent() {
        use crate::config::{DotfileMode, DotfilesSpec};
        let root = std::env::temp_dir().join(format!("tg-dotfiles-{}", util::now()));
        let src = root.join("src");
        let dest = root.join("home");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join(".bashrc"), b"export X=1\n").unwrap();
        let spec = DotfilesSpec {
            source: src.to_string_lossy().into_owned(),
            mode: DotfileMode::Symlink,
        };
        // First run materializes one entry…
        assert_eq!(materialize_dotfiles(&spec, &dest, &|_| false).unwrap(), 1);
        assert!(dest.join(".bashrc").exists());
        // …the second is a no-op (unchanged signature).
        assert_eq!(materialize_dotfiles(&spec, &dest, &|_| false).unwrap(), 0);
        std::fs::remove_dir_all(&root).ok(); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn failed_staging_keeps_the_prior_home() {
        use crate::config::{DotfileMode, DotfilesSpec};
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let home = root.path().join("bundle/home");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("a.txt"), "one").unwrap();
        let spec = DotfilesSpec {
            source: source.to_string_lossy().into_owned(),
            mode: DotfileMode::Template,
        };
        assert_eq!(materialize_dotfiles(&spec, &home, &|_| false).unwrap(), 1);
        let signature = std::fs::read(home.join(".thegn-dotfiles.json")).unwrap();

        std::fs::write(source.join("a.txt"), "two").unwrap();
        let mut deep = source.join("deep");
        std::fs::create_dir(&deep).unwrap();
        for _ in 0..=MAX_DOTFILE_DEPTH {
            deep = deep.join("nested");
            std::fs::create_dir(&deep).unwrap();
        }

        assert!(matches!(
            materialize_dotfiles(&spec, &home, &|_| false),
            Err(DotfilesError::Stage(_))
        ));
        assert_eq!(std::fs::read_to_string(home.join("a.txt")).unwrap(), "one");
        assert_eq!(
            std::fs::read(home.join(".thegn-dotfiles.json")).unwrap(),
            signature
        );
        assert!(std::fs::read_dir(&home).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".thegn-stage-")
        }));
    }

    #[test]
    fn publish_replaces_entries_and_keeps_runtime_state() {
        use crate::config::{DotfileMode, DotfilesSpec};
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let home = root.path().join("bundle/home");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("a.txt"), "one").unwrap();
        let spec = DotfilesSpec {
            source: source.to_string_lossy().into_owned(),
            mode: DotfileMode::Template,
        };
        assert_eq!(materialize_dotfiles(&spec, &home, &|_| false).unwrap(), 1);
        std::fs::write(home.join(".bash_history"), "runtime").unwrap();
        std::fs::write(source.join("a.txt"), "two").unwrap();
        let modified = std::fs::File::open(source.join("a.txt")).unwrap();
        modified
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(3))
            .unwrap();

        assert_eq!(materialize_dotfiles(&spec, &home, &|_| false).unwrap(), 1);
        assert_eq!(std::fs::read_to_string(home.join("a.txt")).unwrap(), "two");
        assert_eq!(
            std::fs::read_to_string(home.join(".bash_history")).unwrap(),
            "runtime"
        );
        assert!(home.join(".thegn-dotfiles.json").is_file());
    }

    #[test]
    fn stale_stage_residue_is_swept() {
        use crate::config::{DotfileMode, DotfilesSpec};
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let home = root.path().join("bundle/home");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("a.txt"), "value").unwrap();
        let spec = DotfilesSpec {
            source: source.to_string_lossy().into_owned(),
            mode: DotfileMode::Template,
        };
        assert_eq!(materialize_dotfiles(&spec, &home, &|_| false).unwrap(), 1);
        std::fs::write(home.join(".thegn-stage-x-a.txt"), "residue").unwrap();

        assert!(matches!(
            materialize_dotfiles(&spec, &home, &|_| false),
            Ok(0)
        ));
        assert!(!home.join(".thegn-stage-x-a.txt").exists());
    }

    #[test]
    fn directory_target_is_replaced_without_a_gap() {
        use crate::config::{DotfileMode, DotfilesSpec};
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let home = root.path().join("bundle/home");
        std::fs::create_dir_all(source.join("cfg")).unwrap();
        std::fs::write(source.join("cfg/new"), "new").unwrap();
        std::fs::create_dir_all(home.join("cfg")).unwrap();
        std::fs::write(home.join("cfg/old"), "old").unwrap();
        let spec = DotfilesSpec {
            source: source.to_string_lossy().into_owned(),
            mode: DotfileMode::Template,
        };

        assert_eq!(materialize_dotfiles(&spec, &home, &|_| false).unwrap(), 1);
        assert!(!home.join("cfg/old").exists());
        assert_eq!(
            std::fs::read_to_string(home.join("cfg/new")).unwrap(),
            "new"
        );
        assert!(std::fs::read_dir(&home).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".thegn-old-")
        }));
    }

    #[cfg(unix)]
    #[test]
    fn directory_stage_replaces_a_file_or_symlink_target() {
        use crate::config::{DotfileMode, DotfilesSpec};
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let home = root.path().join("bundle/home");
        let outside = root.path().join("outside");
        std::fs::create_dir_all(source.join("from_file")).unwrap();
        std::fs::create_dir_all(source.join("from_link")).unwrap();
        std::fs::write(source.join("from_file/new"), "from file target").unwrap();
        std::fs::write(source.join("from_link/new"), "from symlink target").unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(home.join("from_file"), "old file").unwrap();
        std::fs::write(outside.join("keep"), "keep").unwrap();
        symlink(&outside, &home.join("from_link")).unwrap();
        let spec = DotfilesSpec {
            source: source.to_string_lossy().into_owned(),
            mode: DotfileMode::Template,
        };

        assert_eq!(materialize_dotfiles(&spec, &home, &|_| false).unwrap(), 2);
        assert_eq!(
            std::fs::read_to_string(home.join("from_file/new")).unwrap(),
            "from file target"
        );
        assert_eq!(
            std::fs::read_to_string(home.join("from_link/new")).unwrap(),
            "from symlink target"
        );
        assert_eq!(
            std::fs::read_to_string(outside.join("keep")).unwrap(),
            "keep"
        );
        assert!(std::fs::read_dir(&home).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".thegn-old-")
        }));
    }

    #[test]
    fn reserved_dotfile_source_names_fail_staging() {
        use crate::config::{DotfileMode, DotfilesSpec};
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let home = root.path().join("bundle/home");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join(".thegn-stage-config"), "reserved").unwrap();
        let spec = DotfilesSpec {
            source: source.to_string_lossy().into_owned(),
            mode: DotfileMode::Template,
        };

        assert!(matches!(
            materialize_dotfiles(&spec, &home, &|_| false),
            Err(DotfilesError::Stage(_))
        ));
        assert!(!home.join(".thegn-stage-config").exists());
        assert!(!home.join(".thegn-dotfiles.json").exists());
        assert!(std::fs::read_dir(&home).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".thegn-stage-")
        }));
    }

    #[test]
    fn parse_dotenv_handles_comments_quotes_and_export() {
        let pairs =
            parse_dotenv("# comment\n\nexport FOO=bar\nQUOTED=\"a b\"\nSQ='x'\nBAD LINE\n=noKey\n");
        assert_eq!(get(&pairs, "FOO"), Some("bar"));
        assert_eq!(get(&pairs, "QUOTED"), Some("a b"));
        assert_eq!(get(&pairs, "SQ"), Some("x"));
        assert_eq!(pairs.len(), 3, "malformed lines dropped");
    }

    #[test]
    fn credential_key_matches_secret_suffixes() {
        assert!(is_credential_key("GH_TOKEN"));
        assert!(is_credential_key("aws_secret"));
        assert!(is_credential_key("API_KEY"));
        assert!(is_credential_key("DB_PASSWORD"));
        assert!(!is_credential_key("EDITOR"));
        assert!(!is_credential_key("PATH"));
    }

    #[test]
    fn dotenv_gated_by_allow_filters_creds_and_never_overrides_bundle() {
        let db = Db::open_memory().unwrap();
        let dir = std::env::temp_dir().join(format!("tg-dotenv-{}", util::now()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".env"), "FOO=fromenv\nSECRET_KEY=leak\n").unwrap();
        let wt = dir.to_string_lossy().into_owned();

        let mut cfg = Config::default();
        // A bundle that opts into .env AND sets FOO itself.
        let mut b = bundle_with_env(&[("FOO", "frombundle")]);
        b.dotenv = true;
        cfg.bundle.insert("work".into(), b);
        set_active(&db, Bind::Global, &wt, None, "work").unwrap();

        // Not yet allow-listed → .env ignored entirely.
        let r = compose(&cfg, &db, &wt, None, None);
        assert_eq!(get(&r.overrides, "FOO"), Some("frombundle"));
        assert_eq!(get(&r.overrides, "SECRET_KEY"), None);

        // After allow: SECRET_KEY still filtered; FOO NOT overridden by .env.
        let content = std::fs::read_to_string(dir.join(".env")).unwrap();
        allow_dotenv(&db, &dir.join(".env").to_string_lossy(), &content).unwrap();
        let r = compose(&cfg, &db, &wt, None, None);
        assert_eq!(
            get(&r.overrides, "FOO"),
            Some("frombundle"),
            "bundle wins over .env"
        );
        assert_eq!(
            get(&r.overrides, "SECRET_KEY"),
            None,
            "credential-shaped key filtered"
        );

        // A gap-only var loads once allowed.
        std::fs::write(
            dir.join(".env"),
            "FOO=fromenv\nEDITOR=vim\nSECRET_KEY=leak\n",
        )
        .unwrap();
        let content = std::fs::read_to_string(dir.join(".env")).unwrap();
        allow_dotenv(&db, &dir.join(".env").to_string_lossy(), &content).unwrap();
        let r = compose(&cfg, &db, &wt, None, None);
        assert_eq!(get(&r.overrides, "EDITOR"), Some("vim"));
        std::fs::remove_dir_all(&dir).ok(); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn denied_foreign_dotenv_bundle_does_not_fold_worktree_env() {
        let root = tempfile::tempdir().unwrap();
        let wt = root.path().join("wt");
        std::fs::create_dir(&wt).unwrap();
        std::fs::write(wt.join(".env"), "EDITOR=vim\n").unwrap();
        let wt_s = wt.to_string_lossy().into_owned();

        let mut foreign = zoned_bundle("clientA", "A_KEY", "secret");
        foreign.dotenv = true;
        let (db, cfg) = zoned_setup(
            &[("foreign", foreign)],
            "/repo",
            &wt_s,
            Some("clientB"),
        );
        set_active(&db, Bind::Worktree, &wt_s, Some("repo"), "foreign").unwrap();
        let content = std::fs::read_to_string(wt.join(".env")).unwrap();
        allow_dotenv(&db, &wt.join(".env").to_string_lossy(), &content).unwrap();

        let resolved = compose(&cfg, &db, &wt_s, Some("repo"), None);
        assert_eq!(
            resolved.denied,
            vec![("foreign".to_string(), "clientA".to_string())]
        );
        assert!(resolved.authorized.is_empty());
        assert_eq!(get(&resolved.overrides, "EDITOR"), None);

        // The same allow-listed .env folds once an authorized bundle opts in.
        let mut visible = bundle_with_env(&[]);
        visible.dotenv = true;
        let (db, cfg) = zoned_setup(
            &[("visible", visible)],
            "/repo",
            &wt_s,
            Some("clientB"),
        );
        set_active(&db, Bind::Worktree, &wt_s, Some("repo"), "visible").unwrap();
        allow_dotenv(&db, &wt.join(".env").to_string_lossy(), &content).unwrap();
        let resolved = compose(&cfg, &db, &wt_s, Some("repo"), None);
        assert_eq!(resolved.authorized, vec!["visible"]);
        assert_eq!(get(&resolved.overrides, "EDITOR"), Some("vim"));
    }

    /// Regression: `.env` was read with `read_to_string` before the allow-list
    /// check, so a locally created FIFO (or a symlink to `/dev/zero`) hung or
    /// exhausted memory on every launch in that worktree.
    #[cfg(unix)]
    #[test]
    fn dotenv_that_is_not_a_bounded_regular_file_is_skipped() {
        let root = tempfile::tempdir().unwrap();
        let wt = root.path().join("wt");
        std::fs::create_dir(&wt).unwrap();
        nix::unistd::mkfifo(&wt.join(".env"), nix::sys::stat::Mode::S_IRWXU).unwrap();
        let wt = wt.to_string_lossy().into_owned();

        let (tx, rx) = std::sync::mpsc::channel();
        let wt_fifo = wt.clone();
        std::thread::spawn(move || {
            let db = Db::open_memory().unwrap();
            let mut cfg = Config::default();
            let mut b = bundle_with_env(&[("FOO", "frombundle")]);
            b.dotenv = true;
            cfg.bundle.insert("work".into(), b);
            set_active(&db, Bind::Global, &wt_fifo, None, "work").unwrap();
            tx.send(compose(&cfg, &db, &wt_fifo, None, None)).ok();
        });
        let r = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("compose must not block on a FIFO .env");
        assert_eq!(get(&r.overrides, "FOO"), Some("frombundle"));

        // An allow-listed .env past the size cap is not folded either.
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        let mut b = bundle_with_env(&[]);
        b.dotenv = true;
        cfg.bundle.insert("work".into(), b);
        set_active(&db, Bind::Global, &wt, None, "work").unwrap();
        let env = std::path::Path::new(&wt).join(".env");
        std::fs::remove_file(&env).unwrap();
        let content = format!("BIG=1\n#{}\n", "x".repeat(1 << 20));
        std::fs::write(&env, &content).unwrap();
        allow_dotenv(&db, &env.to_string_lossy(), &content).unwrap();
        let r = compose(&cfg, &db, &wt, None, None);
        assert_eq!(get(&r.overrides, "BIG"), None);
    }

    #[cfg(unix)]
    #[test]
    fn allowlisted_dotenv_symlink_to_regular_file_is_skipped() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let wt = root.path().join("wt");
        std::fs::create_dir(&wt).unwrap();
        let target = root.path().join("ordinary.env");
        let content = "EDITOR=vim\n";
        std::fs::write(&target, content).unwrap();
        let env = wt.join(".env");
        symlink(&target, &env).unwrap();

        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        let mut b = bundle_with_env(&[]);
        b.dotenv = true;
        cfg.bundle.insert("work".into(), b);
        let wt = wt.to_string_lossy().into_owned();
        set_active(&db, Bind::Global, &wt, None, "work").unwrap();
        allow_dotenv(&db, &env.to_string_lossy(), content).unwrap();

        let resolved = compose(&cfg, &db, &wt, None, None);
        assert_eq!(get(&resolved.overrides, "EDITOR"), None);
    }

    #[test]
    fn set_and_clear_binding_roundtrip() {
        let db = Db::open_memory().unwrap();
        let cfg = Config::default();
        assert_eq!(active_name(&cfg, &db, "/wt", Some("repo")), None);
        set_active(&db, Bind::Worktree, "/wt", Some("repo"), "work").unwrap();
        assert_eq!(
            active_name(&cfg, &db, "/wt", Some("repo")).as_deref(),
            Some("work")
        );
        clear_active(&db, Bind::Worktree, "/wt", Some("repo")).unwrap();
        assert_eq!(active_name(&cfg, &db, "/wt", Some("repo")), None);
    }

    // --- zone sub-vault: a zone-owned bundle only composes inside its zone ----

    fn zoned_bundle(zone: &str, k: &str, v: &str) -> Bundle {
        let mut b = bundle_with_env(&[(k, v)]);
        b.zone = zone.to_string();
        b
    }

    /// Put `repo` in `zone`, register a worktree under it, return `(db, cfg)`.
    fn zoned_setup(
        bundles: &[(&str, Bundle)],
        repo: &str,
        wt: &str,
        zone: Option<&str>,
    ) -> (Db, Config) {
        use crate::store::{WorkspaceStore, ZoneStore};
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        for (n, b) in bundles {
            cfg.bundle.insert((*n).to_string(), b.clone());
        }
        db.put_workspace(repo, "ws", "repo").unwrap();
        db.put_worktree("t", repo, wt, "main", None, None).unwrap();
        if let Some(z) = zone {
            let id = db.create_zone(z, 1).unwrap();
            db.assign_workspace_zone(repo, Some(id)).unwrap();
        }
        (db, cfg)
    }

    #[test]
    fn zone_owned_bundle_denied_to_foreign_worktree() {
        // A bundle owned by clientA, a worktree in clientB (direct binding).
        let (db, cfg) = zoned_setup(
            &[("a-secrets", zoned_bundle("clientA", "A_KEY", "secret"))],
            "/repo",
            "/repo/wt",
            Some("clientB"),
        );
        set_active(&db, Bind::Worktree, "/repo/wt", Some("repo"), "a-secrets").unwrap();
        let r = compose(&cfg, &db, "/repo/wt", Some("repo"), None);
        assert!(
            get(&r.overrides, "A_KEY").is_none(),
            "foreign zone bundle skipped"
        );
        assert_eq!(
            r.denied,
            vec![("a-secrets".to_string(), "clientA".to_string())]
        );
    }

    #[test]
    fn zone_owned_bundle_composes_in_own_zone() {
        let (db, cfg) = zoned_setup(
            &[("a-secrets", zoned_bundle("clientA", "A_KEY", "secret"))],
            "/repo",
            "/repo/wt",
            Some("clientA"),
        );
        set_active(&db, Bind::Worktree, "/repo/wt", Some("repo"), "a-secrets").unwrap();
        let r = compose(&cfg, &db, "/repo/wt", Some("repo"), None);
        assert_eq!(get(&r.overrides, "A_KEY"), Some("secret"));
        assert!(r.denied.is_empty());
    }

    #[test]
    fn unzoned_worktree_denied_zoned_bundle() {
        let (db, cfg) = zoned_setup(
            &[("a-secrets", zoned_bundle("clientA", "A_KEY", "secret"))],
            "/repo",
            "/repo/wt",
            None, // unzoned
        );
        set_active(&db, Bind::Worktree, "/repo/wt", Some("repo"), "a-secrets").unwrap();
        let r = compose(&cfg, &db, "/repo/wt", Some("repo"), None);
        assert!(get(&r.overrides, "A_KEY").is_none());
        assert_eq!(r.denied.len(), 1);
    }

    #[test]
    fn global_bundle_composes_for_zoned_worktree() {
        // A global (unzoned) bundle stays usable inside a zone.
        let (db, cfg) = zoned_setup(
            &[("shared", bundle_with_env(&[("EDITOR", "vim")]))],
            "/repo",
            "/repo/wt",
            Some("clientA"),
        );
        set_active(&db, Bind::Worktree, "/repo/wt", Some("repo"), "shared").unwrap();
        let r = compose(&cfg, &db, "/repo/wt", Some("repo"), None);
        assert_eq!(get(&r.overrides, "EDITOR"), Some("vim"));
        assert!(r.denied.is_empty());
    }

    #[test]
    fn zone_deny_covers_extends_reachability() {
        // A cross-zone inheritance edge is rejected before either side folds.
        let mut child = bundle_with_env(&[("CHILD", "1")]);
        child.extends = vec!["a-secrets".into()];
        let mut parent = zoned_bundle("clientA", "A_KEY", "secret");
        parent.dotfiles = Some(crate::config::DotfilesSpec {
            source: "/foreign-parent".into(),
            ..Default::default()
        });
        let (db, cfg) = zoned_setup(
            &[("a-secrets", parent), ("child", child)],
            "/repo",
            "/repo/wt",
            Some("clientB"),
        );
        set_active(&db, Bind::Worktree, "/repo/wt", Some("repo"), "child").unwrap();
        let r = compose(&cfg, &db, "/repo/wt", Some("repo"), None);
        assert!(
            r.overrides.is_empty(),
            "invalid chain must not partially fold"
        );
        assert!(
            get(&r.overrides, "A_KEY").is_none(),
            "cross-zone parent must block the chain"
        );
        assert!(
            r.unreadable
                .iter()
                .any(|error| error.contains("across credential zones"))
        );
        assert!(r.authorized.is_empty());
        assert!(dotfile_targets(&cfg, &r).is_empty());
    }

    #[test]
    fn zone_denied_managed_home_bundle_does_not_block_launch() {
        let state = tempfile::tempdir().unwrap();
        let state_path = state.path().to_string_lossy().into_owned();
        let _env = crate::testenv::EnvGuard::set(&[("XDG_STATE_HOME", &state_path)]);

        let mut foreign = zoned_bundle("clientA", "A_KEY", "secret");
        foreign.home = "managed".into();
        let (db, cfg) = zoned_setup(
            &[
                ("a-secrets", foreign),
                ("shared", bundle_with_env(&[("EDITOR", "vim")])),
            ],
            "/repo",
            "/repo/wt",
            Some("clientB"),
        );
        let legacy = util::xdg_state_home()
            .join("thegn")
            .join("bundles")
            .join(util::slugify("a-secrets"))
            .join("home");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("keep"), b"legacy owner data").unwrap();

        set_active(&db, Bind::Global, "/repo/wt", Some("repo"), "a-secrets").unwrap();
        set_active(&db, Bind::Worktree, "/repo/wt", Some("repo"), "shared").unwrap();

        let r = compose(&cfg, &db, "/repo/wt", Some("repo"), None);
        assert!(
            r.unreadable.is_empty(),
            "foreign denial must not fail admission: {:?}",
            r.unreadable
        );
        assert_eq!(
            r.denied,
            vec![("a-secrets".to_string(), "clientA".to_string())]
        );
        assert_eq!(get(&r.overrides, "A_KEY"), None);
        assert_eq!(get(&r.overrides, "EDITOR"), Some("vim"));
        assert_eq!(
            std::fs::read(legacy.join("keep")).unwrap(),
            b"legacy owner data"
        );

        // The owning zone still refuses the ambiguous legacy HOME and keeps
        // the legacy data untouched.
        let a = db.create_zone("clientA", 1).unwrap();
        db.assign_workspace_zone("/repo", Some(a)).unwrap();
        let r = compose(&cfg, &db, "/repo/wt", Some("repo"), None);
        assert!(
            r.unreadable
                .iter()
                .any(|error| error.contains("managed HOME for \"a-secrets\""))
        );
        assert!(get(&r.overrides, "A_KEY").is_none());
        assert_eq!(
            std::fs::read(legacy.join("keep")).unwrap(),
            b"legacy owner data"
        );
    }

    // --- decoupled identities: per-tool credential resolution ----------------

    fn ident(
        git_config: &str,
        ssh_key: &str,
        gh_config: &str,
        gpg_home: &str,
    ) -> crate::config::IdentityConfig {
        use crate::config::{IdentityConfig, IdentityGh, IdentityGit, IdentityGpg};
        IdentityConfig {
            git: IdentityGit {
                config: git_config.into(),
                ssh_key: ssh_key.into(),
            },
            gh: IdentityGh {
                config: gh_config.into(),
            },
            gpg: IdentityGpg {
                home: gpg_home.into(),
            },
            signing: Default::default(),
            accounts: Default::default(),
        }
    }

    #[test]
    fn bundle_identity_folds_per_tool_credentials_and_leaks_no_token() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.identities.insert(
            "school".into(),
            ident("/id/git", "/id/key", "/id/gh", "/id/gpg"),
        );
        cfg.bundle.insert(
            "w".into(),
            Bundle {
                identity: "school".into(),
                ..Default::default()
            },
        );
        set_active(&db, Bind::Global, "/wt", None, "w").unwrap();
        let r = compose(&cfg, &db, "/wt", None, None);
        assert_eq!(get(&r.overrides, "GIT_CONFIG_GLOBAL"), Some("/id/git"));
        assert_eq!(get(&r.overrides, "GH_CONFIG_DIR"), Some("/id/gh"));
        assert_eq!(get(&r.overrides, "GNUPGHOME"), Some("/id/gpg"));
        assert_eq!(
            get(&r.overrides, "GIT_SSH_COMMAND"),
            Some("ssh -i /id/key -o IdentitiesOnly=yes")
        );
        // The firewall invariant: an identity never sets a forge token.
        assert_eq!(get(&r.overrides, "GH_TOKEN"), None);
        assert_eq!(get(&r.overrides, "GITHUB_TOKEN"), None);
    }

    #[test]
    fn bundle_explicit_config_dir_overrides_referenced_identity() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.identities
            .insert("school".into(), ident("/id/git", "", "", ""));
        let mut b = Bundle {
            identity: "school".into(),
            ..Default::default()
        };
        b.config_dirs
            .insert("GIT_CONFIG_GLOBAL".into(), "/explicit/git".into());
        cfg.bundle.insert("w".into(), b);
        set_active(&db, Bind::Global, "/wt", None, "w").unwrap();
        let r = compose(&cfg, &db, "/wt", None, None);
        assert_eq!(
            get(&r.overrides, "GIT_CONFIG_GLOBAL"),
            Some("/explicit/git"),
            "the bundle's explicit config_dirs override its referenced identity"
        );
    }

    #[test]
    fn profile_base_identity_folds_with_bundle_mix_and_fallback() {
        // The headline "mix and match": the active profile resolves git+ssh from
        // its base identity, a worktree bundle supplies gh from a *different*
        // identity, and gpg (set by neither) is left to fall back.
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        // profile::name() is "default" in tests (no THEGN_PROFILE).
        cfg.profiles.insert(
            "default".into(),
            crate::config::ProfileConfig {
                identity: "base".into(),
                ..Default::default()
            },
        );
        cfg.identities
            .insert("base".into(), ident("/base/git", "/base/key", "", ""));
        cfg.identities
            .insert("gh-personal".into(), ident("", "", "/gh/personal", ""));
        cfg.bundle.insert(
            "b".into(),
            Bundle {
                identity: "gh-personal".into(),
                ..Default::default()
            },
        );
        set_active(&db, Bind::Worktree, "/wt", Some("repo"), "b").unwrap();
        let r = compose(&cfg, &db, "/wt", Some("repo"), None);
        assert_eq!(
            get(&r.overrides, "GIT_CONFIG_GLOBAL"),
            Some("/base/git"),
            "git comes from the profile-base identity"
        );
        assert_eq!(
            get(&r.overrides, "GIT_SSH_COMMAND"),
            Some("ssh -i /base/key -o IdentitiesOnly=yes")
        );
        assert_eq!(
            get(&r.overrides, "GH_CONFIG_DIR"),
            Some("/gh/personal"),
            "gh comes from the bundle-referenced identity"
        );
        assert_eq!(
            get(&r.overrides, "GNUPGHOME"),
            None,
            "gpg set by neither ⇒ not overridden (falls back to profile-root)"
        );
    }

    #[test]
    fn bundle_identity_overrides_profile_base_per_tool() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.profiles.insert(
            "default".into(),
            crate::config::ProfileConfig {
                identity: "base".into(),
                ..Default::default()
            },
        );
        cfg.identities
            .insert("base".into(), ident("/base/git", "", "/base/gh", ""));
        // The worktree bundle's identity overrides git only; gh falls through to
        // the profile base.
        cfg.identities
            .insert("wt".into(), ident("/wt/git", "", "", ""));
        cfg.bundle.insert(
            "b".into(),
            Bundle {
                identity: "wt".into(),
                ..Default::default()
            },
        );
        set_active(&db, Bind::Worktree, "/wt", Some("repo"), "b").unwrap();
        let r = compose(&cfg, &db, "/wt", Some("repo"), None);
        assert_eq!(get(&r.overrides, "GIT_CONFIG_GLOBAL"), Some("/wt/git"));
        assert_eq!(get(&r.overrides, "GH_CONFIG_DIR"), Some("/base/gh"));
    }

    #[test]
    fn identity_accounts_fold_to_provider_home() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.accounts.push(Account {
            name: "school".into(),
            provider: "claude".into(),
            dir: Some("/creds/claude-school".into()),
        });
        let mut idc = crate::config::IdentityConfig::default();
        idc.accounts.insert("claude".into(), "school".into());
        cfg.identities.insert("school".into(), idc);
        cfg.bundle.insert(
            "b".into(),
            Bundle {
                identity: "school".into(),
                ..Default::default()
            },
        );
        set_active(&db, Bind::Global, "/wt", None, "b").unwrap();
        let r = compose(&cfg, &db, "/wt", None, None);
        assert_eq!(
            get(&r.overrides, "CLAUDE_CONFIG_DIR"),
            Some("/creds/claude-school")
        );
    }

    #[test]
    fn bundle_refused_empty_account_is_reported_with_fallback_present() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.accounts.extend([
            crate::config::Account {
                name: "work".into(),
                provider: "codex".into(),
                dir: Some(String::new()),
            },
            crate::config::Account {
                name: "fallback".into(),
                provider: "codex".into(),
                dir: Some("/creds/fallback".into()),
            },
        ]);
        let mut selected = Bundle {
            accounts: [("codex".into(), "work".into())].into(),
            ..Default::default()
        };
        selected.env.insert("CODEX_HOME".into(), "/fallback".into());
        cfg.bundle.insert("selected".into(), selected);
        set_active(&db, Bind::Global, "/wt", None, "selected").unwrap();

        let resolved = compose(&cfg, &db, "/wt", None, None);

        assert!(!resolved.unreadable.is_empty());
        assert!(
            resolved
                .unreadable
                .iter()
                .any(|line| line.contains("account \"work\""))
        );
        assert_eq!(get(&resolved.overrides, "CODEX_HOME"), Some("/fallback"));
    }

    #[test]
    fn identity_refused_empty_account_is_reported_with_fallback_present() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.accounts.extend([
            crate::config::Account {
                name: "work".into(),
                provider: "codex".into(),
                dir: Some("  ".into()),
            },
            crate::config::Account {
                name: "fallback".into(),
                provider: "codex".into(),
                dir: Some("/creds/fallback".into()),
            },
        ]);
        let mut identity = crate::config::IdentityConfig::default();
        identity.accounts.insert("codex".into(), "work".into());
        cfg.identities.insert("selected".into(), identity);
        let mut fallback = crate::config::IdentityConfig::default();
        fallback.accounts.insert("codex".into(), "fallback".into());
        cfg.identities.insert("fallback".into(), fallback);
        cfg.profiles.insert(
            crate::profile::name(),
            crate::config::ProfileConfig {
                identity: "fallback".into(),
                ..Default::default()
            },
        );
        crate::identity::set_active(&db, crate::bundle::Bind::Worktree, "/wt", None, "selected")
            .unwrap();

        let resolved = compose(&cfg, &db, "/wt", None, None);

        assert!(!resolved.unreadable.is_empty());
        assert!(
            resolved
                .unreadable
                .iter()
                .any(|line| line.contains("identity \"selected\""))
        );
        assert_eq!(
            get(&resolved.overrides, "CODEX_HOME"),
            Some("/creds/fallback")
        );
    }

    #[test]
    fn identity_dir_that_exists_is_mounted_path_preserving() {
        let db = Db::open_memory().unwrap();
        let dir = std::env::temp_dir().join(format!("tg-id-gh-{}", util::now()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir_s = dir.to_string_lossy().into_owned();
        let mut cfg = Config::default();
        cfg.identities
            .insert("school".into(), ident("", "", &dir_s, ""));
        cfg.bundle.insert(
            "b".into(),
            Bundle {
                identity: "school".into(),
                ..Default::default()
            },
        );
        set_active(&db, Bind::Global, "/wt", None, "b").unwrap();
        let r = compose(&cfg, &db, "/wt", None, None);
        assert_eq!(get(&r.overrides, "GH_CONFIG_DIR"), Some(dir_s.as_str()));
        assert!(
            r.mounts.iter().any(|m| m.dest == dir_s && !m.ro),
            "an existing identity dir is mounted read-write path-preserving"
        );
        std::fs::remove_dir_all(&dir).ok(); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn directly_bound_identity_overrides_bundle_referenced_one() {
        // The identity switcher pins "switched" at the worktree; a bound bundle
        // references "bundle-id". The explicit switch wins.
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.identities
            .insert("bundle-id".into(), ident("/b/git", "", "", ""));
        cfg.identities
            .insert("switched".into(), ident("/s/git", "", "", ""));
        cfg.bundle.insert(
            "b".into(),
            Bundle {
                identity: "bundle-id".into(),
                ..Default::default()
            },
        );
        set_active(&db, Bind::Global, "/wt", Some("repo"), "b").unwrap();
        crate::identity::set_active(&db, Bind::Worktree, "/wt", Some("repo"), "switched").unwrap();
        let r = compose(&cfg, &db, "/wt", Some("repo"), None);
        assert_eq!(get(&r.overrides, "GIT_CONFIG_GLOBAL"), Some("/s/git"));
    }

    #[test]
    fn bound_identity_worktree_beats_global() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.identities
            .insert("g".into(), ident("/g/git", "", "", ""));
        cfg.identities
            .insert("w".into(), ident("/w/git", "", "", ""));
        crate::identity::set_active(&db, Bind::Global, "/wt", Some("repo"), "g").unwrap();
        crate::identity::set_active(&db, Bind::Worktree, "/wt", Some("repo"), "w").unwrap();
        let r = compose(&cfg, &db, "/wt", Some("repo"), None);
        assert_eq!(get(&r.overrides, "GIT_CONFIG_GLOBAL"), Some("/w/git"));
    }

    #[test]
    fn unknown_identity_is_ignored_not_fatal() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.bundle.insert(
            "b".into(),
            Bundle {
                identity: "ghost".into(),
                ..Default::default()
            },
        );
        set_active(&db, Bind::Global, "/wt", None, "b").unwrap();
        let r = compose(&cfg, &db, "/wt", None, None);
        assert!(get(&r.overrides, "GIT_CONFIG_GLOBAL").is_none());
    }

    #[test]
    fn sweep_keeps_live_owner_residue_and_removes_dead_owner_residue() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let live = home.join(".thegn-stage-1a2b-0-0-.bashrc");
        let dead = home.join(".thegn-old-3c4d-0-0-.vimrc");
        let malformed = home.join(".thegn-stage-zz-junk");
        for path in [&live, &dead, &malformed] {
            std::fs::write(path, "residue").unwrap();
        }

        sweep_dotfile_residue(&home, &|pid| pid == 0x1a2b).unwrap();

        assert!(live.exists());
        assert!(!dead.exists());
        assert!(!malformed.exists());
    }

    #[test]
    fn materialize_reports_a_typed_error_for_a_non_directory_source() {
        use crate::config::{DotfileMode, DotfilesSpec};
        let root = tempfile::tempdir().unwrap();
        let source_file = root.path().join("source");
        std::fs::write(&source_file, "not a directory").unwrap();
        let spec = DotfilesSpec {
            source: source_file.to_string_lossy().into_owned(),
            mode: DotfileMode::Template,
        };

        assert!(matches!(
            materialize_dotfiles(&spec, &root.path().join("home"), &|_| false),
            Err(DotfilesError::SourceNotDirectory { .. })
        ));
    }

    #[test]
    fn materialize_reports_publish_failure_instead_of_zero() {
        use crate::config::{DotfileMode, DotfilesSpec};
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let home = root.path().join("bundle/home");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("entry"), "new file").unwrap();
        std::fs::create_dir_all(home.join("entry")).unwrap();
        std::fs::write(home.join("entry/old"), "preserve").unwrap();
        let spec = DotfilesSpec {
            source: source.to_string_lossy().into_owned(),
            mode: DotfileMode::Template,
        };
        // Fault the publish rename (stage → target); moving the old target
        // aside and restoring it still use the real rename.
        let faulted = |from: &std::path::Path, to: &std::path::Path| {
            let is_stage = from
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(".thegn-stage-"));
            if is_stage {
                Err(std::io::Error::other("injected publish failure"))
            } else {
                std::fs::rename(from, to)
            }
        };

        assert!(matches!(
            materialize_dotfiles_with(&spec, &home, &|_| false, &faulted),
            Err(DotfilesError::Publish(_))
        ));
        assert_eq!(
            std::fs::read_to_string(home.join("entry/old")).unwrap(),
            "preserve"
        );
        assert!(!home.join(".thegn-dotfiles.json").exists());
    }

    #[test]
    fn unchanged_source_is_ok_zero() {
        use crate::config::{DotfileMode, DotfilesSpec};
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let home = root.path().join("bundle/home");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("entry"), "value").unwrap();
        let spec = DotfilesSpec {
            source: source.to_string_lossy().into_owned(),
            mode: DotfileMode::Template,
        };

        let first = materialize_dotfiles(&spec, &home, &|_| false).unwrap();
        assert!(first > 0);
        assert_eq!(materialize_dotfiles(&spec, &home, &|_| false).unwrap(), 0);
    }

    #[test]
    fn dotfiles_error_display_prefixes_each_variant() {
        let path = std::path::PathBuf::from("/bundle/home");
        let errors = [
            (
                DotfilesError::SourceNotDirectory { path: path.clone() },
                "bundle: dotfiles source",
            ),
            (
                DotfilesError::HomeUnusable {
                    path: path.clone(),
                    error: std::io::Error::other("denied"),
                },
                "bundle: cannot create managed HOME",
            ),
            (
                DotfilesError::SignatureNotRegular { path: path.clone() },
                "bundle: dotfiles signature",
            ),
            (
                DotfilesError::SignatureWrite {
                    path: path.clone(),
                    error: std::io::Error::other("denied"),
                },
                "bundle: cannot write dotfiles signature",
            ),
            (
                DotfilesError::Sweep(std::io::Error::other("denied")),
                "bundle: cannot sweep dotfile staging residue:",
            ),
            (
                DotfilesError::ReadSource(std::io::Error::other("denied")),
                "bundle: cannot read dotfiles source:",
            ),
            (
                DotfilesError::Stage("denied".into()),
                "bundle: dotfiles staging failed:",
            ),
            (
                DotfilesError::Publish("denied".into()),
                "bundle: dotfiles publish failed:",
            ),
        ];

        for (error, prefix) in errors {
            assert!(
                error.to_string().starts_with(prefix),
                "{error:?} should display with prefix {prefix:?}"
            );
        }
    }

    fn dotfiles_spec(
        source: &std::path::Path,
        mode: crate::config::DotfileMode,
    ) -> crate::config::DotfilesSpec {
        crate::config::DotfilesSpec {
            source: source.to_string_lossy().into_owned(),
            mode,
        }
    }

    #[test]
    #[cfg(unix)]
    fn switching_template_to_symlink_replaces_a_directory_target() {
        use crate::config::DotfileMode;
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let home = root.path().join("bundle/home");
        std::fs::create_dir_all(source.join(".config/nvim")).unwrap();
        std::fs::write(source.join(".config/nvim/init.lua"), "a").unwrap();

        materialize_dotfiles(
            &dotfiles_spec(&source, DotfileMode::Template),
            &home,
            &|_| false,
        )
        .unwrap();
        assert!(home.join(".config").is_dir());

        let published = materialize_dotfiles(
            &dotfiles_spec(&source, DotfileMode::Symlink),
            &home,
            &|_| false,
        )
        .unwrap();
        assert_eq!(published, 1);
        let target = std::fs::symlink_metadata(home.join(".config")).unwrap();
        assert!(target.file_type().is_symlink());
        assert_eq!(
            std::fs::read_link(home.join(".config")).unwrap(),
            source.join(".config")
        );
        // The moved-aside directory is cleaned up.
        assert_eq!(
            std::fs::read_dir(&home)
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with(".thegn-old-"))
                .count(),
            0
        );
    }

    #[test]
    fn template_source_directory_becoming_a_file_replaces_the_target() {
        use crate::config::DotfileMode;
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let home = root.path().join("bundle/home");
        std::fs::create_dir_all(source.join(".gitconfig")).unwrap();
        std::fs::write(source.join(".gitconfig/inner"), "x").unwrap();
        let spec = dotfiles_spec(&source, DotfileMode::Template);
        materialize_dotfiles(&spec, &home, &|_| false).unwrap();
        assert!(home.join(".gitconfig").is_dir());

        std::fs::remove_dir_all(source.join(".gitconfig")).unwrap();
        std::fs::write(source.join(".gitconfig"), "[user]\n").unwrap();
        assert_eq!(materialize_dotfiles(&spec, &home, &|_| false).unwrap(), 1);
        assert_eq!(
            std::fs::read_to_string(home.join(".gitconfig")).unwrap(),
            "[user]\n"
        );
    }

    #[test]
    fn template_mode_picks_up_nested_edits_within_the_same_second() {
        use crate::config::DotfileMode;
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let home = root.path().join("bundle/home");
        std::fs::create_dir_all(source.join(".config/nvim")).unwrap();
        let file = source.join(".config/nvim/init.lua");
        let base = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let set_mtime = |path: &std::path::Path, t: std::time::SystemTime| {
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(t)
                .unwrap();
        };
        std::fs::write(&file, "aaaa").unwrap();
        set_mtime(&file, base);
        let spec = dotfiles_spec(&source, DotfileMode::Template);
        assert!(materialize_dotfiles(&spec, &home, &|_| false).unwrap() > 0);

        // Same size, same whole second, two levels below the top entry: only
        // the nested nanosecond mtime differs.
        std::fs::write(&file, "bbbb").unwrap();
        set_mtime(&file, base + std::time::Duration::from_millis(500));
        assert_eq!(materialize_dotfiles(&spec, &home, &|_| false).unwrap(), 1);
        assert_eq!(
            std::fs::read_to_string(home.join(".config/nvim/init.lua")).unwrap(),
            "bbbb"
        );
        // And unchanged again is a no-op.
        assert_eq!(materialize_dotfiles(&spec, &home, &|_| false).unwrap(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn template_mode_signature_distinguishes_non_utf8_nested_names() {
        use crate::config::DotfileMode;
        use std::os::unix::ffi::OsStringExt;
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let nested = source.join(".config/nvim");
        std::fs::create_dir_all(&nested).unwrap();
        let first_name = std::ffi::OsString::from_vec(vec![0xff]);
        let second_name = std::ffi::OsString::from_vec(vec![0xfe]);
        let first = nested.join(&first_name);
        let second = nested.join(&second_name);
        std::fs::write(&first, "same").unwrap();
        let dir_time = std::fs::metadata(&nested).unwrap().modified().unwrap();
        let spec = dotfiles_spec(&source, DotfileMode::Template);
        let home = root.path().join("bundle/home");
        materialize_dotfiles(&spec, &home, &|_| false).unwrap();

        std::fs::rename(&first, &second).unwrap();
        std::fs::File::open(&nested)
            .unwrap()
            .set_modified(dir_time)
            .unwrap();
        assert_eq!(materialize_dotfiles(&spec, &home, &|_| false).unwrap(), 1);
        assert!(!home.join(".config/nvim").join(first_name).exists());
        assert_eq!(
            std::fs::read(home.join(".config/nvim").join(second_name)).unwrap(),
            b"same"
        );
    }

    #[test]
    fn template_mode_signature_distinguishes_pre_epoch_nanosecond_times() {
        use crate::config::DotfileMode;
        use std::time::{Duration, UNIX_EPOCH};
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        std::fs::create_dir(&source).unwrap();
        let file = source.join("item");
        std::fs::write(&file, "aaaa").unwrap();
        let set_mtime = |time: std::time::SystemTime| {
            std::fs::File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(time)
                .unwrap();
        };
        set_mtime(UNIX_EPOCH - Duration::from_secs(2));
        let spec = dotfiles_spec(&source, DotfileMode::Template);
        let home = root.path().join("bundle/home");
        materialize_dotfiles(&spec, &home, &|_| false).unwrap();

        std::fs::write(&file, "bbbb").unwrap();
        set_mtime(UNIX_EPOCH - Duration::from_secs(1));
        assert_eq!(materialize_dotfiles(&spec, &home, &|_| false).unwrap(), 1);
        assert_eq!(std::fs::read_to_string(home.join("item")).unwrap(), "bbbb");
    }

    #[test]
    fn dotenv_hash_is_sha256_and_legacy_values_are_not_allowed() {
        assert_eq!(
            content_hash("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let db = Db::open_memory().unwrap();
        let path = "/wt/.env";
        // A value stored by a pre-SHA-256 build (16-hex SipHash) is not trusted.
        use std::hash::{Hash, Hasher};
        let mut legacy = std::collections::hash_map::DefaultHasher::new();
        "FOO=1\n".hash(&mut legacy);
        let legacy = format!("{:016x}", legacy.finish());
        db.set_ui_state(&dotenv_scope(path), "hash", &legacy)
            .unwrap();
        assert!(!dotenv_allowed(&db, path, "FOO=1\n"));
        allow_dotenv(&db, path, "FOO=1\n").unwrap();
        assert!(dotenv_allowed(&db, path, "FOO=1\n"));
        assert!(!dotenv_allowed(&db, path, "FOO=2\n"));
    }

    #[test]
    fn workspace_bind_without_a_slug_is_an_error() {
        let db = Db::open_memory().unwrap();
        assert!(set_active(&db, Bind::Workspace, "/wt", None, "work").is_err());
        assert!(set_active(&db, Bind::Workspace, "/wt", Some(""), "work").is_err());
        assert_eq!(db.get_ui_state("bundle:ws:", "active").unwrap(), None);
        db.set_ui_state("bundle:ws:", "active", "sentinel").unwrap();
        assert!(clear_active(&db, Bind::Workspace, "/wt", None).is_err());
        assert_eq!(
            db.get_ui_state("bundle:ws:", "active").unwrap().as_deref(),
            Some("sentinel")
        );
        set_active(&db, Bind::Workspace, "/wt", Some("proj"), "work").unwrap();
        assert_eq!(
            db.get_ui_state("bundle:ws:proj", "active")
                .unwrap()
                .as_deref(),
            Some("work")
        );
    }
}
