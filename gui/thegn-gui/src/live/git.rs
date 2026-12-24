//! The git and review requests of the live driver.
//!
//! Each runs as its own task (spawned from [`super::run`]'s command loop), so
//! a slow git operation or a four-request queues fetch never holds up a
//! pane's keystrokes or resizes, and each answers with the `req` it was sent
//! under: the app applies a reply only while it is the latest of its kind
//! ([`crate::app::reqs`]).

use std::rc::Rc;

use thegn_client::ClientError;
use thegn_client::api::{self, ApiRequest};
use thegn_proto::control_dto::{
    CiCancelReq, CiLogsQuery, CiRerunReq, CiRerunScope, CiRunsQuery, CiTriggerReq, CommitBody,
    GitDiffAgainst, GitDiffQuery, GitDiffReply, GitDiscardFile, GitDiscardReq, GitStageHunk,
    GitStageLinesReq, GitStageTarget, GitSyncOp, GitSyncReq, GitUnstageReq, IssuesQuery,
    PrQueueQuery, StageBody, WorktreeQuery,
};

use super::Ctx;
use super::calls::{Budget, once_typed, read_typed};
use crate::net::fault::describe;
use crate::net::{CiOp, MutationError, NetEvent, ReviewSurface};

/// `git.diff`: the file list of `worktree`, or one file's hunks when `path` is
/// given.
fn git_diff(
    worktree: String,
    path: Option<String>,
    against: Option<GitDiffAgainst>,
    offset: usize,
) -> Result<ApiRequest<GitDiffReply>, ClientError> {
    api::git_diff(&GitDiffQuery {
        worktree,
        path,
        against,
        offset,
        ..Default::default()
    })
}

pub(super) async fn diff_list(ctx: Rc<Ctx>, worktree: String, offset: usize, req: u64) {
    // Untyped: a daemon that predates `diff_id` leaves it out.
    let request = git_diff(worktree, None, None, offset).map(ApiRequest::untyped);
    let result = read_typed(&ctx, "diff", request, Budget::Read)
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
    let request = git_diff(worktree, None, Some(against), offset);
    let result = read_typed(&ctx, "diff", request, Budget::Read)
        .await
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
    // Untyped, like the listing: only the file body is read.
    let request = git_diff(worktree, Some(path), None, offset).map(ApiRequest::untyped);
    let result = read_typed(&ctx, "diff", request, Budget::Read)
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
    let request = git_diff(worktree, Some(path), Some(against), offset);
    let result = read_typed(&ctx, "diff", request, Budget::Read)
        .await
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
    // Untyped, here and below: git already changed, so a reply of another shape
    // is a vaguer message, never a failure.
    let request = api::git_stage_lines(&GitStageLinesReq {
        worktree,
        path,
        target,
        diff_id,
        hunks,
    })
    .map(ApiRequest::untyped);
    let result = once_typed(&ctx, request, Budget::Git)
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
    let request = api::git_unstage(&GitUnstageReq {
        worktree,
        paths,
        all,
    })
    .map(ApiRequest::untyped);
    let result = once_typed(&ctx, request, Budget::Git)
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

pub(super) async fn discard(ctx: Rc<Ctx>, worktree: String, files: Vec<GitDiscardFile>, req: u64) {
    let request = api::git_discard(&GitDiscardReq {
        worktree,
        files,
        confirm: "discard".into(),
    });
    let result = once_typed(&ctx, request, Budget::Git)
        .await
        .map_err(|e| MutationError::from_client(&e));
    ctx.chrome.refresh(&ctx);
    ctx.sink.send(NetEvent::GitDiscardResult { req, result });
}

/// `POST /v1/ci/rerun` or `/v1/ci/cancel`, and the answer as a line for a toast.
pub(super) async fn ci_rerun(
    ctx: Rc<Ctx>,
    worktree: String,
    run_id: String,
    scope: CiRerunScope,
    req: u64,
) {
    let op = match scope {
        CiRerunScope::All => CiOp::RerunAll,
        CiRerunScope::Failed => CiOp::RerunFailed,
        CiRerunScope::FailedOrCanceled => CiOp::RerunFailedOrCancelled,
    };
    let request = api::ci_rerun(&CiRerunReq {
        worktree,
        run_id: run_id.clone(),
        scope,
    });
    let result = once_typed(&ctx, request, Budget::Slow)
        .await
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
    let request = api::ci_cancel(&CiCancelReq {
        worktree,
        run_id: run_id.clone(),
    });
    let result = once_typed(&ctx, request, Budget::Slow)
        .await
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
    let request = api::ci_trigger(&CiTriggerReq {
        worktree,
        workflow: workflow.clone(),
        inputs,
    });
    let result = once_typed(&ctx, request, Budget::Slow)
        .await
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
    let count = paths.len();
    let request = api::git_stage(&StageBody { worktree, paths });
    let result = once_typed(&ctx, request, Budget::Git)
        .await
        .map(|_| format!("staged {count} file(s)"))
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
    let request = api::git_commit(&CommitBody {
        worktree,
        message,
        expected_index_tree,
    });
    let result = once_typed(&ctx, request, Budget::Git)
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
    let request = api::git_sync(&GitSyncReq { worktree, op }).map(ApiRequest::untyped);
    let result = once_typed(&ctx, request, Budget::Git)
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
    match read_typed(&ctx, "pull request", api::pr_status(&()), Budget::Read).await {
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
        let runs = api::ci_runs(&CiRunsQuery {
            worktree: worktree.clone(),
            limit: Some(100),
        })
        .map(ApiRequest::untyped);
        put(
            &mut data,
            "checks",
            read_typed(&ctx, "checks", runs, Budget::Read).await,
        );
    }
    if matches!(surface, ReviewSurface::Queues) {
        let merge = api::merge_list(&WorktreeQuery {
            worktree: worktree.clone(),
        });
        put(
            &mut data,
            "merge",
            read_typed(&ctx, "merge queue", merge, Budget::Read).await,
        );
        let issues = api::issues_list(&IssuesQuery::default());
        put(
            &mut data,
            "issues",
            read_typed(&ctx, "issues", issues, Budget::Read).await,
        );
        let pr_queue =
            api::pr_queue_list(&PrQueueQuery { repo: worktree }).map(ApiRequest::untyped);
        put(
            &mut data,
            "pr_queue_reply",
            read_typed(&ctx, "pull request queue", pr_queue, Budget::Read).await,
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
    let request = api::ci_logs(&CiLogsQuery {
        worktree,
        run,
        job,
        tail_lines: Some(2000),
    })
    .map(ApiRequest::untyped);
    let result = read_typed(&ctx, "check log", request, Budget::Read)
        .await
        .map_err(|e| describe(&e));
    ctx.sink.send(NetEvent::ReviewData {
        req,
        surface: ReviewSurface::CheckLogs,
        result,
    });
}
