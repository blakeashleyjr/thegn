//! The git and review requests of the live driver.
//!
//! Each runs as its own task (spawned from [`super::run`]'s command loop), so
//! a slow git operation or a four-request queues fetch never holds up a
//! pane's keystrokes or resizes, and each answers with the `req` it was sent
//! under: the app applies a reply only while it is the latest of its kind
//! ([`crate::app::reqs`]).

use std::rc::Rc;

use thegn_client::ClientError;
use thegn_proto::control_dto::{
    GitDiffAgainst, GitDiffReply, GitStageHunk, GitStageTarget, GitSyncOp,
};

use super::Ctx;
use super::calls::{Budget, once, read};
use crate::net::fault::describe;
use crate::net::{CiOp, MutationError, NetEvent, ReviewSurface, routes};

pub(super) async fn diff_list(ctx: Rc<Ctx>, worktree: String, offset: usize, req: u64) {
    let path = routes::git_diff(&worktree, None, None, offset);
    let result = read(&ctx, "diff", "GET", path, None, Budget::Read)
        .await
        .and_then(|v| {
            let mut v = v;
            if let Some(object) = v.as_object_mut() {
                object
                    .entry("diff_id")
                    .or_insert_with(|| serde_json::Value::String(String::new()));
            }
            serde_json::from_value(v)
                .map_err(|e| ClientError::InvalidResponse(format!("git diff list: {e}")))
        })
        .map_err(|e| describe(&e));
    ctx.sink.send(NetEvent::GitDiffList { req, result });
}

pub(super) async fn diff_list_against(
    ctx: Rc<Ctx>,
    worktree: String,
    against: GitDiffAgainst,
    offset: usize,
    req: u64,
) {
    let target = match against {
        GitDiffAgainst::Index => "index",
        GitDiffAgainst::Head => "head",
        GitDiffAgainst::Base => "base",
    };
    let path = routes::git_diff(&worktree, None, Some(target), offset);
    let result = read(&ctx, "diff", "GET", path, None, Budget::Read)
        .await
        .and_then(|v| {
            serde_json::from_value(v)
                .map_err(|e| ClientError::InvalidResponse(format!("git diff list: {e}")))
        })
        .map_err(|e| describe(&e));
    ctx.sink.send(NetEvent::GitDiffList { req, result });
}

pub(super) async fn diff_file(
    ctx: Rc<Ctx>,
    worktree: String,
    path: String,
    offset: usize,
    req: u64,
) {
    let url = routes::git_diff(&worktree, Some(&path), None, offset);
    let result = read(&ctx, "diff", "GET", url, None, Budget::Read)
        .await
        .and_then(|v| {
            v.get("file").cloned().ok_or_else(|| {
                ClientError::InvalidResponse("git diff reply has no file body".into())
            })
        })
        .and_then(|v| {
            serde_json::from_value(v)
                .map_err(|e| ClientError::InvalidResponse(format!("git diff file: {e}")))
        })
        .map_err(|e| describe(&e));
    ctx.sink.send(NetEvent::GitDiffFile { req, result });
}

pub(super) async fn diff_file_against(
    ctx: Rc<Ctx>,
    worktree: String,
    path: String,
    against: GitDiffAgainst,
    offset: usize,
    req: u64,
) {
    let target = match against {
        GitDiffAgainst::Index => "index",
        GitDiffAgainst::Head => "head",
        GitDiffAgainst::Base => "base",
    };
    let url = routes::git_diff(&worktree, Some(&path), Some(target), offset);
    let result = read(&ctx, "diff", "GET", url, None, Budget::Read)
        .await
        .and_then(|v| {
            serde_json::from_value::<GitDiffReply>(v)
                .map_err(|e| ClientError::InvalidResponse(format!("git diff file: {e}")))
        })
        .and_then(|reply| {
            reply.file.map(|body| (reply.diff_id, body)).ok_or_else(|| {
                ClientError::InvalidResponse("git diff reply has no file body".into())
            })
        })
        .map_err(|e| describe(&e));
    ctx.sink
        .send(NetEvent::GitDiffFileFingerprint { req, result });
}

pub(super) async fn stage_lines(
    ctx: Rc<Ctx>,
    worktree: String,
    path: String,
    target: GitStageTarget,
    diff_id: String,
    hunks: Vec<GitStageHunk>,
    req: u64,
) {
    // What the answer is called: a whole hunk or some lines, in or out of the index.
    let whole_hunk = hunks.iter().all(|h| h.lines.is_none());
    let operation = match (target, whole_hunk) {
        (GitStageTarget::Unstaged, false) => "stage lines",
        (GitStageTarget::Unstaged, true) => "stage hunk",
        (GitStageTarget::Staged, false) => "unstage lines",
        (GitStageTarget::Staged, true) => "unstage hunk",
    };
    let target = match target {
        GitStageTarget::Staged => "staged",
        GitStageTarget::Unstaged => "unstaged",
    };
    let body = serde_json::json!({"worktree":worktree,"path":path,"target":target,"diff_id":diff_id,"hunks":hunks});
    let result = once(
        &ctx,
        "POST",
        routes::GIT_STAGE_LINES.into(),
        Some(&body),
        Budget::Git,
    )
    .await
    .map(|v| {
        let applied = v
            .get("applied")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        format!(
            "{applied} line change{}",
            if applied == 1 { "" } else { "s" }
        )
    })
    .map_err(|e| MutationError::from_client(&e));
    ctx.chrome.refresh(&ctx);
    ctx.sink.send(NetEvent::GitResult {
        req,
        operation: operation.into(),
        result,
    });
}

pub(super) async fn unstage(
    ctx: Rc<Ctx>,
    worktree: String,
    paths: Vec<String>,
    all: bool,
    req: u64,
) {
    let body = serde_json::json!({"worktree":worktree,"paths":paths,"all":all});
    let result = once(
        &ctx,
        "POST",
        routes::GIT_UNSTAGE.into(),
        Some(&body),
        Budget::Git,
    )
    .await
    .map(|v| {
        format!(
            "unstaged {} file(s)",
            v.get("unstaged")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0)
        )
    })
    .map_err(|e| MutationError::from_client(&e));
    ctx.chrome.refresh(&ctx);
    ctx.sink.send(NetEvent::GitResult {
        req,
        operation: "unstage".into(),
        result,
    });
}

pub(super) async fn discard(
    ctx: Rc<Ctx>,
    worktree: String,
    files: Vec<thegn_proto::control_dto::GitDiscardFile>,
    req: u64,
) {
    let body = serde_json::json!({"worktree":worktree,"files":files,"confirm":"discard"});
    let result = once(
        &ctx,
        "POST",
        routes::GIT_DISCARD.into(),
        Some(&body),
        Budget::Git,
    )
    .await
    .and_then(|v| {
        serde_json::from_value::<thegn_proto::control_dto::GitDiscardReply>(v)
            .map_err(|e| ClientError::InvalidResponse(format!("git discard reply: {e}")))
    })
    .map_err(|e| MutationError::from_client(&e));
    ctx.chrome.refresh(&ctx);
    ctx.sink.send(NetEvent::GitDiscardResult { req, result });
}

/// `POST /v1/ci/rerun` or `/v1/ci/cancel`, and the answer as a line for a toast.
pub(super) async fn ci_rerun(
    ctx: Rc<Ctx>,
    worktree: String,
    run_id: String,
    scope: thegn_proto::control_dto::CiRerunScope,
    req: u64,
) {
    let op = match scope {
        thegn_proto::control_dto::CiRerunScope::All => CiOp::RerunAll,
        thegn_proto::control_dto::CiRerunScope::Failed => CiOp::RerunFailed,
        thegn_proto::control_dto::CiRerunScope::FailedOrCanceled => CiOp::RerunFailedOrCancelled,
    };
    let body = serde_json::to_value(thegn_proto::control_dto::CiRerunReq {
        worktree,
        run_id: run_id.clone(),
        scope,
    })
    .unwrap_or_default();
    let result = once(
        &ctx,
        "POST",
        routes::CI_RERUN.into(),
        Some(&body),
        Budget::Slow,
    )
    .await
    .and_then(|v| {
        serde_json::from_value::<thegn_proto::control_dto::CiRerunReply>(v)
            .map_err(|e| ClientError::InvalidResponse(format!("ci rerun reply: {e}")))
    })
    .map(|reply| reply.note.unwrap_or_else(|| "requested".into()))
    .map_err(|e| MutationError::from_client(&e));
    if result.is_ok() {
        ctx.chrome.refresh(&ctx);
    }
    ctx.sink.send(NetEvent::CiResult {
        req,
        op,
        run_id,
        result,
    });
}

pub(super) async fn ci_cancel(ctx: Rc<Ctx>, worktree: String, run_id: String, req: u64) {
    let body = serde_json::to_value(thegn_proto::control_dto::CiCancelReq {
        worktree,
        run_id: run_id.clone(),
    })
    .unwrap_or_default();
    let result = once(
        &ctx,
        "POST",
        routes::CI_CANCEL.into(),
        Some(&body),
        Budget::Slow,
    )
    .await
    .and_then(|v| {
        serde_json::from_value::<thegn_proto::control_dto::CiCancelReply>(v)
            .map_err(|e| ClientError::InvalidResponse(format!("ci cancel reply: {e}")))
    })
    .map(|reply| {
        if reply.canceled {
            "cancelled".to_owned()
        } else {
            "the provider did not cancel it".to_owned()
        }
    })
    .map_err(|e| MutationError::from_client(&e));
    if result.is_ok() {
        ctx.chrome.refresh(&ctx);
    }
    ctx.sink.send(NetEvent::CiResult {
        req,
        op: CiOp::Cancel,
        run_id,
        result,
    });
}

pub(super) async fn ci_trigger(
    ctx: Rc<Ctx>,
    worktree: String,
    workflow: String,
    inputs: Vec<(String, String)>,
    req: u64,
) {
    let body = serde_json::to_value(thegn_proto::control_dto::CiTriggerReq {
        worktree,
        workflow: workflow.clone(),
        inputs,
    })
    .unwrap_or_default();
    let result = once(
        &ctx,
        "POST",
        routes::CI_TRIGGER.into(),
        Some(&body),
        Budget::Slow,
    )
    .await
    .and_then(|v| {
        serde_json::from_value::<thegn_proto::control_dto::CiTriggerReply>(v)
            .map_err(|e| ClientError::InvalidResponse(format!("ci trigger reply: {e}")))
    })
    .map(|reply| reply.note.unwrap_or_else(|| "requested".into()))
    .map_err(|e| MutationError::from_client(&e));
    if result.is_ok() {
        ctx.chrome.refresh(&ctx);
    }
    ctx.sink.send(NetEvent::CiResult {
        req,
        op: CiOp::Trigger,
        run_id: workflow,
        result,
    });
}

pub(super) async fn stage(
    ctx: Rc<Ctx>,
    worktree: String,
    paths: Vec<String>,
    staged: bool,
    req: u64,
) {
    if !staged {
        ctx.sink.send(NetEvent::GitResult {
            req,
            operation: "unstage".into(),
            result: Err("disabled: daemon has no git.unstage row".into()),
        });
        return;
    }
    let body = serde_json::json!({"worktree": worktree, "paths": paths});
    let result = once(
        &ctx,
        "POST",
        routes::GIT_STAGE.into(),
        Some(&body),
        Budget::Git,
    )
    .await
    .map(|_| format!("staged {} file(s)", paths.len()))
    .map_err(|e| MutationError::from_client(&e));
    ctx.chrome.refresh(&ctx);
    ctx.sink.send(NetEvent::GitResult {
        req,
        operation: "stage".into(),
        result,
    });
}

pub(super) async fn commit(
    ctx: Rc<Ctx>,
    worktree: String,
    message: String,
    expected_index_tree: Option<String>,
    req: u64,
) {
    let body = serde_json::json!({"worktree": worktree, "message": message, "expected_index_tree": expected_index_tree});
    let result = once(
        &ctx,
        "POST",
        routes::GIT_COMMIT.into(),
        Some(&body),
        Budget::Git,
    )
    .await
    .map(|v| {
        v.get("commit")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("commit created")
            .to_string()
    })
    .map_err(|e| MutationError::from_client(&e));
    ctx.chrome.refresh(&ctx);
    ctx.sink.send(NetEvent::GitResult {
        req,
        operation: "commit".into(),
        result,
    });
}

pub(super) async fn sync(ctx: Rc<Ctx>, worktree: String, op: GitSyncOp, req: u64) {
    let label = format!("{op:?}").to_lowercase();
    let body = serde_json::json!({"worktree": worktree, "op": label});
    let result = once(
        &ctx,
        "POST",
        routes::GIT_SYNC.into(),
        Some(&body),
        Budget::Git,
    )
    .await
    .map(|v| {
        v.get("note")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("completed")
            .to_string()
    })
    .map_err(|e| MutationError::from_client(&e));
    ctx.chrome.refresh(&ctx);
    ctx.sink.send(NetEvent::GitResult {
        req,
        operation: label,
        result,
    });
}

/// Put one read's answer in `data` under `key`, or its failure under
/// `<key>_error`.
fn put(
    data: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    answer: Result<serde_json::Value, ClientError>,
) {
    match answer {
        Ok(v) => {
            data.insert(key.into(), v);
        }
        Err(e) => {
            data.insert(
                format!("{key}_error"),
                serde_json::Value::String(describe(&e)),
            );
        }
    }
}

pub(super) async fn review_fetch(ctx: Rc<Ctx>, surface: ReviewSurface, worktree: String, req: u64) {
    let mut data = serde_json::Map::new();
    match read(
        &ctx,
        "pull request",
        "GET",
        routes::PR_STATUS.into(),
        None,
        Budget::Read,
    )
    .await
    {
        Ok(v) => {
            let row = v
                .get("prs")
                .and_then(serde_json::Value::as_array)
                .and_then(|rows| {
                    rows.iter().find(|r| {
                        r.get("worktree").and_then(|w| w.as_str()) == Some(worktree.as_str())
                    })
                })
                .cloned();
            data.insert(
                "pr".into(),
                serde_json::json!({"prs": row.into_iter().collect::<Vec<_>>()}),
            );
        }
        Err(e) => {
            data.insert("pr_error".into(), serde_json::Value::String(describe(&e)));
        }
    }
    if matches!(surface, ReviewSurface::Checks) {
        let path = routes::ci_runs(&worktree);
        put(
            &mut data,
            "checks",
            read(&ctx, "checks", "GET", path, None, Budget::Read).await,
        );
    }
    if matches!(surface, ReviewSurface::Queues) {
        let merge = routes::merge_list(&worktree);
        put(
            &mut data,
            "merge",
            read(&ctx, "merge queue", "GET", merge, None, Budget::Read).await,
        );
        put(
            &mut data,
            "issues",
            read(
                &ctx,
                "issues",
                "GET",
                routes::ISSUES.into(),
                None,
                Budget::Read,
            )
            .await,
        );
        let pr_queue = routes::pr_queue(&worktree);
        put(
            &mut data,
            "pr_queue_reply",
            read(
                &ctx,
                "pull request queue",
                "GET",
                pr_queue,
                None,
                Budget::Read,
            )
            .await,
        );
    }
    ctx.sink.send(NetEvent::ReviewData {
        req,
        surface,
        result: Ok(serde_json::Value::Object(data)),
    });
}

pub(super) async fn review_logs(
    ctx: Rc<Ctx>,
    worktree: String,
    run: String,
    job: String,
    req: u64,
) {
    let path = routes::ci_logs(&worktree, &run, &job);
    let result = read(&ctx, "check log", "GET", path, None, Budget::Read)
        .await
        .map_err(|e| describe(&e));
    ctx.sink.send(NetEvent::ReviewData {
        req,
        surface: ReviewSurface::CheckLogs,
        result,
    });
}
