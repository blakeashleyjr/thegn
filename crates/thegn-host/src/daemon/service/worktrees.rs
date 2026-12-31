//! ControlApi worktrees verbs for `DaemonService` (moved out of service.rs, THE-4491).

use super::*;

impl DaemonService {
    pub(super) fn folder_assign_impl(
        &self,
        req: thegn_svc::control::FolderAssignReq,
    ) -> BoxFuture<'_, ControlResult<()>> {
        Box::pin(async move {
            use crate::cmd::wt::{self, FolderAssignError};
            use thegn_svc::control::FolderAction;

            if req.worktree.trim().is_empty() {
                return Err(ControlError::InvalidArgument(
                    "folders.assign requires a worktree path".into(),
                ));
            }
            if !std::path::Path::new(&req.worktree).is_absolute() {
                return Err(ControlError::InvalidArgument(
                    "folders.assign worktree path must be absolute".into(),
                ));
            }
            // Cheap, DB-free validation first, so a bad request never pays for
            // (or is slowed by) the git resolution below.
            let action = FolderAction::of(&req)?;
            let folder = match action {
                FolderAction::Assign(name) => {
                    Some(wt::validate_folder_name(name).map_err(map_folder_assign_error)?)
                }
                FolderAction::Clear => None,
            };
            // Resolve the worktree through git on its own blocking task — the
            // daemon DB mutex must never be held across a git subprocess.
            enum Resolved {
                Assign(wt::FolderTarget, String),
                Clear(std::path::PathBuf),
            }
            let worktree = req.worktree.clone();
            let resolved = tokio::task::spawn_blocking(move || {
                let path = std::path::Path::new(&worktree);
                match folder {
                    Some(name) => {
                        wt::resolve_folder_target(path).map(|target| Resolved::Assign(target, name))
                    }
                    None => wt::resolve_worktree_root(path).map(Resolved::Clear),
                }
            })
            .await
            .map_err(|e| ControlError::Internal(anyhow::anyhow!("git task join: {e}")))?
            .map_err(map_folder_assign_error)?;
            self.with_db(move |db| match resolved {
                Resolved::Assign(target, name) => {
                    wt::file_folder_target(db, &target, &name).map(drop)
                }
                Resolved::Clear(root) => {
                    let worktree = root.to_string_lossy().into_owned();
                    if wt::clear_folder_if_registered(db, &worktree)? {
                        Ok(())
                    } else {
                        Err(anyhow::Error::new(FolderAssignError::NotFound(format!(
                            "worktree is not registered: {worktree}"
                        ))))
                    }
                }
            })
            .await
            .map_err(|error| match error {
                ControlError::Internal(e) => map_folder_assign_error(e),
                other => other,
            })
        })
    }

    pub(super) fn list_worktrees_impl(
        &self,
    ) -> BoxFuture<'_, ControlResult<Vec<thegn_svc::control::WorktreeInfo>>> {
        Box::pin(async move {
            // The DB is the resurrection cache for worktrees (git is the source
            // of truth for their *state*); listing registrations is a cache read,
            // off the runtime's worker threads like every other DB call here.
            let rows = self
                .with_db(move |db| {
                    use thegn_core::store::WorkspaceStore;
                    db.worktrees()
                })
                .await?;
            let worktrees = tokio::task::spawn_blocking(move || {
                let observations = crate::worktree_snapshot::observe_rows(
                    &*crate::git_handle::get(),
                    &rows,
                    // A control-API listing must not wake a suspended sandbox.
                    crate::worktree_snapshot::RemoteRead::BridgedOnly,
                );
                rows.into_iter()
                    .map(|r| thegn_svc::control::WorktreeInfo {
                        id: crate::daemon::views::worktree_id(&r.worktree),
                        path: r.worktree.clone(),
                        branch: observations
                            .get(&r.worktree)
                            .map(|observation| observation.display_branch(&r.branch).unwrap_or(""))
                            .unwrap_or(&r.branch)
                            .to_string(),
                        repo_root: r.repo_root,
                        location: r.location,
                        created_at: r.created_at,
                    })
                    .collect::<Vec<_>>()
            })
            .await
            .map_err(|e| {
                ControlError::Internal(anyhow::anyhow!("worktree snapshot task join: {e}"))
            })?;
            let roster = worktrees
                .iter()
                .map(|worktree| (worktree.id.clone(), worktree.path.clone()))
                .collect::<Vec<_>>();
            self.views.register_paths(&roster);
            Ok(worktrees)
        })
    }

    pub(super) fn open_editor_impl(
        &self,
        target: EditorTarget,
    ) -> BoxFuture<'_, ControlResult<()>> {
        Box::pin(async move {
            // The daemon only relays a validated target to the compositor. In
            // particular, provider selection and every executable detail stay
            // out of this mailbox and are resolved from trusted local config
            // when the compositor claims the intent.
            let worktree = target.worktree().to_string_lossy().into_owned();
            let path = target
                .relative_file()
                .map(|p| p.to_string_lossy().into_owned());
            let payload = serde_json::json!({
                "worktree": worktree,
                "path": path,
                "line": target.line(),
                "col": target.col(),
                "source": "control_api",
            });
            self.with_db(move |db| {
                db.put_intent("open_editor", &serde_json::to_string(&payload)?)?;
                Ok(())
            })
            .await
        })
    }

    pub(super) fn open_worktree_impl<'a>(
        &'a self,
        repo: &'a str,
        branch: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async move {
            if let Some(branch) = branch {
                thegn_core::identity::validate_path_identity_name(branch, "branch name", true)
                    .map_err(|error| ControlError::InvalidArgument(error.to_string()))?;
                thegn_core::git_operand::branch_name(branch)
                    .map_err(|error| ControlError::InvalidArgument(error.to_string()))?;
            }
            // Same channel `thegn open` uses: the v37 intents mailbox, drained
            // by a running compositor (~1s). Branch selection is a compositor
            // concern; the intent carries the repo target.
            let repo = repo.to_string();
            self.with_db(move |db| {
                let payload = serde_json::to_string(&thegn_core::models::FocusIntent { repo })?;
                db.put_intent("focus_workspace", &payload)?;
                Ok(())
            })
            .await
        })
    }

    pub(super) fn set_worktree_sandbox_profile_impl(
        &self,
        req: thegn_svc::control::SandboxProfileSetReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::SandboxProfileReply>> {
        Box::pin(async move {
            if !std::path::Path::new(&req.worktree).is_absolute() {
                return Err(ControlError::InvalidArgument(
                    "worktrees.sandbox_profile_set worktree path must be absolute".into(),
                ));
            }
            // Validate the requested pin before touching the DB.
            let pin = match req.action()? {
                Some(value) => Some(
                    thegn_core::sandbox_pin::parse_pin(value)
                        .map_err(|e| ControlError::InvalidArgument(e.to_string()))?,
                ),
                None => None,
            };
            self.with_db(move |db| {
                use thegn_core::store::WorkspaceStore;
                // The store setter upserts, so an unregistered path would
                // gain a stray worktree row: require registration first,
                // exactly like `thegn sandbox profile set`.
                if db
                    .repo_root_for(&req.worktree)?
                    .is_none_or(|root| root.is_empty())
                {
                    return Ok(Err(ControlError::NotFound(format!(
                        "{} is not a registered worktree",
                        req.worktree
                    ))));
                }
                db.set_worktree_sandbox_profile(&req.worktree, pin)?;
                let profile = db.worktree_sandbox_profile(&req.worktree)?;
                Ok(Ok(thegn_svc::control::SandboxProfileReply {
                    worktree: req.worktree,
                    profile: profile.map(|p| p.as_str().to_string()),
                }))
            })
            .await?
        })
    }

    pub(super) fn worktree_create_impl(
        &self,
        req: thegn_svc::control::WorktreeCreateReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::WorktreeCreateReply>> {
        let cfg = self.config.clone();
        Box::pin(async move {
            if let Some(branch) = req.branch.as_deref() {
                thegn_core::identity::validate_path_identity_name(branch, "branch name", true)
                    .map_err(|error| ControlError::InvalidArgument(error.to_string()))?;
                thegn_core::git_operand::branch_name(branch)
                    .map_err(|error| ControlError::InvalidArgument(error.to_string()))?;
            }
            if let Some(env_name) = req.env_name.as_deref() {
                thegn_core::identity::validate_path_identity_name(
                    env_name,
                    "execution env name",
                    false,
                )
                .map_err(|error| ControlError::InvalidArgument(error.to_string()))?;
            }
            if let Some(env_name) = req.env_name.as_deref()
                && !cfg.env.contains_key(env_name)
            {
                return Err(ControlError::InvalidArgument(format!(
                    "unknown execution env `{env_name}`"
                )));
            }
            // Resolve the branch to link/create up front: an issue id needs the
            // provider's `branch_hint`, which is an async router read, so it
            // cannot happen inside `spawn_blocking`.
            let issue = req.issue.clone().filter(|s| !s.is_empty());
            let seed = match (&req.branch, &issue) {
                (Some(b), _) => b.to_string(),
                (_, Some(id)) => {
                    // Repo-resolved issues, so the repo overlay's restrictions
                    // and pins (account filter, team id) apply. The overlay can
                    // only narrow, never add accounts. (Git + file reads, so
                    // off the async runtime thread.)
                    let (cfg2, hint) = (cfg.clone(), req.repo.clone());
                    let issues_cfg = tokio::task::spawn_blocking(move || {
                        let root = hint
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .and_then(|p| thegn_core::repo::main_worktree(std::path::Path::new(p)))
                            .or_else(|| {
                                std::env::current_dir()
                                    .ok()
                                    .and_then(|c| thegn_core::repo::main_worktree(&c))
                            });
                        cfg2.repo_issues(root.as_deref())
                    })
                    .await
                    .map_err(|e| {
                        ControlError::Internal(anyhow::anyhow!("worktrees.create: {e}"))
                    })?;
                    let router = crate::plugin_providers::daemon_issue_router(&issues_cfg);
                    require_live_plugin_issue(&router, id)?;
                    let detail = router.get_issue(id).await.map_err(|e| match e {
                        thegn_svc::issue::IssueError::NotConfigured => unavailable_plugin_issue(id),
                        error => ControlError::Internal(anyhow::anyhow!(
                            "worktrees.create {id}: {error}"
                        )),
                    })?;
                    thegn_core::issue::issue_branch_seed(
                        detail.issue.branch_hint.as_deref(),
                        &detail.issue.number,
                    )
                    .map_err(|error| ControlError::InvalidArgument(error.to_string()))?
                }
                _ => {
                    return Err(ControlError::Conflict(
                        "worktrees.create needs a branch or an issue id".into(),
                    ));
                }
            };
            thegn_core::git_operand::branch_name(&seed)
                .map_err(|error| ControlError::InvalidArgument(error.to_string()))?;
            let repo_hint = req.repo.clone();
            // The caller's `base`, else its template's: an unknown template is
            // refused before anything runs, and the ref is verified against the
            // repository inside the plan phase below.
            let explicit_base = crate::daemon::native_rows::requested_base(
                &cfg,
                req.base.as_deref(),
                req.template.as_deref(),
            )?;
            let join = |e: tokio::task::JoinError| {
                ControlError::Internal(anyhow::anyhow!("worktrees.create: task join: {e}"))
            };

            // Phase 1 (no DB lock): repo, base, branch and path through git, and
            // reserve the branch so a concurrent create of the same name picks a
            // different one instead of racing `git worktree add`.
            let (cfg1, seed1) = (cfg.clone(), seed.clone());
            let plan = tokio::task::spawn_blocking(move || {
                use thegn_core::{repo, worktree as wt};
                let root = repo_hint
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .and_then(|p| repo::main_worktree(std::path::Path::new(p)))
                    .or_else(|| {
                        std::env::current_dir()
                            .ok()
                            .and_then(|c| repo::main_worktree(&c))
                    })
                    .ok_or_else(|| {
                        anyhow::anyhow!("worktrees.create: no git repo (pass `repo`)")
                    })?;
                let base = match &explicit_base {
                    Some(base) => crate::daemon::native_rows::verified_base(&root, base)?,
                    None => wt::resolve_base(&root, &cfg1),
                };
                let taken =
                    taken_or_refuse(&root).map_err(|e| anyhow::anyhow!("worktrees.create: {e}"))?;
                let (branch, reservation) = CreateReservation::claim(&root, &seed1, &taken);
                // THE-516: fallible identities, never a basename/slug alias.
                let path = wt::allocate_worktree_path(&root, &branch, &cfg1)
                    .map_err(|e| anyhow::anyhow!("worktrees.create: {e}"))?;
                Ok::<_, anyhow::Error>((root, base, branch, path, reservation))
            })
            .await
            .map_err(join)?
            .map_err(crate::daemon::native_rows::map_create_plan_error)?;
            let (root, base, branch, path, _reservation) = plan;

            // Phase 2 (short DB lock): the workspace slug and the trust approvals
            // the hooks resolve against.
            let root2 = root.clone();
            let (slug, approvals) = self
                .with_db(move |db| {
                    let slug =
                        thegn_core::repo::repo_slug_with_checked(db, &root2).map_err(|e| {
                            anyhow::anyhow!("worktrees.create: workspace identity unavailable: {e}")
                        })?;
                    let approvals = crate::worktree_lifecycle::approvals_from_db(&root2, Some(db));
                    Ok((slug, approvals))
                })
                .await?;

            // Phases 3 and 4 are ONE `spawn_blocking` unit, so they complete even
            // if the caller drops this request (Ctrl-C, client timeout) halfway
            // through a long hook: a worktree that was added is always
            // registered, never orphaned. The reservation lives inside it too.
            //
            // Phase 3 (no DB lock): PreCreate hooks, `git worktree add`, submodule
            // init and a blocking (`wait`) PostCreate hook. Nothing is registered
            // yet, so a failure rolls the worktree back and leaves no DB row to
            // undo. Blocking hooks therefore run BEFORE registration; background
            // PostCreate hooks are started only after it.
            //
            // Phase 4 (short DB lock): the registry writes only, filed last so a
            // rolled-back create never leaves a worktree, folder or workspace row
            // behind (THE-723).
            let (cfg3, root3, path3, branch3) =
                (cfg.clone(), root.clone(), path.clone(), branch.clone());
            let db = self.db.clone();
            let wt_str = path.to_string_lossy().into_owned();
            let root_s = root.to_string_lossy().into_owned();
            let (wt_w, root_w) = (wt_str.clone(), root_s.clone());
            let env_name = req.env_name.clone();
            let warnings = tokio::task::spawn_blocking(move || {
                use thegn_core::store::{WorkspaceStore, WorktreeAuxStore};
                use thegn_core::worktree as wt;
                use thegn_svc::control::{WorktreeCreateWarning, WorktreeCreateWarningKind};
                let mut warnings: Vec<WorktreeCreateWarning> = Vec::new();
                let _reservation = _reservation;
                let (cfg, root, path, branch) = (&cfg3, &root3, &path3, &branch3);
                let pre = crate::worktree_lifecycle::run_event_with_approvals(
                    cfg,
                    root,
                    path,
                    branch,
                    &slug,
                    thegn_core::hooks::HookEvent::PreCreate,
                    thegn_core::hooks::HookExecutionMode::User,
                    approvals,
                );
                if pre.blocked() {
                    anyhow::bail!("worktrees.create: {}", pre.message());
                }
                wt::add_checked_with_state(root, branch, &base, path, cfg).map_err(|e| {
                    anyhow::anyhow!(crate::worktree_lifecycle::create_failure_after_add(
                        e.message.clone(),
                        cfg,
                        root,
                        path,
                        branch,
                        &e,
                    ))
                })?;
                if let Err(e) = crate::git_worktree::initialize(cfg, root, path, None) {
                    tracing::warn!(target: "thegn::worktree_create", error = %e, "submodule initialization failed");
                    warnings.push(WorktreeCreateWarningKind::Submodules.into());
                }
                // Re-read the trust approvals after the slow add: one revoked in the
                // meantime must not still run PostCreate. Deny-all on any failure.
                let approvals = match db.lock() {
                    Ok(db) => crate::worktree_lifecycle::approvals_from_db(root, Some(&db)),
                    Err(_) => thegn_core::config_resolve::Approvals::deny_all(),
                };
                let background_post_create =
                    match crate::worktree_lifecycle::post_create_blocking_phase(
                        cfg, root, path, branch, &slug, approvals,
                    ) {
                        Ok(ran) => !ran,
                        Err(report) => {
                            let message = crate::worktree_lifecycle::create_failure_with_rollback(
                                format!("post_create: {}", report.message()),
                                cfg,
                                root,
                                path,
                                branch,
                            );
                            anyhow::bail!("worktrees.create: {message}");
                        }
                    };
                // The registration itself is NOT best-effort: a created worktree
                // is always registered, so a failed `put_worktree` rolls the
                // worktree back (after the DB lock is released: the rollback runs
                // git) and reports the path, instead of handing the caller an
                // error for a worktree that exists on disk but not in the registry.
                // The env pin shares the registration's transaction, so a pin that
                // cannot be written takes that same path and leaves no row.
                let registered = {
                    let db = db.lock().expect("daemon db lock");
                    let tab = thegn_core::repo::branch_tab(&slug, branch);
                    let written = db.transaction_immediate(|db| {
                        db.put_worktree(&tab, &root_w, &wt_w, branch, None, None)?;
                        match env_name.as_deref() {
                            Some(env_name) => db.set_worktree_env(&wt_w, env_name),
                            None => Ok(()),
                        }
                    });
                    written.map(|()| {
                        // best-effort: the link is a cache write; git/forge
                        // stays the source of truth.
                        if let Some(id) = &issue
                            && let Err(e) = db.link_issue(&wt_w, id)
                        {
                            tracing::warn!(target: "thegn::worktree_create", error = %e, "issue link not recorded");
                            warnings.push(WorktreeCreateWarningKind::IssueLink.into());
                        }
                        if let Some(warning) = crate::cmd::wt::file_configured_default(
                            &db,
                            cfg.default_folder.as_deref(),
                            &root_w,
                            &wt_w,
                        ) {
                            tracing::warn!(target: "thegn::worktree_create", "{warning}");
                            warnings.push(WorktreeCreateWarningKind::Folder.into());
                        }
                    })
                };
                if registered.is_err() {
                    let rollback_failed = crate::worktree_lifecycle::rollback_remove(
                        cfg, root, path, branch,
                    )
                    .is_err();
                    return Err(anyhow::Error::new(WorktreeCreateRegistrationFailure {
                        path: wt_w,
                        rollback_failed,
                    }));
                }
                if background_post_create
                    && let Err(e) = crate::worktree_lifecycle::spawn_event(
                        (**cfg).clone(),
                        root.clone(),
                        path.clone(),
                        branch.clone(),
                        slug,
                        thegn_core::hooks::HookEvent::PostCreate,
                        thegn_core::hooks::HookExecutionMode::User,
                        None,
                    )
                {
                    tracing::warn!(target: "thegn::worktree_create", error = %e, "post_create hook not scheduled");
                    warnings.push(WorktreeCreateWarningKind::PostCreateHook.into());
                }
                Ok(warnings)
            })
            .await
            .map_err(join)?
            .map_err(worktree_create_control_error)?;
            // A new worktree changes what `worktrees` lists and which panel
            // ids exist, whether or not anyone follows `worktrees`.
            self.views.roster_changed();
            Ok(thegn_svc::control::WorktreeCreateReply {
                worktree: thegn_svc::control::WorktreeInfo {
                    id: crate::daemon::views::worktree_id(&wt_str),
                    path: wt_str,
                    branch,
                    repo_root: root_s,
                    location: String::new(),
                    created_at: now_ms() / 1000,
                },
                warnings,
            })
        })
    }

    pub(super) fn worktree_remove_impl(
        &self,
        req: thegn_svc::control::WorktreeRemoveReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::WorktreeRemoveReply>> {
        Box::pin(self.native_worktree_remove(req))
    }

    pub(super) fn worktree_rename_impl(
        &self,
        req: thegn_svc::control::WorktreeRenameReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::WorktreeInfo>> {
        Box::pin(self.native_worktree_rename(req))
    }

    pub(super) fn worktree_sandbox_profile_impl(
        &self,
        query: thegn_svc::control::SandboxProfileQuery,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::SandboxProfileReply>> {
        Box::pin(async move {
            if !std::path::Path::new(&query.worktree).is_absolute() {
                return Err(ControlError::InvalidArgument(
                    "worktrees.sandbox_profile worktree path must be absolute".into(),
                ));
            }
            self.with_db(move |db| {
                use thegn_core::store::WorkspaceStore;
                // Fail closed: an unregistered path must not read as "inherits".
                if db
                    .repo_root_for(&query.worktree)?
                    .is_none_or(|root| root.is_empty())
                {
                    return Ok(Err(ControlError::NotFound(format!(
                        "{} is not a registered worktree",
                        query.worktree
                    ))));
                }
                let profile = db.worktree_sandbox_profile(&query.worktree)?;
                Ok(Ok(thegn_svc::control::SandboxProfileReply {
                    worktree: query.worktree,
                    profile: profile.map(|p| p.as_str().to_string()),
                }))
            })
            .await?
        })
    }

    pub(super) fn zone_assign_impl(
        &self,
        req: thegn_svc::control::ZoneAssignReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::ZoneAssignReply>> {
        Box::pin(async move {
            let zone = req.action()?.map(str::to_owned);
            let path = std::path::PathBuf::from(&req.repo);
            if !path.is_absolute() {
                return Err(ControlError::InvalidArgument(
                    "zones.assign repo path must be absolute".into(),
                ));
            }
            let repo = tokio::task::spawn_blocking(move || thegn_core::repo::main_worktree(&path))
                .await
                .map_err(|error| ControlError::Internal(anyhow::anyhow!("zones.assign: {error}")))?
                .ok_or_else(|| ControlError::NotFound("repo is not a git repository".into()))?
                .to_string_lossy()
                .into_owned();
            let label = std::path::Path::new(&repo)
                .file_name()
                .map(|part| part.to_string_lossy().into_owned())
                .unwrap_or_else(|| repo.clone());
            let reply_repo = repo.clone();
            let zone_for_write = zone.clone();
            self.with_db(move |db| {
                use thegn_core::store::{WorkspaceStore, ZoneStore};
                db.transaction_immediate(|db| {
                    let current = db.zone_of_workspace(&repo)?.map(|row| row.name);
                    let plan =
                        crate::zone_ui::assign_plan(current.as_deref(), zone_for_write.as_deref());
                    if plan == crate::zone_ui::AssignPlan::MayWiden && !req.confirm_widen {
                        anyhow::bail!("zone change may widen policy; confirm_widen must be true");
                    }
                    let zone_id = match zone_for_write.as_deref() {
                        Some(zone) => Some(
                            db.list_zones()?
                                .into_iter()
                                .find(|row| row.name == zone)
                                .map(|row| row.zone_id)
                                .ok_or_else(|| anyhow::anyhow!("zone {zone} no longer exists"))?,
                        ),
                        None => None,
                    };
                    if zone_id.is_some()
                        && !db.workspaces()?.iter().any(|row| row.repo_path == repo)
                    {
                        db.put_workspace(&repo, &label, "repo")?;
                    }
                    db.assign_workspace_zone(&repo, zone_id)
                })
            })
            .await
            .map_err(|error| match error {
                ControlError::Internal(inner) if inner.to_string().contains("confirm_widen") => {
                    ControlError::FailedPrecondition(inner.to_string())
                }
                ControlError::Internal(inner) if inner.to_string().contains("no longer exists") => {
                    ControlError::NotFound(inner.to_string())
                }
                other => other,
            })?;
            Ok(thegn_svc::control::ZoneAssignReply {
                repo: reply_repo,
                zone,
            })
        })
    }

    pub(super) fn zone_list_impl(
        &self,
        req: thegn_svc::control::ZoneListReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::ZoneListReply>> {
        Box::pin(async move {
            let repo = match req.repo {
                Some(repo) => {
                    let path = std::path::PathBuf::from(&repo);
                    if !path.is_absolute() {
                        return Err(ControlError::InvalidArgument(
                            "zones.list repo path must be absolute".into(),
                        ));
                    }
                    Some(
                        tokio::task::spawn_blocking(move || thegn_core::repo::main_worktree(&path))
                            .await
                            .map_err(|error| {
                                ControlError::Internal(anyhow::anyhow!("zones.list: {error}"))
                            })?
                            .ok_or_else(|| {
                                ControlError::NotFound("repo is not a git repository".into())
                            })?
                            .to_string_lossy()
                            .into_owned(),
                    )
                }
                None => None,
            };
            self.with_db(move |db| {
                use thegn_core::store::ZoneStore;
                let zones = db.list_zones()?.into_iter().map(|row| row.name).collect();
                let current = repo
                    .as_deref()
                    .map(|repo| {
                        db.zone_of_workspace(repo)
                            .map(|row| row.map(|row| row.name))
                    })
                    .transpose()?
                    .flatten();
                Ok(thegn_svc::control::ZoneListReply { zones, current })
            })
            .await
        })
    }
}
