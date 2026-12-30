//! ControlApi git verbs for `DaemonService` (moved out of service.rs, THE-4500).

use super::*;

impl DaemonService {
    pub(super) fn git_status_impl<'a>(
        &'a self,
        worktree: &'a str,
    ) -> BoxFuture<'a, ControlResult<Vec<GitFileStatus>>> {
        Box::pin(async move {
            self.confine_worktree(worktree).await?;
            let wt = worktree.to_string();
            let location = self
                .with_db({
                    let wt = wt.clone();
                    move |db| {
                        use thegn_core::store::WorkspaceStore;
                        Ok(db
                            .worktrees()?
                            .into_iter()
                            .find(|row| row.worktree == wt)
                            .map(|row| row.location)
                            .unwrap_or_default())
                    }
                })
                .await?;
            tokio::task::spawn_blocking(move || {
                let loc = thegn_core::remote::GitLoc::from_db(&wt, Some(&location));
                if loc.is_remote() && thegn_svc::bridge::for_loc(&loc).is_none() {
                    anyhow::bail!("remote worktree is unavailable in bridged-only status mode");
                }
                let files = CliGit.status(&loc)?;
                // The discard blobs of the listed files, in one git call.
                let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
                let blobs = crate::daemon::cr1_rows::worktree_blobs(
                    &loc,
                    std::path::Path::new(&wt),
                    &paths,
                );
                Ok::<_, anyhow::Error>(
                    files
                        .iter()
                        .zip(blobs)
                        .map(|(f, blob)| GitFileStatus {
                            path: f.path.clone(),
                            code: format!("{}{}", f.staged, f.unstaged),
                            blob,
                        })
                        .collect(),
                )
            })
            .await
            .map_err(|e| ControlError::Internal(anyhow::anyhow!("git task join: {e}")))?
            .map_err(ControlError::Internal)
        })
    }

    pub(super) fn git_stage_impl<'a>(
        &'a self,
        worktree: &'a str,
        paths: &'a [String],
    ) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async move {
            // Staging takes the index lock: it must not overlap a commit, a
            // sync or any other mutation on this worktree.
            let reservation = crate::daemon::native_rows::reserve_git_mutation(worktree)?;
            self.confine_worktree(worktree).await?;
            let wt = worktree.to_string();
            let paths = paths.to_vec();
            let done = crate::daemon::native_rows::spawn_git_mutation(Some(reservation), {
                let wt = wt.clone();
                move || crate::gitmut::control_stage(std::path::Path::new(&wt), &paths)
            })
            .await
            .map_err(|e| ControlError::Internal(anyhow::anyhow!("git task join: {e}")))?
            .map_err(ControlError::Internal);
            // The panel's git section changed.
            self.views.poke(&thegn_core::view::TopicId::Panel(wt));
            done
        })
    }

    pub(super) fn git_commit_guarded_impl<'a>(
        &'a self,
        worktree: &'a str,
        message: &'a str,
        expected_index_tree: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<String>> {
        Box::pin(async move {
            let _reservation = crate::daemon::native_rows::reserve_git_mutation(worktree)?;
            self.confine_worktree(worktree).await?;
            let wt = worktree.to_string();
            let message = message.to_string();
            let expected = expected_index_tree.map(str::to_owned);
            let done = crate::daemon::native_rows::spawn_git_mutation(Some(_reservation), {
                let wt = wt.clone();
                move || {
                    crate::gitmut::control_commit(
                        std::path::Path::new(&wt),
                        &message,
                        expected.as_deref(),
                    )
                }
            })
            .await
            .map_err(|e| ControlError::Internal(anyhow::anyhow!("git task join: {e}")))?
            .map_err(|error| {
                match error.downcast_ref::<crate::gitmut::IndexChanged>() {
                    Some(changed) => ControlError::FailedPrecondition(changed.to_string()),
                    None => ControlError::Internal(error),
                }
            });
            // The panel's git section changed.
            self.views.poke(&thegn_core::view::TopicId::Panel(wt));
            done
        })
    }
}
