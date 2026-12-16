//! The new-worktree wizard (Alt+w) and its creation pipeline.
//!
//! The wizard collects every choice up front on one plane — branch name
//! (prefilled with a pregenerated adjective-noun candidate), host (execution
//! environment), sandbox backend, program — while a
//! background worker speculatively creates the worktree under the candidate
//! name the moment the wizard opens, so the dominant cost (`git worktree
//! add`'s full checkout) overlaps with the user reading the form. Accepting
//! the prefill costs nothing extra; a custom name is a metadata-only
//! `git branch -m` + `git worktree move`; cancelling removes the speculative
//! worktree.
//!
//! Split per the event-model invariant: the wizard/progress state machines
//! and rendering live on the loop; [`run_worker`] owns every blocking step
//! (git, DB, sandbox ensure) on a `spawn_blocking` thread, receives wizard
//! decisions over a [`WizardCmd`] channel, and reports [`CreateEvent`]s back
//! over a tokio mpsc + `TerminalWaker` pulse. Progress is surfaced in the new
//! worktree's own tab (via the shared per-tab loading splash), not a modal —
//! idle thegn still produces zero events.

use std::path::{Path, PathBuf};

use termwiz::input::{KeyCode, Modifiers};
use termwiz::surface::Surface;

use crate::chrome::{LoadStep, S};
use crate::compositor::Rect;
use crate::layer::{Anchor, LayerSpec, open_layer};
use crate::seg::{self, Line, Seg, Tok, seg, sp};
use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_core::remote::GitLoc;
use thegn_core::store::WorkspaceStore;
use thegn_core::{repo, util, worktree};

// ---------------------------------------------------------------------------
// Wizard state machine
// ---------------------------------------------------------------------------

/// Which field of the single-plane form has focus, top-to-bottom. All fields
/// render at once; focus moves with Up/Down. The `Sandbox` field is skipped
/// (see [`NewWorktreeWizard::host_is_local`]) when the selected host is a
/// non-local placement — there the placement *is* the isolation boundary, so
/// the sandbox backend is managed by the host, not chosen here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Name,
    Host,
    Sandbox,
    Isolation,
    Program,
}

/// What a key delivered to the wizard meant. `PrepChosen` fires whenever the
/// user changes the host or sandbox selection, so the worker can start the
/// placement bring-up / container ensure while they pick a program; `Submit`
/// carries the full form and fires only from Enter on the Program list (Enter on
/// any other field advances focus rather than creating).
#[derive(Debug, Clone, PartialEq)]
pub enum WizardOutcome {
    /// The "+ add host…" row was chosen: the loop closes the wizard, opens the
    /// add-host input, and re-opens the wizard once the host exists.
    AddHost,
    /// A "+ set up `<kind>`…" discovery row was chosen: the loop closes the
    /// wizard and opens the env wizard pre-seeded to that provider kind.
    SetupEnv(String),
    Pending,
    Cancel,
    PrepChosen {
        env: String,
        sandbox: String,
        profile: Option<thegn_core::config::SandboxProfile>,
    },
    Submit(WizardChoices),
}

#[derive(Debug, Clone, PartialEq)]
pub struct WizardChoices {
    pub name: NameChoice,
    /// Selected execution environment / host (bare env name, passed to
    /// [`thegn_core::config::Config::resolve_env`]). `"default"` = implicit.
    pub env: String,
    pub sandbox: String,
    /// Worktree profile override; `None` means inherit the selected env/config.
    pub profile: Option<thegn_core::config::SandboxProfile>,
    pub agent: String,
}

/// `Generated` = the prefill was accepted verbatim (the speculative worktree
/// already has that name); `Human` carries the typed tail (without the
/// configured branch prefix).
#[derive(Debug, Clone, PartialEq)]
pub enum NameChoice {
    Generated,
    Human(String),
    Exact,
}

/// The CONFIG-layer default execution-environment (host) name (repo `.thegn.*`
/// `env =` → `[sandbox] default_env` → `"default"`). NOTE: a pane's runtime
/// resolution consults the DB workspace env FIRST (`effective_env`), so use
/// [`ambient_env_name`] wherever the answer must match what a worktree will
/// actually resolve to — this config-only layer exists for DB-free callers
/// (and the pure wizard unit tests).
pub(crate) fn default_env_name(cfg: &Config, repo_root: &Path) -> String {
    let pick = |s: &str| {
        let t = s.trim();
        (!t.is_empty()).then(|| t.to_string())
    };
    pick(&cfg.repo_env_name(repo_root))
        .or_else(|| pick(&cfg.repo_sandbox(repo_root).default_env))
        .unwrap_or_else(|| "default".to_string())
}

/// The env a worktree of `repo_root` will ACTUALLY inherit: DB workspace env →
/// [`default_env_name`]'s config chain — the same precedence `effective_env` +
/// `resolve_env` walk at launch. The register-time pin decision compares the
/// wizard's choice against THIS (a choice equal to it stays NULL for a clean
/// inherit); comparing against the config-only default silently un-pinned an
/// explicit choice whenever a DB workspace env shadowed it (the "machine0
/// worktree launched on sprites" bug).
pub(crate) fn ambient_env_name(db: Option<&Db>, cfg: &Config, repo_root: &Path) -> String {
    let repo_path = repo_root.to_string_lossy().into_owned();
    let envs = db.map_or_else(std::collections::BTreeMap::new, |db| {
        workspace_envs(db, [repo_path.as_str()])
    });
    ambient_env_name_from(&envs, cfg, repo_root)
}

/// Read each distinct non-empty workspace path once. Missing, empty, and
/// unreadable workspace values are omitted so callers can use the config chain.
pub(crate) fn workspace_envs<'a>(
    db: &Db,
    repo_paths: impl IntoIterator<Item = &'a str>,
) -> std::collections::BTreeMap<String, String> {
    let mut envs = std::collections::BTreeMap::new();
    let mut seen = std::collections::BTreeSet::new();
    for repo_path in repo_paths {
        if repo_path.is_empty() || !seen.insert(repo_path) {
            continue;
        }
        if let Ok(Some(env)) = db.workspace_env(repo_path)
            && !env.trim().is_empty()
        {
            envs.insert(repo_path.to_string(), env);
        }
    }
    envs
}

/// Resolve the workspace DB environment from the hydrated model, falling back
/// to the same config chain used by `ambient_env_name`.
pub(crate) fn ambient_env_name_from(
    envs: &std::collections::BTreeMap<String, String>,
    cfg: &Config,
    repo_root: &Path,
) -> String {
    envs.get(repo_root.to_string_lossy().as_ref())
        .filter(|env| !env.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| default_env_name(cfg, repo_root))
}

/// Persist a worktree's registry row plus its explicit sandbox/agent/env pins.
///
/// Called twice by the create worker: EARLY (before env bring-up, `location =
/// None`) so a recoverable bring-up failure leaves the worktree persisted, and
/// again on SUCCESS carrying the provider `location` blob. `put_worktree` upserts
/// `location` via `COALESCE`, so the early `None` never clobbers the blob written
/// on success. The row and every explicit execution-intent pin are one atomic
/// write: losing a sandbox pin can weaken a later launch after restart just as
/// surely as losing an environment pin can move it to the wrong machine.
#[allow(clippy::too_many_arguments)]
fn register_worktree_row(
    db: &Db,
    cfg: &Config,
    repo_root: &Path,
    tab: &str,
    branch: &str,
    path_s: &str,
    choices: &WizardChoices,
    location: Option<&str>,
) -> anyhow::Result<()> {
    db.transaction(|db| {
        let root_s = repo_root.to_string_lossy();
        db.put_worktree(tab, &root_s, path_s, branch, location, None)?;
        // A *concrete* backend pick is a deliberate per-worktree override, pinned
        // so it sticks across restarts. "auto" stays NULL and re-resolves.
        if choices.sandbox != "auto" && !choices.sandbox.is_empty() {
            db.set_worktree_sandbox(path_s, &choices.sandbox)?;
        }
        db.set_worktree_agent(path_s, &choices.agent)?;
        // Pin the chosen host only when it differs from the ambient default.
        let ambient = ambient_env_name(Some(db), cfg, repo_root);
        if choices.env != ambient {
            db.set_worktree_env(path_s, &choices.env)?;
        }
        db.set_worktree_sandbox_profile(path_s, choices.profile)?;
        Ok(())
    })
    .map_err(|e| anyhow::anyhow!("persist worktree launch intent: {e}"))
}

fn rollback_registered_creation(
    cfg: &Config,
    repo_root: &Path,
    path: &Path,
    branch: &str,
    path_s: &str,
    db: &Db,
    primary: String,
) -> String {
    match crate::worktree_lifecycle::rollback_remove(cfg, repo_root, path, branch) {
        Ok(()) => match db.del_worktree(path_s) {
            Ok(()) => primary,
            Err(cleanup) => format!("{primary}; registry cleanup failed: {cleanup}"),
        },
        Err(cleanup) => format!("{primary}; rollback failed: {cleanup}"),
    }
}

/// The Alt+w modal, a single-plane form: branch name (the configured prefix is
/// fixed chrome, the tail is editable), host (execution env), sandbox backend,
/// and program. All render at once; focus starts on the program list. Pure over
/// keys; the loop dispatches on [`WizardOutcome`].
/// Sentinel env key for the wizard's "+ add host…" row.
pub const ADD_HOST_KEY: &str = "__add_host__";
/// Key prefix of the "+ set up `<kind>`…" provider-discovery rows
/// (`crate::palette::build_env_palette` appends them for unconfigured kinds).
pub const ENV_SETUP_PREFIX: &str = "env-setup:";

#[derive(Debug)]
pub struct NewWorktreeWizard {
    pub repo_slug: String,
    /// Repo root, kept so the add-host flow can re-open the wizard after.
    root: PathBuf,
    prefix: String,
    focus: Field,
    tail: String,
    name_edited: bool,
    name_checked: bool,
    name_error: Option<String>,
    /// (env key, label, is_local) — `is_local` gates whether the sandbox row is
    /// an editable choice or a host-managed static line.
    host_rows: Vec<(String, String, bool)>,
    host_sel: usize,
    /// Env key → host-readiness badge ("✓ ready" / "◐ …" / "✗ failed" /
    /// "○ new") for envs bound to a `[host.*]` entry; rendered dim after the
    /// host label. Empty unless the launcher provided one (hosts-as-resources).
    host_badges: std::collections::HashMap<String, String>,
    /// Host env key → sandbox row key selected when that host becomes active.
    /// A named local env's explicit `[env.<name>.sandbox] backend` wins; envs
    /// without one use the global new-worktree `default_backend`.
    host_sandbox_defaults: std::collections::HashMap<String, String>,
    profile_defaults: std::collections::HashMap<String, thegn_core::config::SandboxProfile>,
    sandbox_rows: Vec<(String, String)>,
    sandbox_sel: usize,
    profile_sel: usize,
    profile_default: thegn_core::config::SandboxProfile,
    agent_rows: Vec<(String, String)>,
    agent_sel: usize,
    /// Empty-state hint under the program list when no coding agent was found.
    agent_hint: Option<&'static str>,
    /// A speculative worker can fail before the user has submitted. Keep its
    /// explanation visible until dismissed, without accepting more commands.
    failure: Option<String>,
}

impl NewWorktreeWizard {
    /// Opens instantly: the prefill is the pure (zero-git) candidate name;
    /// the worker's preflight refines it with a collision-free suggestion.
    pub fn new(repo_root: PathBuf, cfg: &Config) -> Self {
        let prefix = cfg.branch_prefix.clone();
        let candidate = worktree::candidate_name(cfg);
        let tail = candidate
            .strip_prefix(&prefix)
            .unwrap_or(&candidate)
            .to_string();
        // Host rows carry a local-ness flag: local means "pick a sandbox
        // backend below"; a non-local placement is its own boundary.
        let host_rows: Vec<(String, String, bool)> = crate::palette::build_env_palette(cfg)
            .into_iter()
            .map(|i| {
                let local = i.key == "default"
                    || cfg
                        .env
                        .get(&i.key)
                        .map(|e| matches!(e.placement, thegn_core::config::PlacementMode::Local))
                        .unwrap_or(true);
                (i.key, i.label, local)
            })
            .collect();
        let mut host_rows = host_rows;
        // Trailing "+ add host…" row: Enter on it opens the add-host input
        // (cycling onto it is inert — no PrepChosen fires for the sentinel).
        host_rows.push((ADD_HOST_KEY.to_string(), "+ add host…".to_string(), true));
        let default_env = default_env_name(cfg, &repo_root);
        let host_sel = host_rows
            .iter()
            .position(|(k, _, _)| *k == default_env)
            .unwrap_or(0);
        let sandbox_rows: Vec<(String, String)> = crate::palette::build_sandbox_palette(cfg)
            .into_iter()
            .map(|i| {
                let key = i.key.strip_prefix("sandbox:").unwrap_or(&i.key).to_string();
                (key, i.label)
            })
            .collect();
        let host_sandbox_defaults = host_rows
            .iter()
            .filter_map(|(key, _, local)| {
                let backend = if *local {
                    cfg.env
                        .get(key)
                        .and_then(|env| env.sandbox.backend)
                        .unwrap_or(cfg.sandbox.default_backend)
                } else {
                    thegn_core::config::SandboxBackend::Auto
                };
                sandbox_rows
                    .iter()
                    .find(|(row_key, _)| {
                        thegn_core::config::SandboxBackend::from_str_validated(row_key)
                            .is_ok_and(|parsed| parsed == backend)
                    })
                    .map(|(row_key, _)| (key.clone(), row_key.clone()))
            })
            .collect::<std::collections::HashMap<_, _>>();
        let sandbox_sel = host_rows
            .get(host_sel)
            .and_then(|(key, _, _)| host_sandbox_defaults.get(key))
            .and_then(|want| sandbox_rows.iter().position(|(key, _)| key == want))
            .unwrap_or(0);
        let repo_location = GitLoc::Local(repo_root.clone());
        let profile_default = cfg
            .resolve_env(
                &repo_root,
                &repo_location,
                &repo_root,
                &thegn_core::sandbox_pin::EnvSelection::named(&default_env),
            )
            .sandbox
            .profile;
        let profile_defaults = host_rows
            .iter()
            .map(|(key, _, _)| {
                let profile = cfg
                    .resolve_env(
                        &repo_root,
                        &repo_location,
                        &repo_root,
                        &thegn_core::sandbox_pin::EnvSelection::named(key),
                    )
                    .sandbox
                    .profile;
                (key.clone(), profile)
            })
            .collect();
        let profile_sel =
            usize::from(profile_default == thegn_core::config::SandboxProfile::Sealed);
        let agent_choices = crate::agent::filter_undetected_agents(
            cfg,
            crate::agent::choices(cfg),
            &crate::agent::detect_host_agents(),
        );
        let agent_hint =
            crate::agent::has_no_agent(cfg, &agent_choices).then_some(crate::agent::NO_AGENT_HINT);
        let agent_rows = crate::palette::build_agent_palette_for(cfg, agent_choices)
            .into_iter()
            .map(|i| (i.key, i.label))
            .collect();
        NewWorktreeWizard {
            repo_slug: repo::repo_slug_guess(&repo_root),
            root: repo_root.clone(),
            prefix,
            focus: Field::Program,
            tail,
            name_edited: false,
            name_checked: false,
            name_error: None,
            host_rows,
            host_sel,
            host_badges: std::collections::HashMap::new(),
            host_sandbox_defaults,
            profile_defaults,
            sandbox_rows,
            sandbox_sel,
            profile_sel,
            profile_default,
            agent_rows,
            agent_sel: 0,
            agent_hint,
            failure: None,
        }
    }

    /// Construct a wizard in tests with an isolated state home. Construction
    /// itself uses a pure slug guess and does not touch the state database.
    #[cfg(test)]
    pub(crate) fn new_isolated_for_test(repo_root: PathBuf, cfg: &Config) -> Self {
        let state = crate::testenv::IsolatedState::new();
        assert!(thegn_core::util::xdg_state_home().starts_with(state.root()));
        Self::new(repo_root, cfg)
    }

    /// The repo root this wizard creates worktrees under.
    pub fn root(&self) -> &PathBuf {
        &self.root
    }

    pub(crate) fn set_repo_slug(&mut self, slug: String) {
        self.repo_slug = slug;
    }

    pub(crate) fn set_failure(&mut self, error: &str) {
        self.failure = Some(crate::provision_recover::sanitize_detail(error));
    }

    /// Attach per-env host-readiness badges (see
    /// [`crate::host_ui::wizard_host_badges`]); rendered after the host label.
    pub fn set_host_badges(&mut self, badges: std::collections::HashMap<String, String>) {
        self.host_badges = badges;
    }

    /// Re-point the Host row at `key` when it exists — the launch path passes
    /// the DB-aware ambient (`ambient_env_name_from`) so the preselect shows
    /// what the worktree will actually inherit; `new` itself stays DB-free
    /// (pure prefill, unit-testable).
    pub fn preselect_host(&mut self, key: &str) {
        if let Some(i) = self.host_rows.iter().position(|(k, _, _)| k == key) {
            self.host_sel = i;
            self.select_host_sandbox_default();
        }
    }

    /// Keep the default sandbox choice coupled to the selected environment.
    /// Without this, selecting an explicit uncontained `host` env still left the
    /// independent sandbox row on global `auto`, so creation probed Podman/Docker
    /// before later launches reverted to the env's `none` backend.
    fn select_host_sandbox_default(&mut self) {
        let host = self.host_key();
        if let Some(profile) = self.profile_defaults.get(&host) {
            self.profile_default = *profile;
            self.profile_sel = usize::from(*profile == thegn_core::config::SandboxProfile::Sealed);
        }
        let Some(want) = self.host_sandbox_defaults.get(&host) else {
            return;
        };
        if let Some(i) = self.sandbox_rows.iter().position(|(key, _)| key == want) {
            self.sandbox_sel = i;
        }
    }

    /// True when the selected host runs on the local machine (so a sandbox
    /// backend is a real choice). A non-local placement (ssh/k8s/provider) is
    /// its own isolation boundary — the sandbox field is host-managed.
    fn host_is_local(&self) -> bool {
        self.host_rows
            .get(self.host_sel)
            .map(|(_, _, local)| *local)
            .unwrap_or(true)
    }

    /// Current host env key (bare env name for `resolve_env`).
    fn host_key(&self) -> String {
        self.host_rows
            .get(self.host_sel)
            .map(|(k, _, _)| k.clone())
            .unwrap_or_else(|| "default".into())
    }

    /// Current sandbox backend key. A non-local host manages its own isolation,
    /// so we submit `"auto"` there and let the env's overlay govern.
    fn sandbox_key(&self) -> String {
        if !self.host_is_local() {
            return "auto".into();
        }
        self.sandbox_rows
            .get(self.sandbox_sel)
            .map(|(k, _)| k.clone())
            .unwrap_or_else(|| "auto".into())
    }

    fn profile_value(&self) -> thegn_core::config::SandboxProfile {
        if self.profile_sel == 1 {
            thegn_core::config::SandboxProfile::Sealed
        } else {
            thegn_core::config::SandboxProfile::Hardened
        }
    }

    fn profile_pin(&self) -> Option<thegn_core::config::SandboxProfile> {
        (self.profile_value() != self.profile_default).then_some(self.profile_value())
    }

    /// Focus one field up (Name is the top). Skips Sandbox for a non-local host.
    fn focus_up(&mut self) {
        self.focus = match self.focus {
            Field::Name => Field::Name,
            Field::Host => Field::Name,
            Field::Sandbox => Field::Host,
            Field::Program if self.host_is_local() => Field::Isolation,
            Field::Program => Field::Host,
            Field::Isolation => Field::Sandbox,
        };
    }

    /// Focus one field down (Program is the bottom). Skips Sandbox for a
    /// non-local host.
    fn focus_down(&mut self) {
        self.focus = match self.focus {
            Field::Name => Field::Host,
            Field::Host if self.host_is_local() => Field::Sandbox,
            Field::Host => Field::Program,
            Field::Sandbox if self.host_is_local() => Field::Isolation,
            Field::Sandbox => Field::Program,
            Field::Isolation => Field::Program,
            Field::Program => Field::Program,
        };
    }

    /// The prep command for the current (host, sandbox) selection — the loop
    /// forwards it to the worker so bring-up overlaps the user's remaining time.
    fn prep_outcome(&self) -> WizardOutcome {
        if self.host_key() == ADD_HOST_KEY || self.setup_kind().is_some() {
            return WizardOutcome::Pending; // sentinel row: nothing to bring up
        }
        WizardOutcome::PrepChosen {
            env: self.host_key(),
            sandbox: self.sandbox_key(),
            profile: self.profile_pin(),
        }
    }

    /// Build a `Submit` from the current selections, or `Pending` if the branch
    /// name has no ASCII letters or digits.
    /// The provider kind of the selected "+ set up `<kind>`…" discovery row, if
    /// the Host selection sits on one.
    fn setup_kind(&self) -> Option<String> {
        self.host_key()
            .strip_prefix(ENV_SETUP_PREFIX)
            .map(str::to_string)
    }

    fn submit(&self) -> WizardOutcome {
        if self.host_key() == ADD_HOST_KEY {
            return WizardOutcome::AddHost;
        }
        if let Some(kind) = self.setup_kind() {
            return WizardOutcome::SetupEnv(kind);
        }
        // The worker slugifies a typed name; one with no letters or digits
        // (e.g. "!!!") slugifies to nothing and could only name the bare
        // prefix, so it is as blank as an empty field.
        if util::slugify(&self.tail).is_empty() {
            return WizardOutcome::Pending;
        }
        let name = if self.name_edited {
            NameChoice::Human(self.tail.clone())
        } else {
            NameChoice::Generated
        };
        WizardOutcome::Submit(WizardChoices {
            name,
            env: self.host_key(),
            sandbox: self.sandbox_key(),
            profile: self.profile_pin(),
            agent: self
                .agent_rows
                .get(self.agent_sel)
                .map(|(k, _)| k.clone())
                .unwrap_or_else(|| "shell".into()),
        })
    }

    /// The full branch-name candidate (prefix + tail) the worker speculates on.
    pub fn candidate(&self) -> String {
        format!("{}{}", self.prefix, self.tail)
    }

    /// The branch prefix the form shows (a template's override, else config).
    pub fn branch_prefix(&self) -> &str {
        &self.prefix
    }

    /// The config the creation worker must run with. A template can override
    /// the branch prefix shown in the form; the worker builds a typed name as
    /// `branch_prefix + slug`, so it must see the same prefix or a custom name
    /// silently loses the template's prefix.
    pub fn worker_config(&self, cfg: &Config) -> Config {
        let mut cfg = cfg.clone();
        cfg.branch_prefix = self.prefix.clone();
        cfg
    }

    /// Build the worker inputs from the same form state used by the launch
    /// handler, including a template's branch-prefix override.
    pub(crate) fn worker_context(
        &self,
        cfg: &Config,
        generation: u64,
        base_override: Option<String>,
    ) -> WorkerCtx {
        WorkerCtx {
            cfg: self.worker_config(cfg),
            repo_root: self.root.clone(),
            candidate: self.candidate(),
            exact_branch: false,
            generation,
            db_path: None,
            base_override,
        }
    }

    /// Seed the wizard from a worktree template (item 54): override the branch
    /// prefix and pre-select the template's sandbox backend + agent so the
    /// common path is "accept and go". Unknown sandbox/agent values leave the
    /// default selection.
    pub fn apply_template(&mut self, tmpl: &thegn_core::config::WorktreeTemplate) {
        if let Some(prefix) = tmpl.branch_prefix.as_ref().filter(|p| !p.is_empty()) {
            self.prefix = prefix.clone();
        }
        if let Some(sb) = tmpl.sandbox.as_deref()
            && let Some(i) = self.sandbox_rows.iter().position(|(k, _)| k == sb)
        {
            self.sandbox_sel = i;
        }
        if let Some(agent) = tmpl.agent.as_deref()
            && let Some(i) = self.agent_rows.iter().position(|(k, _)| k == agent)
        {
            self.agent_sel = i;
        }
    }

    /// Adopt the worker's collision-free suggestion — only while the field is
    /// pristine (a typed name is never clobbered).
    pub fn apply_name_suggestion(&mut self, suggested: &str) {
        self.name_checked = true;
        if !self.name_edited {
            self.tail = suggested
                .strip_prefix(&self.prefix)
                .unwrap_or(suggested)
                .to_string();
        }
    }

    /// Inject bracketed-paste text. Only the Name field is a text input, so a
    /// paste appends there (newlines stripped so it can't submit); pastes on
    /// the cycle/list fields are ignored.
    pub fn handle_paste(&mut self, text: &str) {
        if self.failure.is_some() || self.focus != Field::Name {
            return;
        }
        // Drop every control character (newlines so a paste can't submit,
        // including ESC from copied terminal output), like the other
        // wizards' text fields.
        for c in text.chars().filter(|c| !c.is_control()) {
            self.tail.push(c);
            self.name_edited = true;
            self.name_error = None;
        }
    }

    pub fn handle_key(&mut self, key: &KeyCode, mods: Modifiers) -> WizardOutcome {
        if mods.contains(Modifiers::CTRL) {
            return match key {
                KeyCode::Char('c' | 'C' | 'g' | 'G') => WizardOutcome::Cancel,
                _ => WizardOutcome::Pending,
            };
        }
        if mods.contains(Modifiers::ALT) || mods.contains(Modifiers::SUPER) {
            return WizardOutcome::Pending;
        }
        if crate::input::is_escape_key(key) {
            return WizardOutcome::Cancel;
        }
        if self.failure.is_some() {
            return WizardOutcome::Pending;
        }
        // Enter is field-specific: it *creates* only on the Program list (the
        // terminal field the wizard opens on); on every other field it means
        // "confirm this, move on" and advances focus toward Program — so an
        // Enter while editing Name/Host/Sandbox never silently creates.
        match self.focus {
            // Text field: characters (including j/k/h/l) type literally; only
            // the arrows (and Enter, as "next") move focus.
            Field::Name => {
                match key {
                    KeyCode::Enter | KeyCode::DownArrow => self.focus_down(),
                    KeyCode::UpArrow => self.focus_up(),
                    KeyCode::Backspace => {
                        // Popping marks the field edited; `|=` keeps an earlier
                        // edit flag set and avoids a nested `if`.
                        self.name_edited |= self.tail.pop().is_some();
                        self.name_error = None;
                    }
                    KeyCode::Char(c) => {
                        self.tail.push(*c);
                        self.name_edited = true;
                        self.name_error = None;
                    }
                    _ => {}
                }
                WizardOutcome::Pending
            }
            // Inline cycle rows: ←/→ (or h/l) cycle the value; ↑/↓ (or k/j)
            // move focus. A changed value fires PrepChosen so the worker can
            // begin bring-up.
            Field::Host => match key {
                KeyCode::LeftArrow | KeyCode::Char('h') => {
                    if self.host_sel > 0 {
                        self.host_sel -= 1;
                        self.select_host_sandbox_default();
                        return self.prep_outcome();
                    }
                    WizardOutcome::Pending
                }
                KeyCode::RightArrow | KeyCode::Char('l') => {
                    if self.host_sel + 1 < self.host_rows.len() {
                        self.host_sel += 1;
                        self.select_host_sandbox_default();
                        return self.prep_outcome();
                    }
                    WizardOutcome::Pending
                }
                KeyCode::UpArrow | KeyCode::Char('k') => {
                    self.focus_up();
                    WizardOutcome::Pending
                }
                KeyCode::Enter if self.host_key() == ADD_HOST_KEY => WizardOutcome::AddHost,
                KeyCode::Enter if self.setup_kind().is_some() => {
                    WizardOutcome::SetupEnv(self.setup_kind().unwrap_or_default())
                }
                KeyCode::Enter | KeyCode::DownArrow | KeyCode::Char('j') => {
                    self.focus_down();
                    WizardOutcome::Pending
                }
                _ => WizardOutcome::Pending,
            },
            Field::Sandbox => match key {
                KeyCode::LeftArrow | KeyCode::Char('h') => {
                    if self.sandbox_sel > 0 {
                        self.sandbox_sel -= 1;
                        return self.prep_outcome();
                    }
                    WizardOutcome::Pending
                }
                KeyCode::RightArrow | KeyCode::Char('l') => {
                    if self.sandbox_sel + 1 < self.sandbox_rows.len() {
                        self.sandbox_sel += 1;
                        return self.prep_outcome();
                    }
                    WizardOutcome::Pending
                }
                KeyCode::UpArrow | KeyCode::Char('k') => {
                    self.focus_up();
                    WizardOutcome::Pending
                }
                KeyCode::Enter | KeyCode::DownArrow | KeyCode::Char('j') => {
                    self.focus_down();
                    WizardOutcome::Pending
                }
                _ => WizardOutcome::Pending,
            },
            Field::Isolation => match key {
                KeyCode::LeftArrow
                | KeyCode::Char('h')
                | KeyCode::RightArrow
                | KeyCode::Char('l') => {
                    self.profile_sel = 1 - self.profile_sel;
                    self.prep_outcome()
                }
                KeyCode::UpArrow | KeyCode::Char('k') => {
                    self.focus_up();
                    WizardOutcome::Pending
                }
                KeyCode::Enter | KeyCode::DownArrow | KeyCode::Char('j') => {
                    self.focus_down();
                    WizardOutcome::Pending
                }
                _ => WizardOutcome::Pending,
            },
            // Full list: ↑/↓ (or k/j) move within it; ↑ at the top moves focus
            // up to the choice rows; Enter creates (this is the only field that
            // submits).
            Field::Program => match key {
                KeyCode::Enter => {
                    let outcome = self.submit();
                    if outcome == WizardOutcome::Pending && util::slugify(&self.tail).is_empty() {
                        self.name_error = Some(
                            "branch name needs at least one ASCII letter or digit".into(),
                        );
                    }
                    outcome
                }
                KeyCode::DownArrow | KeyCode::Char('j') => {
                    let max = self.agent_rows.len().saturating_sub(1);
                    self.agent_sel = self.agent_sel.saturating_add(1).min(max);
                    WizardOutcome::Pending
                }
                KeyCode::UpArrow | KeyCode::Char('k') => {
                    if self.agent_sel == 0 {
                        self.focus_up();
                    } else {
                        self.agent_sel -= 1;
                    }
                    WizardOutcome::Pending
                }
                // The wizard opens on this list, so a user who just starts
                // typing a branch name would otherwise have every key dropped
                // and silently get the generated name. Route name characters
                // to the Name field (j/k stay list navigation here).
                KeyCode::Char(c) if c.is_ascii_alphanumeric() => {
                    self.focus = Field::Name;
                    self.tail.push(*c);
                    self.name_edited = true;
                    self.name_error = None;
                    WizardOutcome::Pending
                }
                _ => WizardOutcome::Pending,
            },
        }
    }

    /// Paint the single-plane form as a centered layer: name, host, sandbox,
    /// program list, and a footer hint.
    pub fn render(&self, surface: &mut Surface, screen: Rect) {
        if let Some(error) = &self.failure {
            self.render_failure(surface, screen, error);
            return;
        }
        let show_collision = self.focus == Field::Name && !self.name_checked && !self.name_edited;
        // name + host + sandbox + isolation + program header + list, with a
        // compact explanation block and the optional collision line.
        let explanation_text = if self.host_is_local() {
            let explanation = thegn_core::sandbox_pin::explain(self.profile_value());
            if self.profile_value() == thegn_core::config::SandboxProfile::Sealed {
                vec![
                    explanation.one_liner,
                    "Home is private and empty; credentials, SSH and thegn state are hidden.",
                    "No network or VPN attachments; all Linux capabilities are dropped.",
                    "SSH/provider envs and run-on-host are refused.",
                    "Unsealable launch requests are refused, never downgraded.",
                ]
            } else {
                vec![
                    explanation.one_liner,
                    "Hides ~/.ssh keys, cloud CLI logins, token files and repos beside this one.",
                    "The rest of home stays readable; files outside the worktree are read-only.",
                    explanation.network,
                    "SSH/provider envs and run-on-host work.",
                ]
            }
        } else {
            Vec::new()
        };
        let mut explanation_lines = explanation_text
            .iter()
            .flat_map(|text| seg::wrap(&[seg(Tok::Slot(S::Dim), *text)], 52, 0))
            .collect::<Vec<_>>();
        let hint_lines = self
            .agent_hint
            .map(|h| seg::wrap(&[seg(Tok::Slot(S::Dim), h)], 50, 0))
            .unwrap_or_default();
        let fixed_rows = 5
            + usize::from(show_collision)
            + usize::from(self.name_error.is_some())
            + self.agent_rows.len()
            + hint_lines.len();
        let explanation_budget = screen.rows.saturating_sub(fixed_rows + 4);
        explanation_lines.truncate(explanation_budget);
        let explain_rows = explanation_lines.len();
        let body_rows = 5
            + explain_rows
            + usize::from(show_collision)
            + usize::from(self.name_error.is_some())
            + self.agent_rows.len()
            + hint_lines.len();
        let spec = LayerSpec {
            title: format!("new worktree — {}", self.repo_slug),
            badge: Some(" Alt+w ".into()),
            cols: 54,
            rows: body_rows + 2,
            anchor: Anchor::Center,
            ..LayerSpec::default()
        };
        let Some(inner) = open_layer(surface, screen, &spec) else {
            return;
        };
        let panel = Tok::Slot(S::Panel);
        // Label foreground: accent+bold for the focused field, faint otherwise.
        let label_fg = |focused: bool| {
            if focused {
                Tok::Slot(S::Accent)
            } else {
                Tok::Slot(S::Faint)
            }
        };
        let mut y = inner.y;

        // --- branch name (editable) ---------------------------------------
        let name_focused = self.focus == Field::Name;
        seg::draw_line(
            surface,
            inner.x,
            y,
            inner.cols,
            &Line::segs(vec![
                seg(label_fg(name_focused), "branch  ❯ ".to_string()).bold(),
                seg(Tok::Slot(S::Faint), self.prefix.clone()),
                seg(Tok::Slot(S::Text), self.tail.clone()),
                if name_focused {
                    crate::seg::caret()
                } else {
                    sp(0)
                },
            ]),
            panel,
        );
        y += 1;
        if show_collision {
            seg::draw_line(
                surface,
                inner.x,
                y,
                inner.cols,
                &Line::segs(vec![
                    sp(10),
                    seg(Tok::Slot(S::Faint), "checking collisions…".to_string()),
                ]),
                panel,
            );
            y += 1;
        }
        if let Some(error) = &self.name_error {
            seg::draw_line(
                surface,
                inner.x,
                y,
                inner.cols,
                &Line::segs(vec![sp(10), seg(Tok::Slot(S::Accent), error.clone())]),
                panel,
            );
            y += 1;
        }

        // --- host (inline cycle) ------------------------------------------
        let host_focused = self.focus == Field::Host;
        let host_label = self
            .host_rows
            .get(self.host_sel)
            .map(|(_, l, _)| l.as_str())
            .unwrap_or("default");
        let mut host_segs = self.cycle_row("host   ", host_focused, host_label);
        // Host-readiness badge (hosts-as-resources): dim, after the label, for
        // envs bound to a `[host.*]` entry.
        if let Some(badge) = self.host_badges.get(&self.host_key()) {
            host_segs.push(seg(Tok::Slot(S::Dim), format!("  {badge}")));
        }
        seg::draw_line(
            surface,
            inner.x,
            y,
            inner.cols,
            &Line::segs(host_segs),
            panel,
        );
        y += 1;

        // --- sandbox (inline cycle when local; host-managed otherwise) -----
        let sb_focused = self.focus == Field::Sandbox;
        if self.host_is_local() {
            let sb_label = self
                .sandbox_rows
                .get(self.sandbox_sel)
                .map(|(_, l)| l.as_str())
                .unwrap_or("auto");
            seg::draw_line(
                surface,
                inner.x,
                y,
                inner.cols,
                &Line::segs(self.cycle_row("sandbox", sb_focused, sb_label)),
                panel,
            );
        } else {
            seg::draw_line(
                surface,
                inner.x,
                y,
                inner.cols,
                &Line::segs(vec![
                    seg(Tok::Slot(S::Faint), "sandbox   ".to_string()),
                    seg(Tok::Slot(S::Dim), "· managed by host".to_string()),
                ]),
                panel,
            );
        }
        y += 1;

        // --- per-worktree isolation profile (local worktrees only) --------
        if self.host_is_local() {
            let focused = self.focus == Field::Isolation;
            let profile = self.profile_value();
            let label = if profile == self.profile_default {
                format!("{} (default)", profile.as_str())
            } else {
                profile.as_str().to_string()
            };
            seg::draw_line(
                surface,
                inner.x,
                y,
                inner.cols,
                &Line::segs(self.cycle_row("isolation", focused, &label)),
                panel,
            );
            y += 1;
            for line in explanation_lines {
                seg::draw_line(surface, inner.x, y, inner.cols, &Line::segs(line), panel);
                y += 1;
            }
        }

        // --- program (full list, the primary selection) -------------------
        let prog_focused = self.focus == Field::Program;
        seg::draw_line(
            surface,
            inner.x,
            y,
            inner.cols,
            &Line::segs(vec![
                seg(label_fg(prog_focused), "program".to_string()).bold(),
            ]),
            panel,
        );
        y += 1;
        for (row, (_, label)) in self.agent_rows.iter().enumerate() {
            let selected = row == self.agent_sel;
            let pad = if selected && prog_focused {
                Tok::SelAccent
            } else {
                panel
            };
            let marker = if selected {
                seg(Tok::Slot(S::Accent), "❯ ").bold()
            } else {
                sp(2)
            };
            let mut l = seg(
                if selected {
                    Tok::Slot(S::Text)
                } else {
                    Tok::Slot(S::Dim)
                },
                label.clone(),
            );
            if selected {
                l = l.bold();
            }
            seg::draw_line(
                surface,
                inner.x,
                y,
                inner.cols,
                &Line::segs(vec![marker, l]),
                pad,
            );
            y += 1;
        }
        for line in hint_lines {
            seg::draw_line(surface, inner.x, y, inner.cols, &Line::segs(line), panel);
            y += 1;
        }

        // Enter creates only on the Program list; elsewhere it advances focus.
        let enter_verb = if self.focus == Field::Program {
            "enter create"
        } else {
            "enter next"
        };
        seg::draw_line(
            surface,
            inner.x,
            inner.y + inner.rows - 1,
            inner.cols,
            &Line::segs(vec![seg(
                Tok::Slot(S::Faint),
                format!("↑↓ move · ←→ change · {enter_verb} · esc cancel"),
            )]),
            panel,
        );
    }

    fn render_failure(&self, surface: &mut Surface, screen: Rect, error: &str) {
        let cols = 70.min(screen.cols.saturating_sub(6));
        let lines = seg::wrap(&[seg(Tok::Slot(S::Text), error)], cols, 0);
        let spec = LayerSpec {
            title: format!("new worktree — {}", self.repo_slug),
            cols,
            rows: lines.len() + 4,
            ..LayerSpec::default()
        };
        let Some(inner) = open_layer(surface, screen, &spec) else {
            return;
        };
        let panel = Tok::Slot(S::Panel);
        let mut body = vec![
            Line::segs(vec![
                seg(Tok::Slot(S::Accent), "Could not prepare worktree").bold(),
            ]),
            Line::Blank,
        ];
        body.extend(lines.into_iter().map(Line::segs));
        // Reserve the last visible row for dismissal, including small screens.
        for (row, line) in body.iter().take(inner.rows.saturating_sub(1)).enumerate() {
            seg::draw_line(surface, inner.x, inner.y + row, inner.cols, line, panel);
        }
        seg::draw_line(
            surface,
            inner.x,
            inner.y + inner.rows - 1,
            inner.cols,
            &Line::segs(vec![seg(
                Tok::Slot(S::Faint),
                "esc close · fix the error, then reopen",
            )]),
            panel,
        );
    }

    /// A `label  ‹ value ›` inline choice row; the chevrons appear only when the
    /// field is focused (signalling it is cyclable with ←/→).
    fn cycle_row(&self, label: &str, focused: bool, value: &str) -> Vec<Seg> {
        let fg = if focused {
            Tok::Slot(S::Accent)
        } else {
            Tok::Slot(S::Faint)
        };
        let mut segs = vec![seg(fg, format!("{label} ")).bold()];
        if focused {
            segs.push(seg(Tok::Slot(S::Accent), "‹ ".to_string()));
            segs.push(seg(Tok::Slot(S::Text), value.to_string()).bold());
            segs.push(seg(Tok::Slot(S::Accent), " ›".to_string()));
        } else {
            segs.push(seg(Tok::Slot(S::Text), value.to_string()));
        }
        segs
    }
}

// ---------------------------------------------------------------------------
// Creation progress
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateStep {
    ResolveBase,
    CreateWorktree,
    InitSubmodules,
    FinalizeName,
    SandboxPrep,
    Register,
    LaunchAgent,
}

impl CreateStep {
    const ALL: [CreateStep; 7] = [
        CreateStep::ResolveBase,
        CreateStep::CreateWorktree,
        CreateStep::InitSubmodules,
        CreateStep::FinalizeName,
        CreateStep::SandboxPrep,
        CreateStep::Register,
        CreateStep::LaunchAgent,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            CreateStep::ResolveBase => "resolve base",
            CreateStep::CreateWorktree => "create worktree",
            CreateStep::InitSubmodules => "initialize submodules",
            CreateStep::FinalizeName => "finalize name",
            CreateStep::SandboxPrep => "sandbox",
            CreateStep::Register => "register",
            CreateStep::LaunchAgent => "launch agent",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum StepState {
    Pending,
    Running,
    Done,
    Skipped,
    Failed(String),
}

impl StepState {
    /// Lower creation state onto the shared visual `chrome::StepState` — the
    /// one place the creation domain maps into the standard loading vocabulary.
    /// `Skipped` reads as `Done` (it completed, just for free); the `Failed`
    /// error string is surfaced separately as the row's detail sub-line.
    fn to_visual(&self) -> crate::chrome::StepState {
        use crate::chrome::StepState as V;
        match self {
            StepState::Pending => V::Pending,
            StepState::Running => V::Active,
            StepState::Done | StepState::Skipped => V::Done,
            StepState::Failed(_) => V::Failed,
        }
    }
}

/// Events from the worker (and the spinner ticker) to the loop. Tagged with
/// the creation generation so a cancelled run's stragglers die on arrival.
#[derive(Debug)]
pub enum CreateEvent {
    /// Preflight result: resolved base + the collision-free name suggestion.
    Preflight { generation: u64, suggested: String },
    Step {
        generation: u64,
        step: CreateStep,
        state: StepState,
        detail: Option<String>,
    },
    /// The worktree now exists at its final name/path: the loop opens its tab
    /// (so the loading splash renders in the tab's center) while the worker
    /// finishes registration + launch-spec composition off-thread.
    TabOpened {
        generation: u64,
        tab: String,
        path: String,
        /// The host env the user chose in the wizard. Carried here (before the
        /// DB row is written in the Register step) so the loading splash's
        /// context block resolves the *actual* pick instead of the ambient
        /// default — e.g. a local host against a provider `default_env`.
        env: String,
    },
    Done {
        generation: u64,
        payload: Box<CreatedWorktree>,
    },
    /// The issue-link write for a completed Start finished on the DB writer.
    IssueLinkPersisted {
        generation: u64,
        error: Option<String>,
    },
    /// Terminal failure: the worker cleaned up (best effort) and exited.
    Failed {
        generation: u64,
        step: CreateStep,
        error: String,
    },
    /// The env bring-up failed RECOVERABLY (`failover = "ask"`/`"halt"`): unlike
    /// [`CreateEvent::Failed`], the git worktree AND its registry row are KEPT.
    /// The loop retires the creation markers but leaves the tab in place, then
    /// raises the same ask/halt modal the launch path uses — so the user can
    /// retry the bring-up or run the worktree on the host, instead of the create
    /// path silently deleting a worktree over a down provider.
    Halted {
        generation: u64,
        halt: crate::agent::SandboxHalt,
    },
}

/// Everything the loop needs to adopt the finished worktree: the group/tab
/// names, and a fully-resolved launch spec so the only loop-side work is the
/// (fast) openpty+exec.
#[derive(Debug)]
pub struct CreatedWorktree {
    pub tab: String,
    pub branch: String,
    pub path: String,
    pub git_identity: Option<thegn_core::worktree::GitWorktreeIdentity>,
    pub agent: String,
    pub spec: crate::agent::LaunchSpec,
    /// The host env the worktree was created on (`""` = the ambient local
    /// default) — what `[env.<name>] notify_ready` is looked up by.
    pub env: String,
    /// The `agent_dispatches` row recorded for this launch (tracker dispatch);
    /// `None` for wizard creations (THE-733).
    pub dispatch_id: Option<i64>,
}

/// Commands from the loop (wizard decisions) to the worker.
#[derive(Debug)]
pub enum WizardCmd {
    /// The user settled on a (host env, sandbox) pair — start bring-up/ensure
    /// early so it overlaps the rest of the wizard.
    PrepChosen {
        env: String,
        sandbox: String,
        profile: Option<thegn_core::config::SandboxProfile>,
    },
    Submit(WizardChoices),
    Cancel,
}

/// The creation-progress model. Created at Alt+w so pre-submit events (the
/// speculative create) accumulate; once the worktree's tab opens
/// ([`CreateEvent::TabOpened`]) its rows are projected into the tab's loading
/// splash via [`CreationProgress::to_load_steps`].
#[derive(Debug)]
pub struct CreationProgress {
    pub branch: String,
    rows: Vec<(CreateStep, StepState, Option<String>)>,
    pub failed: bool,
}

impl CreationProgress {
    pub fn new(branch: String) -> Self {
        CreationProgress {
            branch,
            rows: CreateStep::ALL
                .iter()
                .map(|s| (*s, StepState::Pending, None))
                .collect(),
            failed: false,
        }
    }

    /// Project the accumulated steps into the shared per-tab loading splash's
    /// [`LoadStep`]s, so the new worktree's center renders the same
    /// sprite-style "setting up…" screen the materialize path uses. A skipped
    /// step reads as done (it completed, just for free).
    pub fn to_load_steps(&self) -> Vec<LoadStep> {
        let mut plan = crate::loading::plan::LoadPlan::new();
        for (step, state, detail) in &self.rows {
            let vs = state.to_visual();
            let detail = match (state, detail) {
                (StepState::Failed(error), _) => {
                    Some(crate::provision_recover::sanitize_detail(error))
                }
                (_, detail) => detail.clone(),
            };
            plan = match detail {
                Some(d) => plan.step_detail(step.label(), vs, d),
                None => plan.step(step.label(), vs),
            };
        }
        plan.into_steps()
    }

    pub fn apply(&mut self, step: CreateStep, state: StepState, detail: Option<String>) {
        if matches!(state, StepState::Failed(_)) {
            self.failed = true;
        }
        if let Some(row) = self.rows.iter_mut().find(|(s, _, _)| *s == step) {
            let state_changed = row.1 != state;
            row.1 = state;
            if detail.is_some() || state_changed {
                row.2 = detail;
            }
        }
    }

    #[cfg(test)]
    pub fn state(&self, step: CreateStep) -> &StepState {
        &self
            .rows
            .iter()
            .find(|(s, _, _)| *s == step)
            .expect("all steps present")
            .1
    }
}

// ---------------------------------------------------------------------------
// Worker pipeline
// ---------------------------------------------------------------------------

/// Per-invocation inputs for [`run_worker`].
pub struct WorkerCtx {
    pub cfg: Config,
    pub repo_root: PathBuf,
    /// Full branch-name candidate (prefix included) from the wizard prefill.
    pub candidate: String,
    /// Keep `candidate` as the branch ref, without deduping or renaming it.
    pub exact_branch: bool,
    pub generation: u64,
    /// Test seam: `Some(path)` opens the DB there instead of the default
    /// state dir (this shell often runs inside a live thegn).
    pub db_path: Option<PathBuf>,
    /// Fork source: when `Some(branch)`, the new worktree branches from this
    /// ref instead of the configured/auto-resolved base (sidebar "fork
    /// worktree", item 52). Empty/None falls back to `resolve_base`.
    pub base_override: Option<String>,
}

/// Preserve Git's failure reason: a missing ref, an inaccessible repository,
/// and an unborn branch must not all be reported as "no commits".
#[expect(
    clippy::disallowed_methods,
    reason = "called only by run_worker on spawn_blocking threads, or synchronous tests"
)]
fn verify_base(root: &Path, base: &str) -> Result<(), String> {
    let result = util::git_cmd(root)
        .args([
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{base}^{{commit}}"),
        ])
        .output();
    let reason = match result {
        Ok(output) if output.status.success() => return Ok(()),
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.trim().is_empty() {
                format!("git exited with {}", output.status)
            } else {
                stderr.trim().to_string()
            }
        }
        Err(error) => format!("could not run git: {error}"),
    };
    let branch_ref = if base.starts_with("refs/heads/") {
        base.to_string()
    } else {
        format!("refs/heads/{base}")
    };
    let unborn = match GitLoc::Local(root.to_path_buf()).git_text(&[
        "symbolic-ref",
        "--quiet",
        "HEAD",
    ]) {
        Ok(head) => head == branch_ref,
        Err(error) => {
            tracing::debug!(root = %root.display(), %error, "could not probe HEAD while resolving base");
            false
        }
    } && util::git_cmd(root)
        .args(["show-ref", "--verify", "--quiet", &branch_ref])
        .output()
        .is_ok_and(|output| output.status.code() == Some(1));
    if unborn {
        return Err(format!(
            "Base branch '{base}' has no commit yet. Make an initial commit before creating a worktree. Repository: {}. Git: {reason}",
            root.display()
        ));
    }
    Err(format!(
        "Cannot resolve base '{base}': {reason} (repository: {})",
        root.display()
    ))
}

/// The blocking half of worktree creation, run on a `spawn_blocking` thread:
/// preflight (collision-free name + base), speculative `git worktree add`
/// under the suggested name, then a command loop driven by the wizard —
/// sandbox prep on `PrepChosen`, rename/register/compose on `Submit`,
/// cleanup on `Cancel`. Every transition is an event + `notify()`.
pub fn run_worker(
    ctx: WorkerCtx,
    cmds: std::sync::mpsc::Receiver<WizardCmd>,
    events: tokio::sync::mpsc::UnboundedSender<CreateEvent>,
    notify: impl Fn(),
) {
    let started = std::time::Instant::now();
    let generation = ctx.generation;
    let root = ctx.repo_root.as_path();
    let cfg = &ctx.cfg;
    let send = |ev: CreateEvent| {
        let _ = events.send(ev); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
        notify();
    };
    let step = |s: CreateStep, state: StepState, detail: Option<String>| {
        tracing::info!(
            target: "thegn::worktree_create",
            since_ms = started.elapsed().as_millis() as u64,
            repo = %root.display(),
            step = s.label(),
            state = ?state,
            "step"
        );
        send(CreateEvent::Step {
            generation,
            step: s,
            state,
            detail,
        });
    };
    let fail = |s: CreateStep, error: String| {
        step(s, StepState::Failed(error.clone()), None);
        send(CreateEvent::Failed {
            generation,
            step: s,
            error,
        });
    };
    // A RECOVERABLE env bring-up failure (failover ask/halt): unlike `fail`, the
    // git worktree + its registry row are kept and the loop hands off to the
    // launch-side ask/halt modal. See [`CreateEvent::Halted`].
    let halted = |halt: crate::agent::SandboxHalt| {
        send(CreateEvent::Halted { generation, halt });
    };
    let open_db = || match &ctx.db_path {
        Some(p) => Db::open_at(p),
        None => Db::open(),
    };

    // --- preflight: taken names + base, then the collision-free suggestion.
    step(CreateStep::ResolveBase, StepState::Running, None);
    let taken = match worktree::BranchSet::load_checked(root) {
        Ok(taken) => taken,
        Err(error) => {
            fail(CreateStep::ResolveBase, error);
            return;
        }
    };
    // Fork (item 52) branches from the chosen source ref; otherwise the
    // configured/auto-resolved base.
    let base = match ctx.base_override.as_deref() {
        Some(b) if !b.is_empty() => b.to_string(),
        _ => match worktree::resolve_base_checked(root, cfg) {
            Ok(base) => base,
            Err(error) => {
                fail(CreateStep::ResolveBase, error);
                return;
            }
        },
    };
    if let Err(error) = verify_base(root, &base) {
        fail(CreateStep::ResolveBase, error);
        return;
    }
    let mut branch = if ctx.exact_branch {
        ctx.candidate.clone()
    } else {
        worktree::dedupe(&ctx.candidate, &taken)
    };
    send(CreateEvent::Preflight {
        generation,
        suggested: branch.clone(),
    });
    step(CreateStep::ResolveBase, StepState::Done, Some(base.clone()));

    // --- speculative create under the suggested name (the dominant cost —
    // overlaps the checkout with the user's wizard time).
    step(CreateStep::CreateWorktree, StepState::Running, None);
    // THE-516: resolve the checkout path and workspace slug as identities;
    // either failing refuses the create instead of aliasing another repo's
    // or branch's checkout/tab.
    let mut path = match worktree::allocate_worktree_path(root, &branch, cfg) {
        Ok(path) => path,
        Err(e) => {
            fail(
                CreateStep::CreateWorktree,
                format!("worktree identity: {e}"),
            );
            return;
        }
    };
    // Claim the checkout before it exists on disk so discovery never
    // adopts a path this worker owns (THE-2684): the worker registers the
    // row itself on submit or rolls the checkout back on cancel, and a
    // mid-flight adoption would render a `tg/…` sidebar row that outlives
    // the rollback. Held until the worker exits, on every path.
    let mut _claim = crate::worktree_discovery::claim_creation_path(&path);
    // Display label for the hook's `$THEGN_WORKSPACE` only. The AUTHORITATIVE
    // slug (the tab key) is resolved later from the worker's own DB handle:
    // opening a second connection here would make an unrelated busy/locked
    // state abandon a checkout that is otherwise fine (THE-516 review).
    let hook_workspace = hook_workspace_slug(root, ctx.db_path.as_deref());
    let pre = crate::worktree_lifecycle::run_event(
        cfg,
        root,
        &path,
        &branch,
        &hook_workspace,
        thegn_core::hooks::HookEvent::PreCreate,
        thegn_core::hooks::HookExecutionMode::User,
    );
    if pre.blocked() {
        fail(CreateStep::CreateWorktree, pre.message());
        return;
    }
    if let Err(e) = worktree::add_checked_with_state(root, &branch, &base, &path, cfg) {
        let error = crate::worktree_lifecycle::create_failure_after_add(
            e.message.clone(),
            cfg,
            root,
            &path,
            &branch,
            &e,
        );
        fail(CreateStep::CreateWorktree, error);
        return;
    }
    step(CreateStep::InitSubmodules, StepState::Running, None);
    match crate::git_worktree::initialize(cfg, root, &path, None) {
        Ok(true) => step(CreateStep::InitSubmodules, StepState::Done, None),
        Ok(false) => step(CreateStep::InitSubmodules, StepState::Skipped, None),
        Err(e) => step(CreateStep::InitSubmodules, StepState::Done, Some(e)),
    }
    // Seed configured skills while still on the wizard's blocking worker.
    // Conflicts and discovery failures stay best-effort diagnostics.
    crate::skill_seed::seed_if_enabled(cfg, &path, thegn_core::skills::SeedPhase::Create);
    step(CreateStep::CreateWorktree, StepState::Done, None);

    // --- command loop: the wizard drives the rest.
    // Keyed on (env, backend, profile): all three feed placement/isolation
    // bring-up, so a change to any of them invalidates a prior prep.
    let mut prepped: Option<(
        String,
        String,
        Option<thegn_core::config::SandboxProfile>,
        crate::agent::SandboxOutcome,
    )> = None;
    let prep = |env: &str,
                backend: &str,
                profile: Option<thegn_core::config::SandboxProfile>,
                wt: &Path|
     -> anyhow::Result<crate::agent::SandboxOutcome> {
        let wt_s = wt.to_string_lossy();
        let loc = GitLoc::from_db(&wt_s, None);
        let selection = profile.map_or_else(
            || thegn_core::sandbox_pin::EnvSelection::named(env),
            |profile| thegn_core::sandbox_pin::EnvSelection::named(env).with_profile(profile),
        );
        // A wizard pick is a fresh, explicit user choice — it wins over config
        // (even a non-"auto" `[sandbox] backend`), so `choice_is_explicit = true`.
        crate::agent::prepare_sandbox_env_with_selection(
            cfg,
            root,
            &wt_s,
            &loc,
            Some(backend),
            true,
            &selection,
            None,
        )
    };
    // The auto chain's host fallback is visible in the step detail; an
    // explicit choice that can't be honored errors instead (no silent host
    // fallback) and fails the creation below.
    let sandbox_detail = |o: &crate::agent::SandboxOutcome| -> String {
        if o.spec.is_none() && !o.warnings.is_empty() {
            format!("{} — fallback", o.backend_label)
        } else {
            o.backend_label.clone()
        }
    };
    let choices = loop {
        match cmds.recv() {
            // The loop dropped the sender without a verdict (shutdown): leave
            // the worktree in place — resurrect picks it up next session.
            Err(_) => return,
            Ok(WizardCmd::Cancel) => {
                match crate::worktree_lifecycle::rollback_remove(cfg, root, &path, &branch) {
                    Ok(()) => {
                        // A hydration pass can still have registered the
                        // mid-flight checkout when its discovery snapshot was
                        // read before this worker claimed the path
                        // (THE-2684). The checkout is gone now, so retire its
                        // row too instead of leaving a `tg/…` sidebar ghost
                        // for the next hydration to reap.
                        if let Ok(db) = open_db() {
                            let path_s = path.to_string_lossy().into_owned();
                            let _ = db.del_worktree(&path_s); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
                        }
                    }
                    Err(error) => {
                        thegn_core::msg::warn(&format!(
                            "wizard cancellation cleanup failed: {error}"
                        ));
                    }
                }
                tracing::info!(
                    target: "thegn::worktree_create",
                    since_ms = started.elapsed().as_millis() as u64,
                    "cancelled — speculative worktree removed"
                );
                return;
            }
            Ok(WizardCmd::PrepChosen {
                env,
                sandbox,
                profile,
            }) => {
                if prepped
                    .as_ref()
                    .map(|(e, b, p, _)| (e.as_str(), b.as_str(), *p))
                    == Some((env.as_str(), sandbox.as_str(), profile))
                {
                    continue; // re-fired with the same (env, backend)
                }
                step(CreateStep::SandboxPrep, StepState::Running, None);
                match prep(&env, &sandbox, profile, &path) {
                    Ok(outcome) => {
                        step(
                            CreateStep::SandboxPrep,
                            StepState::Done,
                            Some(sandbox_detail(&outcome)),
                        );
                        prepped = Some((env, sandbox, profile, outcome));
                    }
                    Err(e) => {
                        // Non-fatal: user is still browsing — show the backend
                        // as unavailable without closing the wizard or removing
                        // the worktree. Submit re-runs prep with the final pick
                        // and fails fatally there if it's still unavailable.
                        step(
                            CreateStep::SandboxPrep,
                            StepState::Failed(crate::sandbox_failure::failure_detail(&e)),
                            None,
                        );
                        prepped = None;
                    }
                }
            }
            Ok(WizardCmd::Submit(choices)) => break choices,
        }
    };

    // --- finalize name: accepted prefill is free; a typed name is a
    // metadata-only branch rename + worktree move.
    match &choices.name {
        NameChoice::Generated => {
            step(CreateStep::FinalizeName, StepState::Skipped, None);
        }
        NameChoice::Human(tail) => {
            let want = match worktree::BranchSet::load_checked(root) {
                // A name with no letters or digits slugifies to nothing: the
                // only rename target would be the bare prefix (invalid, or
                // empty with `branch_prefix = ""`), so keep the generated name
                // and say why instead of leaving the step unreported.
                Ok(_) if util::slugify(tail).is_empty() => {
                    step(
                        CreateStep::FinalizeName,
                        StepState::Done,
                        Some(format!(
                            "typed name has no letters or digits — kept {branch}"
                        )),
                    );
                    String::new()
                }
                Ok(taken) => worktree::dedupe(&worktree::human_base(tail, cfg), &taken),
                Err(why) => {
                    // Cannot prove the typed name free: do not rename; keep the
                    // generated name like any other rename failure.
                    step(
                        CreateStep::FinalizeName,
                        StepState::Done,
                        Some(format!("rename failed — kept {branch} ({why})")),
                    );
                    String::new()
                }
            };
            if want.is_empty() {
                // finalize-name already reported above
            } else if want == branch {
                step(CreateStep::FinalizeName, StepState::Skipped, None);
            } else {
                step(CreateStep::FinalizeName, StepState::Running, None);
                match rename_with_collision_retry(root, &path, &branch, &want, cfg) {
                    Ok((new_path, final_branch)) => {
                        branch = final_branch;
                        // Re-claim under the moved path so discovery stays off
                        // the checkout across the rename: the fresh claim is
                        // inserted before this assignment drops the old one,
                        // so no window exists without one.
                        _claim = crate::worktree_discovery::claim_creation_path(&new_path);
                        path = new_path;
                        // A sandbox container is keyed by the worktree path —
                        // re-ensure for the moved path (cheap next to a checkout).
                        if let Some((env, backend, profile, outcome)) = prepped.as_mut()
                            && outcome.spec.is_some()
                        {
                            let env = env.clone();
                            let backend = backend.clone();
                            step(CreateStep::SandboxPrep, StepState::Running, None);
                            let profile = *profile;
                            match prep(&env, &backend, profile, &path) {
                                Ok(redo) => {
                                    step(
                                        CreateStep::SandboxPrep,
                                        StepState::Done,
                                        Some(sandbox_detail(&redo)),
                                    );
                                    *outcome = redo;
                                }
                                Err(e) => {
                                    let detail = crate::sandbox_failure::failure_detail(&e);
                                    let error = match crate::worktree_lifecycle::rollback_remove(
                                        cfg, root, &path, &branch,
                                    ) {
                                        Ok(()) => detail,
                                        Err(cleanup) => {
                                            format!("{detail}; rollback failed: {cleanup}")
                                        }
                                    };
                                    fail(CreateStep::SandboxPrep, error);
                                    return;
                                }
                            }
                        }
                        step(
                            CreateStep::FinalizeName,
                            StepState::Done,
                            Some(branch.clone()),
                        );
                    }
                    Err(why) => {
                        // Keep the generated name rather than failing a finished
                        // checkout; the overlay shows what happened.
                        step(
                            CreateStep::FinalizeName,
                            StepState::Done,
                            Some(format!("rename failed — kept {branch} ({why})")),
                        );
                    }
                }
            }
        }
        NameChoice::Exact => {
            step(CreateStep::FinalizeName, StepState::Skipped, None);
        }
    }

    // The worktree now exists at its FINAL name/path (past any rename/move):
    // open its tab so the loading splash renders in the tab's center while the
    // worker finishes (sandbox ensure, register, launch-spec compose)
    // off-thread. A later failure removes this speculative tab (see the loop's
    // `Failed` handler); on success the pane attaches over the splash.
    // The registry connection is opened ONCE here and reused for the slug and
    // the row: the tab key is DB-assigned identity, so it must come from the
    // same handle that registers the worktree.
    let path_s = path.to_string_lossy().into_owned();
    let db = match open_db() {
        Ok(db) => db,
        Err(e) => {
            let error = match crate::worktree_lifecycle::rollback_remove(cfg, root, &path, &branch)
            {
                Ok(()) => format!("db: {e}"),
                Err(cleanup) => format!("db: {e}; rollback failed: {cleanup}"),
            };
            fail(CreateStep::Register, error);
            return;
        }
    };
    let slug = match repo::repo_slug_with_checked(&db, root) {
        Ok(slug) => slug,
        Err(e) => {
            let error = match crate::worktree_lifecycle::rollback_remove(cfg, root, &path, &branch)
            {
                Ok(()) => format!("workspace identity unavailable: {e}"),
                Err(cleanup) => {
                    format!("workspace identity unavailable: {e}; rollback failed: {cleanup}")
                }
            };
            fail(CreateStep::Register, error);
            return;
        }
    };
    let tab = repo::branch_tab(&slug, &branch);
    send(CreateEvent::TabOpened {
        generation,
        tab: tab.clone(),
        path: path_s.clone(),
        env: choices.env.clone(),
    });

    // Register the worktree the instant its git dir exists — BEFORE the env
    // bring-up — so a RECOVERABLE provider failure (failover ask/halt) leaves a
    // real, persisted worktree the user can retry / run-on-host, instead of the
    // create path silently deleting it. `location` is filled in on success (the
    // `COALESCE` upsert keeps the None here from clobbering it). A hard DB write
    // failure is still fatal — there's nothing usable to keep.
    if let Err(e) = register_worktree_row(&db, cfg, root, &tab, &branch, &path_s, &choices, None) {
        let error = match crate::worktree_lifecycle::rollback_remove(cfg, root, &path, &branch) {
            Ok(()) => e.to_string(),
            Err(cleanup) => format!("{e}; rollback failed: {cleanup}"),
        };
        fail(CreateStep::Register, error);
        return;
    }

    // Reuse the speculative prep only when it matches the submitted (env,
    // backend); otherwise (no prep, or the user changed host/sandbox after the
    // last PrepChosen) prepare now with the submitted choice.
    let reuse = prepped
        .as_ref()
        .map(|(e, b, profile, _)| {
            *e == choices.env && *b == choices.sandbox && *profile == choices.profile
        })
        .unwrap_or(false);
    let (_env_used, _backend_label, sandbox) = if reuse {
        {
            let (env, backend, _profile, outcome) = prepped.expect("reuse implies prepped is Some");
            (env, backend, outcome)
        }
    } else {
        step(CreateStep::SandboxPrep, StepState::Running, None);
        match prep(&choices.env, &choices.sandbox, choices.profile, &path) {
            Ok(outcome) => {
                step(
                    CreateStep::SandboxPrep,
                    StepState::Done,
                    Some(sandbox_detail(&outcome)),
                );
                (choices.env.clone(), choices.sandbox.clone(), outcome)
            }
            Err(e) => {
                // A recoverable bring-up failure (failover ask/halt) surfaces a
                // typed `SandboxHalt` in the error chain: KEEP the (registered)
                // worktree and hand off to the launch-side ask/halt modal instead
                // of deleting the user's worktree. Any other error is fatal.
                if let Some(halt) = crate::handlers::provision::sandbox_halt_in(&e).cloned() {
                    halted(halt);
                    return;
                }
                let primary = crate::sandbox_failure::failure_detail(&e);
                let cleanup = crate::worktree_lifecycle::rollback_remove(cfg, root, &path, &branch);
                if let Ok(db) = open_db() {
                    let _ = db.del_worktree(&path_s); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
                }
                let error = match cleanup {
                    Ok(()) => primary,
                    Err(cleanup) => format!("{primary}; rollback failed: {cleanup}"),
                };
                fail(CreateStep::SandboxPrep, error);
                return;
            }
        }
    };

    // --- register: bring-up succeeded, so re-assert the row now carrying the
    // provider `location` (if any) — the chrome's git/fs reads route into the
    // sandbox via `GitLoc::Provider`. The row + env/sandbox/agent pins were
    // already written before prep; this upsert just fills in `location`.
    step(CreateStep::Register, StepState::Running, None);
    if let Err(e) = register_worktree_row(
        &db,
        cfg,
        root,
        &tab,
        &branch,
        &path_s,
        &choices,
        sandbox.location.as_deref(),
    ) {
        let error = rollback_registered_creation(
            cfg,
            root,
            &path,
            &branch,
            &path_s,
            &db,
            e.to_string(),
        );
        fail(CreateStep::Register, error);
        return;
    }
    step(CreateStep::Register, StepState::Done, None);

    // Lifecycle post-create owns the legacy sandbox.prepare alias too. It runs
    // after the existing built-in provisioning and before the first pane is
    // allowed to consume this worker's Done event.
    let lifecycle_db = open_db().ok();
    if let Err(report) = crate::worktree_lifecycle::schedule_post_create(
        cfg,
        root,
        &path,
        &branch,
        &slug,
        lifecycle_db.as_ref(),
        None,
    ) {
        let primary = format!("post_create: {}", report.message());
        let error = match crate::worktree_lifecycle::rollback_remove(cfg, root, &path, &branch) {
            Ok(()) => primary,
            Err(cleanup) => format!("{primary}; rollback failed: {cleanup}"),
        };
        if let Ok(db) = open_db() {
            let _ = db.del_worktree(&path_s);
        }
        fail(CreateStep::Register, error);
        return;
    }

    // --- compose the launch spec (pure); the loop does the openpty+exec.
    let loc = GitLoc::from_db(&path_s, None);
    let spec = match crate::agent::compose_spec(
        cfg,
        &path_s,
        Some(&branch),
        &choices.agent,
        &loc,
        &sandbox,
        crate::agent::LaunchExtras::default(),
    ) {
        Ok(spec) => spec,
        Err(error) => {
            let error = rollback_registered_creation(
                cfg,
                root,
                &path,
                &branch,
                &path_s,
                &db,
                format!("sandbox launch refused: {error}"),
            );
            fail(CreateStep::Register, error);
            return;
        }
    };
    tracing::info!(
        target: "thegn::worktree_create",
        since_ms = started.elapsed().as_millis() as u64,
        branch = %branch,
        "ready"
    );
    let git_identity = open_db().ok().and_then(|db| {
        crate::drawer_state::capture_registered_identity(&db, cfg, &tab, root, &path)
    });
    send(CreateEvent::Done {
        generation,
        payload: Box::new(CreatedWorktree {
            tab,
            branch,
            path: path_s,
            git_identity,
            agent: choices.agent,
            spec,
            env: choices.env,
            dispatch_id: None,
        }),
    });
}

fn rename_with_collision_retry(
    root: &Path,
    path: &Path,
    old_branch: &str,
    requested_branch: &str,
    cfg: &thegn_core::config::Config,
) -> Result<(PathBuf, String), String> {
    let mut candidate = requested_branch.to_owned();
    for _ in 0..8 {
        match worktree::rename(root, path, old_branch, &candidate, cfg) {
            Ok(new_path) => return Ok((new_path, candidate)),
            Err(error) => {
                let Ok(taken) = worktree::BranchSet::load_checked(root) else {
                    return Err(error);
                };
                let available = worktree::dedupe(requested_branch, &taken);
                if available == candidate {
                    return Err(error);
                }
                candidate = available;
            }
        }
    }
    Err(format!(
        "could not reserve a collision-free branch name after retries for {requested_branch}"
    ))
}

fn hook_workspace_slug(root: &Path, db_path: Option<&Path>) -> String {
    match db_path {
        Some(db_path) => repo::repo_slug_at(root, db_path),
        None => repo::repo_slug(root),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::config::WorktreeMode;
    use thegn_core::store::RepoTrustStore;

    #[test]
    fn new_uses_a_pure_slug_guess_without_creating_state_database() {
        let state = crate::testenv::IsolatedState::new();
        let root = tempfile::tempdir().unwrap();
        let cfg = Config::default();

        let w = NewWorktreeWizard::new(root.path().to_path_buf(), &cfg);

        assert_eq!(w.repo_slug, repo::repo_slug_guess(root.path()));
        assert!(
            !thegn_core::util::xdg_state_home()
                .join("thegn/thegn.db")
                .exists(),
            "opening the wizard must not create the state database"
        );
        assert!(thegn_core::util::xdg_state_home().starts_with(state.root()));
    }

    fn key(w: &mut NewWorktreeWizard, k: KeyCode) -> WizardOutcome {
        w.handle_key(&k, Modifiers::NONE)
    }

    fn test_cfg() -> Config {
        let mut cfg = Config::default();
        cfg.sandbox.backend = thegn_core::config::SandboxBackend::None;
        // The wizard fixtures create worktrees on the host; the built-in `sealed`
        // default may refuse that, and the profile row's "override only
        // when it differs from the global profile" contract needs a non-sealed base.
        cfg.sandbox.profile = thegn_core::config::SandboxProfile::Hardened;
        cfg.worktree_mode = WorktreeMode::InRepo;
        cfg
    }

    #[test]
    fn hook_workspace_slug_uses_worker_database_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("same-name");
        std::fs::create_dir_all(&root).unwrap();
        let db_path = dir.path().join("isolated/thegn.db");
        let db = Db::open_at(&db_path).unwrap();
        db.slug_for_repo("/another/same-name", "same-name").unwrap();

        assert_eq!(hook_workspace_slug(&root, Some(&db_path)), "same-name-2");
        assert_eq!(
            db.slug_for_repo(&root.to_string_lossy(), "same-name")
                .unwrap(),
            "same-name-2"
        );
    }

    #[test]
    fn hook_workspace_slug_without_worker_path_uses_isolated_default() {
        let state = crate::testenv::IsolatedState::new();
        let root = state.root().join("same-name");
        std::fs::create_dir_all(&root).unwrap();
        let db = Db::open().unwrap();
        db.slug_for_repo("/another/same-name", "same-name").unwrap();

        assert_eq!(hook_workspace_slug(&root, None), "same-name-2");
    }

    #[test]
    fn ambient_env_prefers_db_workspace_layer() {
        let mut cfg = test_cfg();
        cfg.sandbox.default_env = "cfgdefault".into();
        // A path with no repo `.thegn.*` overlay, so the config chain ends at
        // the global default.
        let root = std::env::temp_dir().join("tg-wiz-ambient-none");
        assert_eq!(ambient_env_name(None, &cfg, &root), "cfgdefault");
        // The DB workspace env shadows the config default (the pin decision
        // must compare against what `effective_env` will actually resolve).
        let db = Db::open_memory().unwrap();
        db.put_workspace(&root.to_string_lossy(), "t", "git")
            .unwrap();
        db.set_workspace_env(&root.to_string_lossy(), "sprites")
            .unwrap();
        assert_eq!(ambient_env_name(Some(&db), &cfg, &root), "sprites");
        // A cleared workspace env falls back through the config chain.
        db.set_workspace_env(&root.to_string_lossy(), "").unwrap();
        assert_eq!(ambient_env_name(Some(&db), &cfg, &root), "cfgdefault");
    }

    #[test]
    fn ambient_env_from_model_prefers_the_workspace_env() {
        let mut cfg = test_cfg();
        cfg.sandbox.default_env = "cfgdefault".into();
        let root = std::env::temp_dir().join("tg-wiz-ambient-model");
        let envs = std::collections::BTreeMap::from([(
            root.to_string_lossy().into_owned(),
            "sprites".into(),
        )]);

        assert_eq!(ambient_env_name_from(&envs, &cfg, &root), "sprites");
        assert_eq!(
            ambient_env_name_from(&std::collections::BTreeMap::new(), &cfg, &root),
            "cfgdefault"
        );
    }

    #[test]
    fn workspace_envs_reads_each_repo_once_and_skips_empty() {
        let db = Db::open_memory().unwrap();
        let configured = "/workspace/configured";
        let cleared = "/workspace/cleared";
        db.put_workspace(configured, "t", "git").unwrap();
        db.set_workspace_env(configured, "sprites").unwrap();
        db.put_workspace(cleared, "t", "git").unwrap();
        db.set_workspace_env(cleared, "").unwrap();

        let envs = workspace_envs(&db, [configured, configured, cleared, cleared, ""]);

        assert_eq!(envs.len(), 1);
        assert_eq!(envs.get(configured).map(String::as_str), Some("sprites"));
        assert!(!envs.contains_key(cleared));
    }

    // test code: fixture setup, never on the event loop.
    #[expect(clippy::disallowed_methods)]
    fn temp_repo(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tg-wiz-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
        std::fs::create_dir_all(&dir).unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.email", "t@t.t"],
            &["config", "user.name", "t"],
            // Hermetic against the developer's global signing setup (a
            // global `commit.gpgsign = true` would require a live gpg agent).
            &["config", "commit.gpgsign", "false"],
            &["commit", "--allow-empty", "-q", "-m", "init"],
        ] {
            assert!(test_git_cmd(&dir).args(args).status().unwrap().success());
        }
        dir
    }

    #[test]
    fn rename_collision_retries_with_a_suffixed_branch_on_the_real_worktree() {
        let repo = temp_repo("rename-collision");
        let cfg = test_cfg();
        let old_path = repo.join(".worktrees/old");
        let occupied_path = repo.join(".worktrees/topic");
        worktree::add_checked(&repo, "old", "main", &old_path, &cfg)
            .expect("create the worktree to rename");
        worktree::add_checked(&repo, "topic", "main", &occupied_path, &cfg)
            .expect("occupy the requested branch name");

        let (new_path, branch) =
            rename_with_collision_retry(&repo, &old_path, "old", "topic", &cfg)
                .expect("retry the collision with a suffix");

        assert_eq!(branch, "topic-1");
        assert!(new_path.is_dir());
        assert_eq!(test_git_out(&new_path, &["branch", "--show-current"]), "topic-1");
    }

    fn test_git_cmd(dir: &Path) -> std::process::Command {
        let mut command = util::git_cmd(dir);
        command
            .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0");
        command
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "hermetic test git: blocking output is fine in a unit test"
    )]
    fn test_git_out(dir: &Path, args: &[&str]) -> String {
        let output = test_git_cmd(dir).args(args).output().unwrap();
        assert!(output.status.success(), "git {:?} failed", args);
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// Run the worker synchronously with the wizard decisions pre-queued
    /// (the worker drains the command channel in order), collecting events.
    fn drive_worker(
        repo: &Path,
        candidate: &str,
        cmds: Vec<WizardCmd>,
        db_path: &Path,
    ) -> Vec<CreateEvent> {
        drive_worker_cfg(test_cfg(), repo, candidate, cmds, db_path)
    }

    /// Like [`drive_worker`] but with a caller-supplied config (e.g. to set a
    /// non-local `[sandbox] default_env` ambient).
    fn drive_worker_cfg(
        cfg: Config,
        repo: &Path,
        candidate: &str,
        cmds: Vec<WizardCmd>,
        db_path: &Path,
    ) -> Vec<CreateEvent> {
        drive_worker_with_name(cfg, repo, candidate, false, None, cmds, db_path)
    }

    fn drive_worker_with_name(
        cfg: Config,
        repo: &Path,
        candidate: &str,
        exact_branch: bool,
        base_override: Option<String>,
        cmds: Vec<WizardCmd>,
        db_path: &Path,
    ) -> Vec<CreateEvent> {
        let _state = crate::testenv::IsolatedState::new();
        drive_worker_in_state(
            &_state,
            cfg,
            repo,
            candidate,
            (exact_branch, base_override),
            cmds,
            db_path,
        )
    }

    fn drive_worker_in_state(
        _state: &crate::testenv::IsolatedState,
        cfg: Config,
        repo: &Path,
        candidate: &str,
        branch: (bool, Option<String>),
        cmds: Vec<WizardCmd>,
        db_path: &Path,
    ) -> Vec<CreateEvent> {
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        for c in cmds {
            cmd_tx.send(c).unwrap();
        }
        drop(cmd_tx);
        let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel();
        run_worker(
            WorkerCtx {
                cfg,
                repo_root: repo.to_path_buf(),
                candidate: candidate.into(),
                exact_branch: branch.0,
                generation: 7,
                db_path: Some(db_path.to_path_buf()),
                base_override: branch.1,
            },
            cmd_rx,
            ev_tx,
            || {},
        );
        let mut out = Vec::new();
        while let Ok(ev) = ev_rx.try_recv() {
            out.push(ev);
        }
        out
    }

    fn drive_worker_context(ctx: WorkerCtx, cmds: Vec<WizardCmd>) -> Vec<CreateEvent> {
        let _state = crate::testenv::IsolatedState::new();
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        for cmd in cmds {
            cmd_tx.send(cmd).unwrap();
        }
        drop(cmd_tx);
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
        run_worker(ctx, cmd_rx, event_tx, || {});
        let mut events = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            events.push(event);
        }
        events
    }

    fn done_payload(events: &[CreateEvent]) -> Option<&CreatedWorktree> {
        events.iter().find_map(|e| match e {
            CreateEvent::Done { payload, .. } => Some(payload.as_ref()),
            _ => None,
        })
    }

    /// `done_payload` or a panic that NAMES the failure. A bare
    /// `.expect("Done event")` hid which step refused and why, which cost a
    /// full build cycle per diagnosis.
    fn expect_done(events: &[CreateEvent]) -> &CreatedWorktree {
        if let Some(payload) = done_payload(events) {
            return payload;
        }
        let failures: Vec<String> = events
            .iter()
            .filter_map(|e| match e {
                CreateEvent::Failed { error, .. } => Some(format!("Failed: {error}")),
                CreateEvent::Step {
                    step,
                    state: StepState::Failed(why),
                    ..
                } => Some(format!("{step:?} failed: {why}")),
                _ => None,
            })
            .collect();
        panic!("no Done event; failures: {failures:?}");
    }

    #[test]
    fn wizard_walkthrough_generated_name() {
        let cfg = test_cfg();
        let root = tempfile::tempdir().unwrap();
        let mut w = NewWorktreeWizard::new_isolated_for_test(root.path().to_path_buf(), &cfg);
        assert!(w.candidate().starts_with(&cfg.branch_prefix));
        assert!(w.candidate().len() > cfg.branch_prefix.len());

        // Opens focused on the program list, so Enter creates straight away
        // (the accept-defaults fast path).
        let submit = key(&mut w, KeyCode::Enter);
        let WizardOutcome::Submit(choices) = submit else {
            panic!("expected Submit, got {submit:?}");
        };
        assert_eq!(choices.name, NameChoice::Generated);
        assert!(!choices.env.is_empty());
        assert!(!choices.sandbox.is_empty());
        assert_eq!(choices.profile, None);
        assert!(!choices.agent.is_empty());
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "Git fixture commands are confined to a temporary repository"
    )]
    fn exact_branch_creation_tracks_the_requested_remote_branch() {
        let env = crate::testenv::EnvVarGuard::set(&[
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_TERMINAL_PROMPT", "0"),
        ]);
        let repo = temp_repo("exact-branch");
        let remote = tempfile::tempdir().unwrap();
        assert!(
            test_git_cmd(remote.path())
                .args(["init", "--bare", "-q"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            test_git_cmd(&repo)
                .args(["remote", "add", "origin"])
                .arg(format!("file://{}", remote.path().display()))
                .status()
                .unwrap()
                .success()
        );
        let head = test_git_out(&repo, &["rev-parse", "HEAD"]);
        assert!(
            test_git_cmd(&repo)
                .args(["push", "-q", "origin", "HEAD:refs/heads/feature/login"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            test_git_cmd(&repo)
                .args(["update-ref", "refs/remotes/origin/feature/login", &head])
                .status()
                .unwrap()
                .success()
        );
        let state = tempfile::tempdir().unwrap();
        // drive_worker_with_name takes the same process-wide env lock, so release
        // ours first or the nested guard deadlocks.
        drop(env);
        let events = drive_worker_with_name(
            test_cfg(),
            &repo,
            "feature/login",
            true,
            Some("origin/feature/login".into()),
            vec![WizardCmd::Submit(WizardChoices {
                name: NameChoice::Exact,
                env: "default".into(),
                sandbox: "host".into(),
                agent: "shell".into(),
                profile: None,
            })],
            &state.path().join("state.sqlite"),
        );
        let created = expect_done(&events);
        assert_eq!(created.branch, "feature/login");
        assert_eq!(
            test_git_out(
                Path::new(&created.path),
                &["config", "branch.feature/login.remote"],
            ),
            "origin"
        );
        assert_eq!(
            test_git_out(
                Path::new(&created.path),
                &["config", "branch.feature/login.merge"],
            ),
            "refs/heads/feature/login"
        );
    }

    #[test]
    fn enter_advances_on_edit_fields_and_creates_only_on_program() {
        let cfg = test_cfg();
        let root = tempfile::tempdir().unwrap();
        let mut w = NewWorktreeWizard::new_isolated_for_test(root.path().to_path_buf(), &cfg);

        // Walk up to the Name field (Program → Isolation → Sandbox → Host → Name).
        key(&mut w, KeyCode::UpArrow);
        key(&mut w, KeyCode::UpArrow);
        key(&mut w, KeyCode::UpArrow);
        key(&mut w, KeyCode::UpArrow);
        assert_eq!(w.focus, Field::Name);

        // Enter on Name advances to Host — it does not create.
        assert_eq!(key(&mut w, KeyCode::Enter), WizardOutcome::Pending);
        assert_eq!(w.focus, Field::Host);

        // Enter on Host advances to Sandbox (local default keeps it in the ring).
        assert_eq!(key(&mut w, KeyCode::Enter), WizardOutcome::Pending);
        assert_eq!(w.focus, Field::Sandbox);

        // Enter on Sandbox advances through Isolation to Program.
        assert_eq!(key(&mut w, KeyCode::Enter), WizardOutcome::Pending);
        assert_eq!(w.focus, Field::Isolation);
        assert_eq!(key(&mut w, KeyCode::Enter), WizardOutcome::Pending);
        assert_eq!(w.focus, Field::Program);

        // Enter on the Program list is the only Enter that creates.
        assert!(matches!(
            key(&mut w, KeyCode::Enter),
            WizardOutcome::Submit(_)
        ));
    }

    #[test]
    fn typing_on_program_list_reaches_the_branch_name() {
        let root = tempfile::tempdir().unwrap();
        let mut w =
            NewWorktreeWizard::new_isolated_for_test(root.path().to_path_buf(), &test_cfg());
        assert_eq!(w.focus, Field::Program);
        key(&mut w, KeyCode::Char('f'));
        key(&mut w, KeyCode::Char('x'));
        assert_eq!(w.focus, Field::Name);
        assert!(w.candidate().ends_with("fx"));
        assert!(w.name_edited);
    }

    #[test]
    fn typing_marks_edited_and_blocks_suggestion() {
        let cfg = test_cfg();
        let root = tempfile::tempdir().unwrap();
        let mut w = NewWorktreeWizard::new_isolated_for_test(root.path().to_path_buf(), &cfg);
        // Focus starts on Program; walk up to the Name field (Isolation, Sandbox, Host,
        // Name — a local default host keeps the Sandbox row in the ring).
        key(&mut w, KeyCode::UpArrow);
        key(&mut w, KeyCode::UpArrow);
        key(&mut w, KeyCode::UpArrow);
        key(&mut w, KeyCode::UpArrow);

        // j/k/h/l type literally into the branch name (no longer navigation).
        key(&mut w, KeyCode::Char('j'));
        key(&mut w, KeyCode::Char('x'));
        assert!(w.candidate().ends_with("jx"), "j typed into the name");
        let typed = w.candidate();
        w.apply_name_suggestion("tg/other-name");
        assert_eq!(w.candidate(), typed, "typed name never clobbered");

        // Enter on the Name field advances rather than creating; walk down to
        // the Program list, where Enter submits the typed (Human) name.
        key(&mut w, KeyCode::DownArrow);
        key(&mut w, KeyCode::DownArrow);
        key(&mut w, KeyCode::DownArrow);
        key(&mut w, KeyCode::DownArrow);
        assert_eq!(w.focus, Field::Program);
        let WizardOutcome::Submit(choices) = key(&mut w, KeyCode::Enter) else {
            panic!("expected Submit");
        };
        assert!(matches!(choices.name, NameChoice::Human(_)));
    }

    #[test]
    fn pristine_field_adopts_suggestion() {
        let cfg = test_cfg();
        let root = tempfile::tempdir().unwrap();
        let mut w = NewWorktreeWizard::new_isolated_for_test(root.path().to_path_buf(), &cfg);
        w.apply_name_suggestion("tg/calm-otter-3");
        assert_eq!(w.candidate(), "tg/calm-otter-3");
    }

    #[test]
    fn empty_name_refuses_to_advance() {
        let cfg = test_cfg();
        let root = tempfile::tempdir().unwrap();
        let mut w = NewWorktreeWizard::new_isolated_for_test(root.path().to_path_buf(), &cfg);
        // Walk up to the Name field (Program → Isolation → Sandbox → Host → Name).
        key(&mut w, KeyCode::UpArrow);
        key(&mut w, KeyCode::UpArrow);
        key(&mut w, KeyCode::UpArrow);
        key(&mut w, KeyCode::UpArrow);

        for _ in 0..64 {
            key(&mut w, KeyCode::Backspace);
        }
        // Walk down to the Program list; an empty branch name still refuses to
        // create there (submit() guards it). Esc still cancels.
        key(&mut w, KeyCode::DownArrow);
        key(&mut w, KeyCode::DownArrow);
        key(&mut w, KeyCode::DownArrow);
        key(&mut w, KeyCode::DownArrow);
        assert_eq!(w.focus, Field::Program);
        assert_eq!(key(&mut w, KeyCode::Enter), WizardOutcome::Pending);
        assert_eq!(key(&mut w, KeyCode::Escape), WizardOutcome::Cancel);
    }

    #[test]
    fn name_without_letters_or_digits_refuses_to_submit() {
        let cfg = test_cfg();
        let root = tempfile::tempdir().unwrap();
        let mut w = NewWorktreeWizard::new_isolated_for_test(root.path().to_path_buf(), &cfg);
        for _ in 0..4 {
            key(&mut w, KeyCode::UpArrow);
        }
        assert_eq!(w.focus, Field::Name);
        for _ in 0..64 {
            key(&mut w, KeyCode::Backspace);
        }
        for c in "!! -".chars() {
            key(&mut w, KeyCode::Char(c));
        }
        for _ in 0..4 {
            key(&mut w, KeyCode::DownArrow);
        }
        assert_eq!(w.focus, Field::Program);
        // "!! -" slugifies to nothing: submitting would target the bare prefix.
        assert_eq!(key(&mut w, KeyCode::Enter), WizardOutcome::Pending);
        assert_eq!(
            w.name_error.as_deref(),
            Some("branch name needs at least one ASCII letter or digit")
        );
        let mut surface = Surface::new(80, 24);
        w.render(
            &mut surface,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 24,
            },
        );
        let frame = surface
            .screen_cells()
            .iter()
            .map(|row| row.iter().map(|cell| cell.str()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(frame.contains("at least one ASCII letter or digit"));

        for _ in 0..4 {
            key(&mut w, KeyCode::UpArrow);
        }
        for _ in 0..64 {
            key(&mut w, KeyCode::Backspace);
        }
        for c in "login".chars() {
            key(&mut w, KeyCode::Char(c));
        }
        for _ in 0..4 {
            key(&mut w, KeyCode::DownArrow);
        }
        assert!(matches!(
            key(&mut w, KeyCode::Enter),
            WizardOutcome::Submit(WizardChoices {
                name: NameChoice::Human(ref name),
                ..
            }) if name == "login"
        ));
        assert!(w.name_error.is_none());
    }

    #[test]
    fn paste_drops_control_characters() {
        let cfg = test_cfg();
        let root = tempfile::tempdir().unwrap();
        let mut w = NewWorktreeWizard::new_isolated_for_test(root.path().to_path_buf(), &cfg);
        for _ in 0..4 {
            key(&mut w, KeyCode::UpArrow);
        }
        for _ in 0..64 {
            key(&mut w, KeyCode::Backspace);
        }
        w.handle_paste("fix\t\u{1b}[31mbug\u{7}\r\n");
        assert_eq!(w.tail, "fix[31mbug");
    }

    #[test]
    fn template_prefix_reaches_the_worker_for_a_typed_name() {
        let mut cfg = test_cfg();
        cfg.branch_prefix = "tg/".into();
        assert_ne!(cfg.branch_prefix, "feat/");
        let repo = temp_repo("template-prefix");
        let mut w = NewWorktreeWizard::new_isolated_for_test(repo.clone(), &cfg);
        w.apply_template(&thegn_core::config::WorktreeTemplate {
            branch_prefix: Some("feat/".into()),
            ..Default::default()
        });
        w.focus = Field::Name;
        for _ in 0..64 {
            key(&mut w, KeyCode::Backspace);
        }
        w.handle_paste("login");
        assert_eq!(w.candidate(), "feat/login", "what the form shows");
        w.focus = Field::Program;
        let WizardOutcome::Submit(mut choices) = key(&mut w, KeyCode::Enter) else {
            panic!("expected Submit");
        };
        assert_eq!(choices.name, NameChoice::Human("login".into()));
        choices.env = "default".into();
        choices.sandbox = "host".into();
        choices.agent = "shell".into();

        let db = repo.join("state/thegn.db");
        let mut ctx = w.worker_context(&cfg, 7, None);
        assert!(ctx.candidate.starts_with("feat/"));
        ctx.db_path = Some(db);

        let mut session = crate::session::Session::default();
        let mut model = crate::chrome::FrameModel::default();
        let mut sidebar = crate::run::SidebarState::default();
        let mut loading = crate::loading::track::LoadingTracker::default();
        let mut creating_tabs = std::collections::HashSet::new();
        let mut inflight = crate::handlers::creating::InFlight::default();
        inflight.wizard_gen = Some(7);
        inflight
            .progress
            .insert(7, CreationProgress::new(ctx.candidate.clone()));
        let (command_tx, command_rx) = std::sync::mpsc::channel();
        let mut wizard_ui = Some(w);
        let mut command_sender = Some(command_tx);
        assert!(crate::handlers::creating::on_submit(
            &mut session,
            &mut model,
            &mut sidebar,
            &mut loading,
            &mut creating_tabs,
            &mut inflight,
            &mut wizard_ui,
            &mut command_sender,
            choices,
            &cfg,
        ));
        assert_eq!(session.worktrees.len(), 1);
        assert!(session.worktrees[0].name.ends_with("/feat/login"));
        let WizardCmd::Submit(choices) = command_rx.recv().unwrap() else {
            panic!("on_submit must send the Submit choice to the worker");
        };
        let events = drive_worker_context(ctx, vec![WizardCmd::Submit(choices)]);
        let p = expect_done(&events);
        assert_eq!(p.branch, "feat/login");
        let _ = std::fs::remove_dir_all(&repo); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn esc_cancels_from_any_field_and_ctrl_c_cancels_anywhere() {
        let cfg = test_cfg();
        // Escape cancels from every field along the focus ring.
        for ups in 0..=4 {
            let root = tempfile::tempdir().unwrap();
            let mut w = NewWorktreeWizard::new_isolated_for_test(root.path().to_path_buf(), &cfg);
            for _ in 0..ups {
                key(&mut w, KeyCode::UpArrow);
            }
            assert_eq!(key(&mut w, KeyCode::Escape), WizardOutcome::Cancel);
        }

        // Ctrl+c cancels regardless of focus.
        let root = tempfile::tempdir().unwrap();
        let mut w = NewWorktreeWizard::new_isolated_for_test(root.path().to_path_buf(), &cfg);
        assert_eq!(
            w.handle_key(&KeyCode::Char('c'), Modifiers::CTRL),
            WizardOutcome::Cancel
        );
    }

    #[test]
    fn host_defaults_and_cycles() {
        let cfg = test_cfg();
        let root = tempfile::tempdir().unwrap();
        let mut w = NewWorktreeWizard::new_isolated_for_test(root.path().to_path_buf(), &cfg);
        // No named envs ⇒ the default host is the implicit "default".
        assert_eq!(w.host_key(), "default");
        assert!(w.host_is_local());
        // Focus the Host row and cycle: with only one host, → is a no-op; with
        // named envs it would return PrepChosen. Assert the local-only case.
        key(&mut w, KeyCode::UpArrow); // Program -> Isolation
        key(&mut w, KeyCode::UpArrow); // Isolation -> Sandbox
        key(&mut w, KeyCode::UpArrow); // Sandbox -> Host
        assert_eq!(key(&mut w, KeyCode::RightArrow), WizardOutcome::Pending);
    }

    #[test]
    fn local_host_env_defaults_to_its_explicit_uncontained_backend() {
        use thegn_core::config::{EnvConfig, PlacementMode, SandboxBackend, SandboxOverlay};

        let mut cfg = test_cfg();
        cfg.sandbox.default_backend = SandboxBackend::Auto;
        cfg.sandbox.default_env = "host".into();
        cfg.env.insert(
            "host".into(),
            EnvConfig {
                placement: PlacementMode::Local,
                sandbox: SandboxOverlay {
                    backend: Some(SandboxBackend::None),
                    ..Default::default()
                },
                ..Default::default()
            },
        );

        let root = tempfile::tempdir().unwrap();
        let mut w = NewWorktreeWizard::new_isolated_for_test(root.path().to_path_buf(), &cfg);
        assert_eq!(w.host_key(), "host");
        assert_eq!(w.sandbox_key(), "host");

        // Changing hosts reselects that host's own default instead of carrying
        // the previous host's isolation choice across environments.
        w.preselect_host("default");
        assert_eq!(w.sandbox_key(), "auto");
        w.preselect_host("host");
        let WizardOutcome::Submit(choices) = w.submit() else {
            panic!("expected submit");
        };
        assert_eq!(choices.env, "host");
        assert_eq!(choices.sandbox, "host");
    }

    #[test]
    fn non_local_host_skips_sandbox_in_focus_ring() {
        let mut cfg = test_cfg();
        cfg.env.insert(
            "remote".into(),
            thegn_core::config::EnvConfig {
                placement: thegn_core::config::PlacementMode::Ssh,
                ssh: thegn_core::config::EnvSshConfig {
                    host: "build-box".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        // Make the ssh env the default host so it opens selected.
        cfg.sandbox.default_env = "remote".into();

        let root = tempfile::tempdir().unwrap();
        let mut w = NewWorktreeWizard::new_isolated_for_test(root.path().to_path_buf(), &cfg);
        assert_eq!(w.host_key(), "remote");
        assert!(!w.host_is_local(), "ssh host is non-local");
        // Program → up skips Sandbox and lands on Host directly.
        key(&mut w, KeyCode::UpArrow);
        assert_eq!(w.focus, Field::Host);
        // Enter on Host advances (skipping the host-managed Sandbox) to Program
        // rather than creating.
        assert_eq!(key(&mut w, KeyCode::Enter), WizardOutcome::Pending);
        assert_eq!(w.focus, Field::Program);
        // A second Enter on the Program list submits: the non-local env is
        // carried and sandbox is the host-managed sentinel.
        let WizardOutcome::Submit(choices) = key(&mut w, KeyCode::Enter) else {
            panic!("expected Submit");
        };
        assert_eq!(choices.env, "remote");
        assert_eq!(choices.sandbox, "auto");
        assert_eq!(choices.profile, None);
    }

    #[test]
    fn sandbox_profile_wizard_row_cycles_and_records_only_an_override() {
        let cfg = test_cfg();
        let root = tempfile::tempdir().unwrap();
        let mut wizard = NewWorktreeWizard::new_isolated_for_test(root.path().to_path_buf(), &cfg);
        wizard.focus = Field::Isolation;
        assert_eq!(wizard.profile_pin(), None);
        assert!(matches!(
            key(&mut wizard, KeyCode::RightArrow),
            WizardOutcome::PrepChosen {
                profile: Some(thegn_core::config::SandboxProfile::Sealed),
                ..
            }
        ));
        assert_eq!(
            wizard.profile_pin(),
            Some(thegn_core::config::SandboxProfile::Sealed)
        );
        key(&mut wizard, KeyCode::RightArrow);
        assert_eq!(wizard.profile_pin(), None);
    }

    #[test]
    fn sandbox_profile_choice_none_when_equal_to_default() {
        let cfg = test_cfg();
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join(".thegn.toml"),
            "[sandbox]\nprofile = 'sealed'\n",
        )
        .unwrap();
        let wizard = NewWorktreeWizard::new_isolated_for_test(root.path().to_path_buf(), &cfg);
        assert_eq!(
            wizard.profile_default,
            thegn_core::config::SandboxProfile::Sealed
        );
        assert_eq!(wizard.profile_value(), wizard.profile_default);
        assert_eq!(wizard.profile_pin(), None);
    }

    #[test]
    fn sandbox_profile_wizard_row_skips_on_remote_host() {
        let mut cfg = test_cfg();
        cfg.env.insert(
            "remote".into(),
            thegn_core::config::EnvConfig {
                placement: thegn_core::config::PlacementMode::Ssh,
                ssh: thegn_core::config::EnvSshConfig {
                    host: "build-box".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let root = tempfile::tempdir().unwrap();
        let mut wizard = NewWorktreeWizard::new_isolated_for_test(root.path().to_path_buf(), &cfg);
        wizard.preselect_host("remote");
        assert!(!wizard.host_is_local());
        wizard.focus = Field::Sandbox;
        key(&mut wizard, KeyCode::DownArrow);
        assert_eq!(wizard.focus, Field::Program);
        assert_eq!(wizard.profile_pin(), None);
    }

    #[test]
    fn sandbox_profile_wizard_explanations_fit_and_keep_program_visible() {
        let cfg = test_cfg();
        for (profile_sel, cols, rows) in [(0, 80, 24), (1, 80, 24), (0, 120, 40), (1, 120, 40)] {
            let root = tempfile::tempdir().unwrap();
            let mut wizard =
                NewWorktreeWizard::new_isolated_for_test(root.path().to_path_buf(), &cfg);
            wizard.profile_sel = profile_sel;
            let mut surface = Surface::new(cols, rows);
            wizard.render(
                &mut surface,
                Rect {
                    x: 0,
                    y: 0,
                    cols,
                    rows,
                },
            );
            let frame = surface
                .screen_cells()
                .iter()
                .map(|row| row.iter().map(|cell| cell.str()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                frame.contains("program"),
                "Program remains visible at {cols}x{rows}: {frame}"
            );
            if profile_sel == 0 {
                assert!(
                    frame.contains("Hides"),
                    "standard explains what it hides: {frame}"
                );
            } else {
                assert!(
                    frame.contains("SSH/provider envs") && frame.contains("refused"),
                    "sealed refusal is explained: {frame}"
                );
            }
        }
    }

    #[test]
    fn sandbox_profile_registered_in_the_same_transaction() {
        let _state = crate::testenv::IsolatedState::new();
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("worktree");
        std::fs::create_dir(&path).unwrap();
        let path_s = path.to_string_lossy().into_owned();
        let db = thegn_core::db::Db::open().unwrap();
        let choices = WizardChoices {
            name: NameChoice::Generated,
            env: "default".into(),
            sandbox: "auto".into(),
            profile: Some(thegn_core::config::SandboxProfile::Sealed),
            agent: "shell".into(),
        };
        register_worktree_row(
            &db,
            &Config::default(),
            root.path(),
            "main",
            "topic",
            &path_s,
            &choices,
            None,
        )
        .unwrap();
        assert_eq!(
            db.worktree_sandbox_profile(&path_s).unwrap(),
            choices.profile
        );
        assert_eq!(
            db.worktree_env(&path_s).unwrap(),
            None,
            "the default environment is inherited while the profile override persists"
        );
    }

    #[test]
    fn progress_tracks_steps_and_failure() {
        let mut cp = CreationProgress::new("tg/x".into());
        assert_eq!(*cp.state(CreateStep::CreateWorktree), StepState::Pending);
        cp.apply(CreateStep::CreateWorktree, StepState::Running, None);
        cp.apply(
            CreateStep::CreateWorktree,
            StepState::Done,
            Some("d".into()),
        );
        assert_eq!(*cp.state(CreateStep::CreateWorktree), StepState::Done);
        assert!(!cp.failed);
        let failure = format!("\x1b[31m{}\x1b[0m", "build stderr ".repeat(50));
        cp.apply(CreateStep::Register, StepState::Failed(failure), None);
        assert!(cp.failed);
        let expected = crate::provision_recover::sanitize_detail(&"build stderr ".repeat(50));
        assert_eq!(
            cp.to_load_steps()[CreateStep::ALL
                .iter()
                .position(|step| *step == CreateStep::Register)
                .unwrap()]
                .detail
                .as_deref(),
            Some(expected.as_str())
        );
        assert!(expected.chars().count() <= 201);
    }

    #[test]
    fn progress_clears_stale_detail_when_state_changes_without_detail() {
        let mut cp = CreationProgress::new("tg/x".into());
        cp.apply(
            CreateStep::SandboxPrep,
            StepState::Done,
            Some("podman".into()),
        );
        cp.apply(CreateStep::SandboxPrep, StepState::Running, None);

        let step = CreateStep::ALL
            .iter()
            .position(|step| *step == CreateStep::SandboxPrep)
            .unwrap();
        assert_eq!(cp.to_load_steps()[step].detail, None);
        cp.apply(CreateStep::SandboxPrep, StepState::Failed("unavailable".into()), None);
        assert_eq!(
            cp.to_load_steps()[step].detail.as_deref(),
            Some("unavailable")
        );
    }

    #[test]
    fn worker_rolls_back_worktree_and_registry_when_launch_spec_is_refused() {
        let repo = temp_repo("compose-refused");
        let db_path = repo.join("state/thegn.db");
        let mut cfg = test_cfg();
        Config::apply_toml_overlay(
            &mut cfg,
            "[[agents]]\nname = 'held'\ncommand = 'pi'\nharness = 'pi'\npermissions = ['Read']\n",
        )
        .unwrap();
        let events = drive_worker_cfg(
            cfg,
            &repo,
            "tg/compose-refused",
            vec![
                WizardCmd::PrepChosen {
                    env: "default".into(),
                    sandbox: "host".into(),
                    profile: None,
                },
                WizardCmd::Submit(WizardChoices {
                    name: NameChoice::Generated,
                    env: "default".into(),
                    sandbox: "host".into(),
                    profile: None,
                    agent: "held".into(),
                }),
            ],
            &db_path,
        );

        assert!(events.iter().any(|event| matches!(
            event,
            CreateEvent::Failed {
                step: CreateStep::Register,
                error,
                ..
            } if error.contains("sandbox launch refused")
        )));
        let opened_path = events
            .iter()
            .find_map(|event| match event {
                CreateEvent::TabOpened { path, .. } => Some(PathBuf::from(path)),
                _ => None,
            })
            .expect("worker opens the final checkout path before launch composition");
        assert!(!opened_path.exists());
        assert!(!worktree::BranchSet::load(&repo).taken("tg/compose-refused"));
        let db = Db::open_at(&db_path).unwrap();
        assert!(db.worktrees().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&repo); // best-effort: cleanup
    }

    #[test]
    fn worker_second_registration_failure_rolls_back_checkout_branch_and_registry_row() {
        let state = crate::testenv::IsolatedState::new();
        let repo = temp_repo("register-second-failure");
        let db_path = repo.join("state/thegn.db");
        let db = Db::open_at(&db_path).unwrap();
        db.conn_for_test()
            .execute_batch(
                "CREATE TRIGGER fail_location_upsert BEFORE UPDATE OF location ON worktrees
                 BEGIN SELECT RAISE(ABORT, 'injected location upsert failure'); END;",
            )
            .unwrap();
        drop(db);

        let events = drive_worker_in_state(
            &state,
            test_cfg(),
            &repo,
            "tg/register-second-failure",
            (false, None),
            vec![
                WizardCmd::PrepChosen {
                    env: "default".into(),
                    sandbox: "host".into(),
                    profile: None,
                },
                WizardCmd::Submit(WizardChoices {
                    name: NameChoice::Generated,
                    env: "default".into(),
                    sandbox: "host".into(),
                    profile: None,
                    agent: "shell".into(),
                }),
            ],
            &db_path,
        );

        assert!(events.iter().any(|event| matches!(
            event,
            CreateEvent::Failed {
                step: CreateStep::Register,
                error,
                ..
            } if error.contains("injected location upsert failure")
        )));
        let opened_path = events
            .iter()
            .find_map(|event| match event {
                CreateEvent::TabOpened { path, .. } => Some(PathBuf::from(path)),
                _ => None,
            })
            .expect("worker opens the final checkout path before registration");
        assert!(!opened_path.exists());
        assert!(!worktree::BranchSet::load(&repo).taken("tg/register-second-failure"));
        let db = Db::open_at(&db_path).unwrap();
        assert!(db.worktrees().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&repo); // best-effort: cleanup
    }

    #[test]
    fn refused_registered_creation_rollback_preserves_registry_row() {
        let _state = crate::testenv::IsolatedState::new();
        let repo = temp_repo("register-refused-rollback");
        let path = repo.join(".worktrees/tg-register-refused-rollback");
        let path_s = path.to_string_lossy().into_owned();
        let branch = "tg/register-refused-rollback";
        let cfg = test_cfg();
        worktree::add_checked_with_state(&repo, branch, "main", &path, &cfg).unwrap();
        let db_path = repo.join("state/thegn.db");
        let db = Db::open_at(&db_path).unwrap();
        let choices = WizardChoices {
            name: NameChoice::Generated,
            env: "selected-env".into(),
            sandbox: "podman".into(),
            profile: Some(thegn_core::config::SandboxProfile::Sealed),
            agent: "shell".into(),
        };
        register_worktree_row(
            &db,
            &cfg,
            &repo,
            "tab",
            branch,
            &path_s,
            &choices,
            None,
        )
        .unwrap();
        let _admission = crate::worktree_admission::DestroyLock::try_acquire(&[&path]).unwrap();

        let error = rollback_registered_creation(
            &cfg,
            &repo,
            &path,
            branch,
            &path_s,
            &db,
            "second registration failed".into(),
        );

        assert!(error.contains("rollback failed: a pane is opening in this worktree"));
        assert!(path.exists());
        assert!(worktree::BranchSet::load(&repo).taken(branch));
        assert_eq!(db.worktrees().unwrap().len(), 1);
        assert_eq!(db.worktree_env(&path_s).unwrap().as_deref(), Some("selected-env"));
        assert_eq!(db.worktree_sandbox(&path_s).unwrap().as_deref(), Some("podman"));
        assert_eq!(
            db.worktree_sandbox_profile(&path_s).unwrap(),
            choices.profile
        );
        assert_eq!(db.worktree_agent(&path_s).unwrap().as_deref(), Some("shell"));
        drop(_admission);
        let _ = std::fs::remove_dir_all(&repo); // best-effort: cleanup
    }

    #[test]
    fn registered_creation_rollback_removes_checkout_branch_and_db_row() {
        let _state = crate::testenv::IsolatedState::new();
        let repo = temp_repo("register-rollback");
        let path = repo.join(".worktrees/tg-register-rollback");
        let path_s = path.to_string_lossy().into_owned();
        let branch = "tg/register-rollback";
        let cfg = test_cfg();
        worktree::add_checked_with_state(&repo, branch, "main", &path, &cfg).unwrap();
        let db_path = repo.join("state/thegn.db");
        let db = Db::open_at(&db_path).unwrap();
        let choices = WizardChoices {
            name: NameChoice::Generated,
            env: "default".into(),
            sandbox: "host".into(),
            profile: None,
            agent: "shell".into(),
        };
        register_worktree_row(
            &db,
            &cfg,
            &repo,
            "tab",
            branch,
            &path_s,
            &choices,
            None,
        )
        .unwrap();

        let error = rollback_registered_creation(
            &cfg,
            &repo,
            &path,
            branch,
            &path_s,
            &db,
            "second registration failed".into(),
        );

        assert_eq!(error, "second registration failed");
        assert!(!path.exists());
        assert!(!worktree::BranchSet::load(&repo).taken(branch));
        assert!(db.worktrees().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&repo); // best-effort: cleanup
    }

    #[test]
    fn worker_reuses_speculative_prep_with_profile_override() {
        let repo = temp_repo("profile-prep-reuse");
        let db_path = repo.join("state/thegn.db");
        let profile = thegn_core::config::SandboxProfile::Hardened;
        let mut cfg = test_cfg();
        cfg.sandbox.profile = thegn_core::config::SandboxProfile::Sealed;
        let events = drive_worker_cfg(
            cfg,
            &repo,
            "tg/profile-prep-reuse",
            vec![
                WizardCmd::PrepChosen {
                    env: "default".into(),
                    sandbox: "host".into(),
                    profile: Some(profile),
                },
                WizardCmd::Submit(WizardChoices {
                    name: NameChoice::Generated,
                    env: "default".into(),
                    sandbox: "host".into(),
                    profile: Some(profile),
                    agent: "shell".into(),
                }),
            ],
            &db_path,
        );

        assert!(!expect_done(&events).spec.argv.is_empty());
        let completed_preps = events
            .iter()
            .filter(|event| matches!(
                event,
                CreateEvent::Step {
                    step: CreateStep::SandboxPrep,
                    state: StepState::Done,
                    ..
                }
            ))
            .count();
        assert_eq!(completed_preps, 1, "submitted profile reuses its prep");
        let _ = std::fs::remove_dir_all(&repo); // best-effort: cleanup
    }

    #[test]
    fn failed_wizard_stays_visible_and_cannot_submit_or_prepare() {
        let root0 = tempfile::tempdir().unwrap();
        let mut w =
            NewWorktreeWizard::new_isolated_for_test(root0.path().to_path_buf(), &test_cfg());
        w.focus = Field::Name;
        let candidate = w.candidate();
        w.set_failure("resolve base: \x1b[31mfatal: Needed a single revision\x1b[0m");
        w.handle_paste("unwanted-edit");
        for keycode in [
            KeyCode::Enter,
            KeyCode::DownArrow,
            KeyCode::RightArrow,
            KeyCode::Char('a'),
        ] {
            assert_eq!(key(&mut w, keycode), WizardOutcome::Pending);
        }
        assert_eq!(w.candidate(), candidate);
        for (cols, rows) in [(80, 24), (40, 12), (8, 4)] {
            // Repeated frames model worker/hydration/pane-output redraws. The
            // error remains owned by the wizard, independent of status text.
            for _ in 0..3 {
                let mut surface = Surface::new(cols, rows);
                w.render(
                    &mut surface,
                    Rect {
                        x: 0,
                        y: 0,
                        cols,
                        rows,
                    },
                );
                let frame = surface
                    .screen_cells()
                    .iter()
                    .map(|row| row.iter().map(|cell| cell.str()).collect::<String>())
                    .collect::<Vec<_>>()
                    .join("\n");
                if cols >= 40 {
                    assert!(frame.contains("Could not prepare worktree"));
                    assert!(frame.contains("fatal:"));
                    assert!(frame.contains("esc close"));
                    assert!(!frame.contains("enter create"));
                    assert!(!frame.contains("[31m"));
                }
            }
        }
        assert_eq!(key(&mut w, KeyCode::Escape), WizardOutcome::Cancel);
    }

    #[test]
    fn verify_base_reports_missing_repo_and_ref_without_claiming_no_commits() {
        let repo = temp_repo("verify-base");
        assert!(verify_base(&repo, "main").is_ok());
        let error = verify_base(&repo, "missing-branch").unwrap_err();
        assert!(error.contains("missing-branch"));
        assert!(error.contains("fatal:"));
        assert!(!error.contains("no commits"));
        let error = verify_base(&repo.join("missing-directory"), "main").unwrap_err();
        assert!(error.contains("missing-directory"));
        assert!(error.contains("cannot change to"));
        assert!(!error.contains("no commits"));
        // A tree exists but cannot be used as the base of a new branch.
        assert!(verify_base(&repo, "HEAD^{tree}").is_err());
        assert!(verify_base(&repo, "--help").is_err());
        std::fs::remove_dir_all(&repo).unwrap();
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "hermetic test git: blocking status is fine in a unit test"
    )]
    #[test]
    fn verify_base_unborn_probe_distinguishes_empty_and_committed_branches() {
        let empty = tempfile::tempdir().unwrap();
        assert!(
            test_git_cmd(empty.path())
                .args(["init", "-q", "-b", "main"])
                .status()
                .unwrap()
                .success()
        );
        let unborn = verify_base(empty.path(), "main").unwrap_err();
        assert!(unborn.contains("has no commit"), "{unborn}");

        let committed = temp_repo("verify-base-committed");
        let missing = verify_base(&committed, "missing-branch").unwrap_err();
        assert!(!missing.contains("has no commit"), "{missing}");
        std::fs::remove_dir_all(&committed).unwrap();
    }

    #[test]
    fn worker_refuses_an_unreadable_branch_inventory_at_resolve_base() {
        let not_a_repo = tempfile::tempdir_in("/tmp").unwrap();
        let state = tempfile::tempdir_in("/tmp").unwrap();
        let db = state.path().join("thegn.db");
        let events = drive_worker_with_name(
            test_cfg(),
            not_a_repo.path(),
            "tg/x",
            false,
            Some("main".into()),
            vec![],
            &db,
        );

        let error = events.iter().find_map(|event| match event {
            CreateEvent::Failed {
                step: CreateStep::ResolveBase,
                error,
                ..
            } => Some(error),
            _ => None,
        });
        assert!(error.is_some_and(|error| error.contains("could not list branches in")));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, CreateEvent::Preflight { .. }))
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, CreateEvent::Done { .. }))
        );
    }

    #[test]
    fn worker_creates_speculatively_and_finishes_on_submit() {
        let repo = temp_repo("happy");
        let db = repo.join("state/thegn.db");
        let events = drive_worker(
            &repo,
            "tg/test-one",
            vec![
                WizardCmd::PrepChosen {
                    env: "default".into(),
                    sandbox: "host".into(),
                    profile: None,
                },
                WizardCmd::Submit(WizardChoices {
                    name: NameChoice::Generated,
                    env: "default".into(),
                    sandbox: "host".into(),
                    agent: "shell".into(),
                    profile: None,
                }),
            ],
            &db,
        );
        let p = expect_done(&events);
        assert_eq!(p.branch, "tg/test-one");
        assert!(Path::new(&p.path).is_dir(), "worktree on disk");
        assert!(!p.spec.argv.is_empty());
        // The speculative create finished before the submit was processed:
        // CreateWorktree Done precedes any SandboxPrep event.
        let order: Vec<&CreateStep> = events
            .iter()
            .filter_map(|e| match e {
                CreateEvent::Step { step, state, .. } if !matches!(state, StepState::Running) => {
                    Some(step)
                }
                _ => None,
            })
            .collect();
        let pos = |s: CreateStep| order.iter().position(|x| **x == s).unwrap();
        assert!(pos(CreateStep::CreateWorktree) < pos(CreateStep::SandboxPrep));
        assert!(pos(CreateStep::SandboxPrep) < pos(CreateStep::Register));
        // Registered in the isolated DB with the worktree's agent + backend.
        let db = Db::open_at(&db).unwrap();
        let rows = db.worktrees().unwrap();
        let row = rows.iter().find(|w| w.worktree == p.path).expect("db row");
        assert_eq!(row.branch, "tg/test-one");
        // The implicit "default" host is stored as NULL (not a literal).
        assert_eq!(row.env_name, None);
        let _ = std::fs::remove_dir_all(&repo); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn approved_repo_post_create_waits_before_done() {
        let state = crate::testenv::IsolatedState::new();
        let repo = temp_repo("repo-post-wait");
        let marker = repo.join("post-create.done");
        std::fs::write(
            repo.join(".thegn.toml"),
            format!(
                "[hooks]\npost_create = [{{ command = \"printf done > '{}'\", wait = true }}]\n",
                marker.display()
            ),
        )
        .unwrap();
        let db_path = repo.join("state/thegn.db");
        let db = Db::open_at(&db_path).unwrap();
        let (repo_hooks, repo_prepare) = thegn_core::config::load_repo_hooks(&repo).unwrap();
        let pending = thegn_core::hooks::resolve(
            &thegn_core::hooks::HooksConfig::default(),
            None,
            Some(&repo_hooks),
            &[],
            &repo_prepare,
            &thegn_core::config_resolve::Approvals::deny_all(),
        )
        .pending;
        assert_eq!(pending.len(), 1);
        let request = &pending[0];
        let canonical = request.canonical();
        db.repo_trust_decide(
            &repo.to_string_lossy(),
            &thegn_core::repo_trust::request_id(&canonical),
            &canonical,
            "approved",
            util::now(),
        )
        .unwrap();
        drop(db);

        let events = drive_worker_in_state(
            &state,
            test_cfg(),
            &repo,
            "tg/repo-post-wait-2",
            (false, None),
            vec![
                WizardCmd::PrepChosen {
                    env: "default".into(),
                    sandbox: "host".into(),
                    profile: None,
                },
                WizardCmd::Submit(WizardChoices {
                    name: NameChoice::Generated,
                    env: "default".into(),
                    sandbox: "host".into(),
                    agent: "shell".into(),
                    profile: None,
                }),
            ],
            &db_path,
        );
        let p = expect_done(&events);
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "done");
        assert!(Path::new(&p.path).is_dir());
        assert!(
            state.state_home().join("thegn/hooks").is_dir(),
            "post-create hook log should use the worker's isolated state home"
        );
        let _ = std::fs::remove_dir_all(&repo); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn worker_persists_selected_host_env() {
        let repo = temp_repo("env");
        let db = repo.join("state/thegn.db");
        // `myenv` must be a DEFINED local env: an undefined selection is now a
        // dropped selection that halts the create (this change's whole point —
        // no silent local fallback), so a bare `myenv` never reaches Done. Define
        // it so the create succeeds and we can assert the pin is persisted.
        let mut cfg = test_cfg();
        cfg.env.insert(
            "myenv".into(),
            thegn_core::config::EnvConfig {
                placement: thegn_core::config::PlacementMode::Local,
                ..Default::default()
            },
        );
        let events = drive_worker_cfg(
            cfg,
            &repo,
            "tg/env-one",
            vec![
                WizardCmd::PrepChosen {
                    env: "myenv".into(),
                    sandbox: "host".into(),
                    profile: None,
                },
                WizardCmd::Submit(WizardChoices {
                    name: NameChoice::Generated,
                    env: "myenv".into(),
                    sandbox: "host".into(),
                    agent: "shell".into(),
                    profile: None,
                }),
            ],
            &db,
        );
        let p = expect_done(&events);
        // A non-default host is persisted verbatim on the worktree row.
        let db = Db::open_at(&db).unwrap();
        let rows = db.worktrees().unwrap();
        let row = rows.iter().find(|w| w.worktree == p.path).expect("db row");
        assert_eq!(row.env_name.as_deref(), Some("myenv"));
        let _ = std::fs::remove_dir_all(&repo); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn worker_persists_default_when_ambient_is_provider() {
        use thegn_core::config::{EnvConfig, PlacementMode};
        let repo = temp_repo("env-provider-default");
        let db = repo.join("state/thegn.db");
        // Ambient default is a provider (sprite) env; the user explicitly picks
        // the local "host default" row. That divergent "default" must be pinned
        // so later re-resolution stays local instead of falling through to the
        // sprite.
        let mut cfg = test_cfg();
        cfg.sandbox.default_env = "sprite".into();
        cfg.env.insert(
            "sprite".into(),
            EnvConfig {
                placement: PlacementMode::Provider,
                ..Default::default()
            },
        );
        let events = drive_worker_cfg(
            cfg,
            &repo,
            "tg/local-pick",
            vec![
                WizardCmd::PrepChosen {
                    env: "default".into(),
                    sandbox: "host".into(),
                    profile: None,
                },
                WizardCmd::Submit(WizardChoices {
                    name: NameChoice::Generated,
                    env: "default".into(),
                    sandbox: "host".into(),
                    agent: "shell".into(),
                    profile: None,
                }),
            ],
            &db,
        );
        let p = expect_done(&events);
        let db = Db::open_at(&db).unwrap();
        let rows = db.worktrees().unwrap();
        let row = rows.iter().find(|w| w.worktree == p.path).expect("db row");
        // Diverges from the sprite ambient default ⇒ "default" is persisted, so
        // effective_env → resolve_env(Some("default")) resolves to Local.
        assert_eq!(row.env_name.as_deref(), Some("default"));
        let _ = std::fs::remove_dir_all(&repo); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn worker_renames_on_human_name() {
        let repo = temp_repo("rename");
        let db = repo.join("state/thegn.db");
        let events = drive_worker(
            &repo,
            "tg/generated-x",
            vec![
                WizardCmd::PrepChosen {
                    env: "default".into(),
                    sandbox: "host".into(),
                    profile: None,
                },
                WizardCmd::Submit(WizardChoices {
                    name: NameChoice::Human("My Fix".into()),
                    env: "default".into(),
                    sandbox: "host".into(),
                    agent: "shell".into(),
                    profile: None,
                }),
            ],
            &db,
        );
        let p = expect_done(&events);
        assert_eq!(p.branch, "tg/my-fix");
        assert!(Path::new(&p.path).is_dir());
        assert!(p.path.contains("my-fix"));
        // The speculative branch was renamed, not duplicated.
        let set = worktree::BranchSet::load(&repo);
        assert!(set.taken("tg/my-fix"));
        assert!(!set.taken("tg/generated-x"));
        let _ = std::fs::remove_dir_all(&repo); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn worker_reports_and_keeps_generated_name_for_a_symbol_only_human_name() {
        let repo = temp_repo("symbol-name");
        let db = repo.join("state/thegn.db");
        let mut cfg = test_cfg();
        // With an empty prefix the slug-less name used to dedupe to "" and the
        // finalize-name step was never reported.
        cfg.branch_prefix = String::new();
        let events = drive_worker_cfg(
            cfg,
            &repo,
            "generated-y",
            vec![WizardCmd::Submit(WizardChoices {
                name: NameChoice::Human("!!!".into()),
                env: "default".into(),
                sandbox: "host".into(),
                agent: "shell".into(),
                profile: None,
            })],
            &db,
        );
        let p = expect_done(&events);
        assert_eq!(p.branch, "generated-y");
        let reported = events.iter().any(|e| {
            matches!(
                e,
                CreateEvent::Step {
                    step: CreateStep::FinalizeName,
                    state: StepState::Done,
                    detail: Some(d),
                    ..
                } if d.contains("kept generated-y")
            )
        });
        assert!(reported, "finalize-name must explain the kept name");
        let _ = std::fs::remove_dir_all(&repo); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn worker_cancel_removes_speculative_worktree() {
        let repo = temp_repo("cancel");
        let db = repo.join("state/thegn.db");
        let events = drive_worker(&repo, "tg/doomed", vec![WizardCmd::Cancel], &db);
        assert!(done_payload(&events).is_none());
        let set = worktree::BranchSet::load(&repo);
        assert!(!set.taken("tg/doomed"), "branch cleaned up");
        assert!(
            !repo.join(".worktrees/tg-doomed").exists(),
            "worktree dir cleaned up"
        );
        let _ = std::fs::remove_dir_all(&repo); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn worker_cancel_retires_a_row_raced_in_by_discovery() {
        let repo = temp_repo("cancel-raced-row");
        let db = repo.join("state/thegn.db");
        let path = worktree::allocate_worktree_path(&repo, "tg/doomed", &test_cfg()).unwrap();
        let path_s = path.to_string_lossy().into_owned();
        // A hydration pass whose discovery snapshot was read before the worker
        // claimed the path registers the mid-flight checkout (THE-2684):
        // cancel must retire the row with the worktree, not leave a `tg/…`
        // sidebar ghost for the next hydration to reap.
        let handle = Db::open_at(&db).unwrap();
        handle
            .put_worktree(
                "r/tg-doomed",
                &repo.to_string_lossy(),
                &path_s,
                "tg/doomed",
                None,
                None,
            )
            .unwrap();
        drop(handle);
        let events = drive_worker(&repo, "tg/doomed", vec![WizardCmd::Cancel], &db);
        assert!(done_payload(&events).is_none());
        let handle = Db::open_at(&db).unwrap();
        assert!(
            handle
                .worktrees()
                .unwrap()
                .iter()
                .all(|row| row.worktree != path_s),
            "cancel retires the raced registry row with the worktree"
        );
        assert!(!path.is_dir(), "speculative worktree removed");
        let _ = std::fs::remove_dir_all(&repo); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn worker_holds_a_discovery_claim_for_the_speculative_checkout() {
        let _state = crate::testenv::IsolatedState::new();
        let repo = temp_repo("claim-held");
        let db = repo.join("state/thegn.db");
        let path = worktree::allocate_worktree_path(&repo, "tg/held", &test_cfg()).unwrap();
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel();
        // The worker runs on its own thread, parked on the command channel once
        // the speculative checkout exists, so the claim is observable from this
        // thread without racing the worker's exit. The claim is inserted before
        // `git worktree add` runs, so a dir on disk implies the claim is held.
        let worker_repo = repo.clone();
        let worker_db = db.clone();
        let worker = std::thread::spawn(move || {
            run_worker(
                WorkerCtx {
                    cfg: test_cfg(),
                    repo_root: worker_repo,
                    candidate: "tg/held".into(),
                    exact_branch: false,
                    generation: 7,
                    db_path: Some(worker_db),
                    base_override: None,
                },
                cmd_rx,
                ev_tx,
                || {},
            );
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !path.is_dir() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(path.is_dir(), "speculative checkout appeared");
        assert!(
            crate::worktree_discovery::claimed_creation_paths_snapshot().contains(&path),
            "the claim is held while the checkout exists"
        );
        cmd_tx.send(WizardCmd::Cancel).unwrap();
        drop(cmd_tx);
        worker.join().expect("worker thread finished");
        assert!(
            !crate::worktree_discovery::claimed_creation_paths_snapshot().contains(&path),
            "the claim is released when the worker exits"
        );
        assert!(!path.is_dir(), "cancel removed the speculative worktree");
        let mut events = Vec::new();
        while let Ok(ev) = ev_rx.try_recv() {
            events.push(ev);
        }
        assert!(done_payload(&events).is_none());
        let _ = std::fs::remove_dir_all(&repo); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    // test code: fixture setup, never on the event loop.
    #[expect(clippy::disallowed_methods)]
    fn worker_fails_cleanly_without_commits() {
        let dir = std::env::temp_dir().join(format!("tg-wiz-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
        std::fs::create_dir_all(&dir).unwrap();
        assert!(
            util::git_cmd(&dir)
                .args(["init", "-q", "-b", "main"])
                .status()
                .unwrap()
                .success()
        );
        let db = dir.join("state/thegn.db");
        let events = drive_worker(&dir, "tg/x", vec![], &db);
        assert!(done_payload(&events).is_none());
        let error = events
            .iter()
            .find_map(|e| match e {
                CreateEvent::Failed {
                    step: CreateStep::ResolveBase,
                    error,
                    ..
                } => Some(error),
                _ => None,
            })
            .expect("empty repo must fail preflight");
        assert!(error.contains("Make an initial commit"));
        assert!(error.contains(&dir.to_string_lossy().to_string()));
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, CreateEvent::TabOpened { .. }))
        );
        let _ = std::fs::remove_dir_all(&dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn render_smoke_wizard_and_progress() {
        let cfg = test_cfg();
        let screen = Rect {
            x: 0,
            y: 0,
            cols: 80,
            rows: 24,
        };
        let text = |s: &mut Surface| -> String {
            s.screen_cells()
                .iter()
                .map(|row| row.iter().map(|c| c.str()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        };

        let root1 = tempfile::tempdir().unwrap();
        let w = NewWorktreeWizard::new_isolated_for_test(root1.path().to_path_buf(), &cfg);
        let mut s = Surface::new(80, 24);
        w.render(&mut s, screen);
        let frame = text(&mut s);
        assert!(frame.contains("new worktree"));
        // Single-plane form: every section renders at once.
        assert!(frame.contains("branch  ❯"));
        assert!(frame.contains("host"));
        assert!(frame.contains("sandbox"));
        assert!(frame.contains("program"));
        assert!(frame.contains("enter create"));

        // Host-readiness badge (hosts-as-resources): rendered dim after the
        // selected env's label when the launcher provided one; absent otherwise.
        assert!(!frame.contains("✓ ready"), "no badge without a map");
        let root2 = tempfile::tempdir().unwrap();
        let mut w = NewWorktreeWizard::new_isolated_for_test(root2.path().to_path_buf(), &cfg);
        w.set_host_badges(std::collections::HashMap::from([(
            w.host_key(),
            "✓ ready".to_string(),
        )]));
        let mut s = Surface::new(80, 24);
        w.render(&mut s, screen);
        assert!(text(&mut s).contains("✓ ready"), "badge for selected env");

        // The creation steps project into the shared per-tab loading splash's
        // LoadSteps (the sprite-style "setting up…" screen), mapping states +
        // carrying step detail; a running step reads as active, a failure as
        // failed.
        let mut cp = CreationProgress::new("tg/swift-reef".into());
        cp.apply(
            CreateStep::ResolveBase,
            StepState::Done,
            Some("main".into()),
        );
        cp.apply(CreateStep::CreateWorktree, StepState::Running, None);
        let steps = cp.to_load_steps();
        assert_eq!(steps.len(), CreateStep::ALL.len());
        let resolve = &steps[0];
        assert_eq!(resolve.label, "resolve base");
        assert_eq!(resolve.state, crate::chrome::StepState::Done);
        assert_eq!(resolve.detail.as_deref(), Some("main"));
        assert_eq!(steps[1].label, "create worktree");
        assert_eq!(steps[1].state, crate::chrome::StepState::Active);
        assert_eq!(
            steps.last().unwrap().state,
            crate::chrome::StepState::Pending
        );

        cp.apply(
            CreateStep::CreateWorktree,
            StepState::Failed("git worktree add failed".into()),
            None,
        );
        assert!(cp.failed);
        assert_eq!(
            cp.to_load_steps()[1].state,
            crate::chrome::StepState::Failed
        );
    }
}
