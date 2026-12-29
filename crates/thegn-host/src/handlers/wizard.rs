//! The new-worktree wizard's launch path, extracted from `run.rs` (which is
//! kept flat): open the pure form instantly, decorate
//! its host rows with `[host.*]` readiness badges, and kick the speculative
//! create worker off-loop.

use termwiz::terminal::TerminalWaker;
use tokio::sync::mpsc as tokio_mpsc;
use tokio::task;

use crate::chrome::FrameModel;
use crate::wizard;

fn known_workspace_slug<'a>(
    workspaces: &'a [(String, String, String, String)],
    root: &std::path::Path,
) -> Option<&'a str> {
    workspaces.iter().find_map(|(slug, _, _, repo_path)| {
        (!repo_path.is_empty() && std::path::Path::new(repo_path) == root).then_some(slug.as_str())
    })
}

/// Launch the new-worktree wizard + speculative-create worker against `root`.
/// `base_override` forks from a chosen branch (item 52); `None` uses the
/// configured/auto-resolved base. Shared by the `NewWorktree` action and the
/// sidebar "fork worktree" outcome so both go through one launch path.
#[allow(clippy::too_many_arguments)]
pub(crate) fn begin_worktree_wizard(
    root: std::path::PathBuf,
    base_override: Option<String>,
    template: Option<&thegn_core::config::WorktreeTemplate>,
    cfg: &thegn_core::config::Config,
    create_gen: &mut u64,
    create_tx: &tokio_mpsc::UnboundedSender<wizard::CreateEvent>,
    waker: &TerminalWaker,
    inflight: &mut crate::handlers::creating::InFlight,
    wizard_cmd_tx: &mut Option<std::sync::mpsc::Sender<wizard::WizardCmd>>,
    wizard_ui: &mut Option<wizard::NewWorktreeWizard>,
    model: &mut FrameModel,
) {
    if let Some(refusal) =
        crate::worktree_lifecycle::remote_connection_refusal("Creating a worktree")
    {
        model.status = refusal;
        return;
    }
    // Only the modal wizard form is single-flight — a committed background
    // creation (its slow remote sandbox provisioning) no longer blocks opening
    // a new wizard, so worktree creation is concurrent.
    if wizard_ui.is_some() {
        model.status = "worktree creation already in progress".into();
        return;
    }
    // Open the wizard instantly (pure prefill) and start the worker, which
    // speculatively creates the worktree under the candidate name while the
    // user reads the form.
    *create_gen += 1;
    let mut w = wizard::NewWorktreeWizard::new(root.clone(), cfg);
    if let Some(slug) = known_workspace_slug(&model.sidebar_workspaces, &root) {
        w.set_repo_slug(slug.to_string());
    }
    // Preselect the hydrated DB-aware ambient env (workspace layer shadows the
    // repo `.thegn.*` default) so "leave the default" means a clean inherit
    // under the register-time pin rule. No DB I/O runs on the UI loop.
    w.preselect_host(&wizard::ambient_env_name_from(
        &model.workspace_envs,
        cfg,
        &root,
    ));
    // Host-readiness badges on the env rows (hosts-as-resources): built from
    // the already-hydrated panel snapshot — no I/O on the loop.
    w.set_host_badges(crate::host_ui::wizard_host_badges(cfg, &model.panel.hosts));
    // A template (item 54) seeds the prefix + sandbox/agent selection; its base
    // branch flows through `base_override` below.
    if let Some(tmpl) = template {
        w.apply_template(tmpl);
    }
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
    let ctx = wizard::WorkerCtx {
        cfg: cfg.clone(),
        repo_root: root,
        candidate: w.candidate(),
        exact_branch: false,
        generation: *create_gen,
        db_path: None,
        base_override,
    };
    let tx = create_tx.clone();
    let wk = waker.clone();
    task::spawn_blocking(move || {
        wizard::run_worker(ctx, cmd_rx, tx, move || {
            let _ = wk.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        });
    });
    inflight
        .progress
        .insert(*create_gen, wizard::CreationProgress::new(w.candidate()));
    inflight.wizard_gen = Some(*create_gen);
    *wizard_cmd_tx = Some(cmd_tx);
    *wizard_ui = Some(w);
}

/// Route a wizard outcome that abandons worktree creation to go set up its
/// prerequisite first: `AddHost` opens the add-host input, `SetupEnv` opens the
/// env wizard pre-seeded to the chosen provider kind. Both cancel the
/// speculative-create worker; the user re-runs new-worktree once the host/env
/// exists. Extracted from `run.rs` (kept flat).
#[allow(clippy::too_many_arguments)]
pub(crate) fn leave_for_setup(
    outcome: wizard::WizardOutcome,
    cfg: &thegn_core::config::Config,
    wizard_cmd_tx: &mut Option<std::sync::mpsc::Sender<wizard::WizardCmd>>,
    wizard_ui: &mut Option<wizard::NewWorktreeWizard>,
    inflight: &mut crate::handlers::creating::InFlight,
    host_input: &mut Option<(crate::menu::InputOverlay, crate::run::HostInputKind)>,
    env_wizard_ui: &mut Option<crate::env_wizard::EnvWizard>,
    model: &mut FrameModel,
) {
    let root = wizard_ui.as_ref().map(|w| w.root().clone());
    if let Some(tx) = wizard_cmd_tx.take() {
        let _ = tx.send(wizard::WizardCmd::Cancel); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
    }
    *wizard_ui = None;
    // Drop only THIS wizard's speculative creation; committed background
    // creations keep their own generation and run to completion.
    if let Some(g) = inflight.wizard_gen.take() {
        inflight.progress.remove(&g);
    }
    match outcome {
        wizard::WizardOutcome::AddHost => {
            let Some(repo_root) = root else { return };
            *host_input = Some((
                crate::menu::InputOverlay::new(
                    "add host — user@host[:port], or dumbpipe:<ticket> <user>",
                    "",
                ),
                crate::run::HostInputKind::NewHost { repo_root },
            ));
        }
        wizard::WizardOutcome::SetupEnv(kind) => {
            *env_wizard_ui = Some(crate::env_wizard::EnvWizard::with_kind(cfg, &kind));
            model.status =
                format!("set up {kind}: create the environment, then rerun new worktree");
        }
        _ => {}
    }
}

/// Parse an add-host input and queue its durable write. The live config is
/// updated when the result returns to the compositor.
pub(crate) fn add_host_from_input(
    text: &str,
    cfg: &thegn_core::config::Config,
    then: crate::run::run_pending_db::HostAddThen,
    tx: &tokio_mpsc::UnboundedSender<crate::run::run_pending_db::PendingDbResult>,
    waker: &TerminalWaker,
) -> Result<(), String> {
    let (name, hc) = parse_add_host_input(text)?;
    let cfg_has_name = cfg.host.contains_key(&name);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| thegn_core::time_policy::saturating_i64(u128::from(d.as_secs())))
        .unwrap_or(0);
    crate::run::run_pending_db::queue_host_add(
        tx,
        waker,
        crate::run::run_pending_db::HostAddRequest {
            name,
            hc,
            cfg_has_name,
            then,
            now,
        },
    );
    Ok(())
}

fn parse_add_host_input(
    text: &str,
) -> Result<(String, thegn_core::host_config::HostConfig), String> {
    let mut parts = text.split_whitespace();
    let target = parts.next().ok_or("empty input")?;
    let iroh_user = parts.next();
    // Only a dumbpipe ticket takes a second word (its user). Anything else
    // left over — `user@box 2222`, `user@box -p 2222` — would otherwise be
    // dropped and the host saved with settings the user did not type.
    if parts.next().is_some() || (iroh_user.is_some() && !target.starts_with("dumbpipe:")) {
        return Err(
            "unexpected extra input (want user@host[:port], or dumbpipe:<ticket> <user>)".into(),
        );
    }
    thegn_core::host_config::parse_host_target(target, iroh_user)
}

/// Persist a parsed host definition and return the complete set for the loop
/// to merge into its live config.
pub(crate) fn store_host_def(
    db: &thegn_core::db::Db,
    derived: &str,
    hc: &thegn_core::host_config::HostConfig,
    cfg_has_name: bool,
    now: i64,
) -> Result<(String, Vec<(String, thegn_core::host_config::HostConfig)>), String> {
    use thegn_core::host_config::default_host_alias;
    use thegn_core::store::HostStore;

    let defs = db
        .host_defs()
        .map_err(|error| format!("state db: {error}"))?;
    let alias = default_host_alias(derived, hc, &defs, &|name| {
        name == derived && cfg_has_name && !defs.iter().any(|(stored, _)| stored == name)
    })?;
    db.put_host_def(&alias, hc, now)
        .map_err(|error| error.to_string())?;
    let updated = db
        .host_defs()
        .map_err(|error| format!("state db: {error}"))?;
    Ok((alias, updated))
}

#[cfg(test)]
mod tests {
    use super::known_workspace_slug;
    use std::path::Path;

    /// No tokio runtime runs here, so a create worker that still started would
    /// panic.
    #[test]
    fn remote_connection_refuses_to_create_a_worktree() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let _state = crate::testenv::IsolatedState::with_env(&[
            ("THEGN_CONTROL_ADDR", "127.0.0.1:4242"),
            ("THEGN_CONTROL_TOKEN", "fixture-scoped-token"),
        ]);
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let (create_tx, _create_rx) = tokio::sync::mpsc::unbounded_channel();
        let cfg = thegn_core::config::Config::default();
        let mut create_gen = 0;
        let mut inflight = crate::handlers::creating::InFlight::default();
        let mut wizard_cmd_tx = None;
        let mut wizard_ui = None;
        let mut model = crate::chrome::FrameModel::default();
        let refusal = "Creating a worktree is not available on a remote connection";

        super::begin_worktree_wizard(
            "/srv/app".into(),
            None,
            None,
            &cfg,
            &mut create_gen,
            &create_tx,
            &waker,
            &mut inflight,
            &mut wizard_cmd_tx,
            &mut wizard_ui,
            &mut model,
        );
        assert_eq!(model.status, refusal);
        model.status.clear();
        crate::run::begin_worktree_preset(
            "/srv/app".into(),
            crate::keymap::NameSpec::Random,
            None,
            None,
            None,
            &cfg,
            &mut create_gen,
            &create_tx,
            &waker,
            &mut inflight,
            &mut wizard_ui,
            &mut model,
        );
        assert_eq!(model.status, refusal);
        assert_eq!(create_gen, 0);
        assert!(wizard_ui.is_none());
        assert!(inflight.progress.is_empty());
    }

    /// HUNT-host-80: extra words are refused in the shared parser before
    /// either UI entry point can enqueue host persistence.
    #[test]
    fn add_host_parser_rejects_trailing_words_before_enqueue() {
        for text in [
            "user@build-host-1 2222",
            "user@build-host-1 -p 2222",
            "dumbpipe:ticket user extra",
        ] {
            let result = super::parse_add_host_input(text);
            assert!(
                result
                    .as_ref()
                    .is_err_and(|error| error.contains("unexpected extra input")),
                "{text:?} must be refused, got {result:?}"
            );
        }
    }

    #[test]
    fn known_workspace_slug_matches_nonempty_repo_path() {
        let workspaces = vec![(
            "app-2".to_string(),
            "App".to_string(),
            "git".to_string(),
            "/repos/app".to_string(),
        )];

        assert_eq!(
            known_workspace_slug(&workspaces, Path::new("/repos/app")),
            Some("app-2")
        );
        assert_eq!(
            known_workspace_slug(&workspaces, Path::new("/repos/other")),
            None
        );
    }

    #[test]
    fn known_workspace_slug_skips_empty_paths() {
        let workspaces = vec![(
            "stale".to_string(),
            "Stale".to_string(),
            "git".to_string(),
            String::new(),
        )];

        assert_eq!(known_workspace_slug(&workspaces, Path::new("")), None);
    }
}
