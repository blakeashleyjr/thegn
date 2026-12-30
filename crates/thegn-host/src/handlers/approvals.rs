//! Approvals in the panel (b155 6a): a pinned group inside the existing
//! Notifications section (not a new `Section`). Enter, `y` and `n` open one
//! detail modal (issue, stage, commit, diffstat, worktree, ...) whose items
//! approve or reject; nothing depends on a timer. A request without a trusted
//! description can only be rejected. The panel calls `approvals.resolve` over
//! the UI's local control connection, off-loop. Without a daemon it says
//! "approvals need the daemon".

use termwiz::terminal::TerminalWaker;
use thegn_core::approval_digest::{EffectKind, effect_kind};
use thegn_core::approval_request::{Decision, parse_source_ref};
use thegn_core::notification::{Notification, Priority};
use thegn_core::pipeline_report::{display_cell, display_clip};
use tokio::sync::mpsc::UnboundedSender;

use crate::chrome::FrameModel;
use crate::hydrate::RefreshKind;
use crate::menu::{MenuChoice, MenuItem, MenuKindTag, MenuOverlay};
use crate::panel::sections::notifications::{is_pending_approval, wrap_message};

/// The approver label the panel records.
const APPROVER: &str = "panel";

const UNVERIFIED_LINE: &str =
    "UNVERIFIED: no stored record vouches for this request; it can only be rejected here";
const REFUSE_UNVERIFIED: &str = "approval refused: unverified request; if you trust it, approve \
     from your phone or with `thegn api call approvals.resolve`, or press n to reject";

/// Detail modal columns: the label gutter and the value wrap width.
const LABEL_COLS: usize = 11;
const VALUE_COLS: usize = 60;
/// Most columns of a description the one-line result toast carries.
const TOAST_COLS: usize = 160;

/// The `approvals.resolve` body (pure).
pub(crate) fn resolve_body(
    issue_id: &str,
    stage: &str,
    commit_sha: &str,
    decision: Decision,
) -> serde_json::Value {
    serde_json::json!({
        "issue_id": issue_id,
        "stage": stage,
        "commit_sha": commit_sha,
        "decision": match decision {
            Decision::Approve => "approve",
            Decision::Reject => "reject",
        },
        "approver": APPROVER,
    })
}

/// One approval request as the detail modal shows it. Never carries the
/// notification's own message, which the requester wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApprovalDetail {
    pub source_ref: String,
    pub issue: String,
    pub stage: String,
    pub sha: String,
    /// The trusted description; `None` when the request is unverified.
    pub description: Option<String>,
    /// Still waiting for an answer; an answered request is read-only.
    pub pending: bool,
    pub worktree: String,
    /// What approving would do, read from the shape of the triple. Not who
    /// asked: other callers can raise the same shapes, and no requester is
    /// recorded.
    pub kind: &'static str,
    pub age: String,
    /// Cached branch-vs-base totals of the worktree, as text.
    pub diff: Option<String>,
    /// How long a grant lasts; 0 never expires.
    pub ttl_secs: u64,
}

/// Collect the detail from the frame model alone: this runs on the event
/// loop, so it reads no git and no database. `None` for a non-approval row.
pub(crate) fn approval_detail(
    model: &FrameModel,
    n: &Notification,
    ttl_secs: u64,
) -> Option<ApprovalDetail> {
    let (issue, stage, sha) = parse_source_ref(&n.source_ref)?;
    let kind = match effect_kind(&issue, &stage) {
        EffectKind::RuleArm => "rule arming",
        EffectKind::Proposal => "automation proposal",
        EffectKind::Lane => "lane land",
        EffectKind::Outward => "outward action",
    };
    let diff = model
        .sidebar_rows
        .iter()
        .filter(|row| row.worktree_path.as_deref() == Some(n.worktree_path.as_str()))
        .find_map(|row| row.git.as_ref().and_then(|git| git.branch_diff_text()));
    Some(ApprovalDetail {
        source_ref: n.source_ref.clone(),
        issue,
        stage,
        sha,
        description: model
            .panel
            .approval_descriptions
            .get(&n.source_ref)
            .cloned(),
        pending: is_pending_approval(&model.panel, n),
        worktree: n.worktree_path.clone(),
        kind,
        age: thegn_core::util::age(n.created_at_ms),
        diff,
        ttl_secs,
    })
}

fn ttl_text(secs: u64) -> String {
    if secs == 0 {
        "no expiry".into()
    } else if secs.is_multiple_of(3600) {
        format!("{}h once approved", secs / 3600)
    } else if secs.is_multiple_of(60) {
        format!("{}m once approved", secs / 60)
    } else {
        format!("{secs}s once approved")
    }
}

/// The modal's body rows (pure). Long values wrap instead of being clipped. The
/// description (or the unverified warning) comes first and the least important
/// rows last, because a short screen drops body rows from the end.
pub(crate) fn detail_lines(d: &ApprovalDetail) -> Vec<String> {
    let sha7: String = d.sha.chars().take(7).collect();
    let diffstat = match &d.diff {
        Some(totals) => format!("{totals} (branch vs base, as of now)"),
        None => "unknown".into(),
    };
    let worktree = if d.worktree.is_empty() {
        "unknown".into()
    } else {
        d.worktree.clone()
    };
    let fields: [(&str, String); 9] = [
        ("issue", d.issue.clone()),
        ("stage", d.stage.clone()),
        ("kind", d.kind.into()),
        ("commit", format!("{sha7} {}", d.sha)),
        ("diffstat", diffstat),
        ("worktree", worktree),
        ("age", d.age.clone()),
        ("grant TTL", ttl_text(d.ttl_secs)),
        ("requester", "not recorded".into()),
    ];
    let description = d.description.as_deref().unwrap_or(UNVERIFIED_LINE);
    let mut lines = wrap_message(&display_cell(description), LABEL_COLS + VALUE_COLS);
    for (mut label, value) in fields {
        for part in wrap_message(&display_cell(&value), VALUE_COLS) {
            lines.push(format!("{label:<LABEL_COLS$}{part}"));
            label = "";
        }
    }
    lines
}

/// The detail modal (pure). The cursor starts on cancel so a stray Enter does
/// nothing, and an unverified request has no approve item at all. The answer
/// hotkeys differ from the `y` / `n` that open the modal, so a held or repeated
/// key never answers the request.
pub(crate) fn approval_menu(d: &ApprovalDetail) -> MenuOverlay {
    let trusted = d.description.is_some();
    let title = match (d.pending, trusted) {
        (false, _) => "approval request (no longer pending)",
        (true, true) => "approve or reject?",
        (true, false) => "reject unverified request?",
    };
    let answer = |key: char, label: &str, tag: &'static str| MenuItem {
        key: Some(key),
        label: label.into(),
        note: None,
        choice: MenuChoice::Confirm {
            tag,
            arg: d.source_ref.clone(),
        },
        danger: true,
    };
    let mut items = Vec::new();
    if d.pending {
        if trusted {
            items.push(answer('a', "approve", "approval-approve"));
        }
        items.push(answer('r', "reject", "approval-reject"));
    }
    let cancel = items.len();
    items.push(MenuItem {
        key: Some('c'),
        label: "cancel".into(),
        note: None,
        choice: MenuChoice::Dismiss,
        danger: false,
    });
    MenuOverlay::new_with_default(MenuKindTag::Confirm, title, items, cancel)
        .with_body_lines(detail_lines(d))
}

/// Enter (`pressed` is `None`), `y` or `n` on an approval row: open the detail
/// modal, or refuse `y` on an unverified request.
pub(crate) fn open(
    model: &mut FrameModel,
    active_menu: &mut Option<MenuOverlay>,
    n: &Notification,
    pressed: Option<Decision>,
    ttl_secs: u64,
) {
    let Some(detail) = approval_detail(model, n, ttl_secs) else {
        model.status = "not an approval request".into();
        return;
    };
    if pressed == Some(Decision::Approve) && detail.description.is_none() {
        model.status = REFUSE_UNVERIFIED.into();
        return;
    }
    *active_menu = Some(approval_menu(&detail));
}

/// Re-check a modal pick against the current model, which may have been
/// hydrated while the modal was open. Yields the resolve body and the
/// description for the result toast, or the reason to refuse.
fn admit(
    model: &FrameModel,
    source_ref: &str,
    decision: Decision,
) -> Result<(serde_json::Value, String), &'static str> {
    let pending = model
        .panel
        .notifications
        .iter()
        .any(|n| n.source_ref == source_ref && is_pending_approval(&model.panel, n));
    let Some((issue, stage, sha)) = parse_source_ref(source_ref).filter(|_| pending) else {
        return Err("approval request is no longer pending");
    };
    let description = match model.panel.approval_descriptions.get(source_ref) {
        Some(text) => text.clone(),
        None if decision == Decision::Approve => return Err(REFUSE_UNVERIFIED),
        None => "unverified request".into(),
    };
    Ok((resolve_body(&issue, &stage, &sha, decision), description))
}

/// The modal's approve / reject pick: resolve the request off-loop.
pub(crate) fn resolve(
    model: &mut FrameModel,
    source_ref: &str,
    decision: Decision,
    tx: &UnboundedSender<RefreshKind>,
    waker: &TerminalWaker,
) {
    let (body, description) = match admit(model, source_ref, decision) {
        Ok(admitted) => admitted,
        Err(reason) => {
            model.status = reason.into();
            return;
        }
    };
    let description = display_clip(&description, TOAST_COLS);
    let (tx, waker) = (tx.clone(), waker.clone());
    // Resolve the runtime up front: without one the resolve cannot run, and
    // the user must hear so rather than see the keypress do nothing.
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        tracing::debug!("approval resolve: no tokio runtime");
        model.status = "approval not recorded: no async runtime".into();
        return;
    };
    let admission = crate::sched::spawn_bg(move || {
        let outcome = handle.block_on(async {
            let client = crate::automation_executor::client().await?;
            client
                .call_raw("POST", "/v1/approvals/resolve", Some(body))
                .await
        });
        let message = match outcome {
            Ok(_) => match decision {
                Decision::Approve => format!("approved: {description}"),
                Decision::Reject => format!("rejected: {description}"),
            },
            Err(error) => {
                tracing::debug!(%error, "approval resolve failed");
                if format!("{error:#}").contains("no live daemon") {
                    "approvals need the daemon".to_string()
                } else {
                    format!("approval not recorded: {error:#}")
                }
            }
        };
        // best-effort: consumer gone
        if let Err(error) = tx.send(RefreshKind::Toast {
            message,
            priority: Priority::Notice,
        }) {
            tracing::debug!(%error, "approval refresh send failed");
        }
        // best-effort: consumer gone
        if let Err(error) = tx.send(RefreshKind::Model) {
            tracing::debug!(%error, "approval refresh send failed");
        }
        if let Err(error) = waker.wake() {
            tracing::debug!(%error, "could not wake after approval resolve");
        }
    });
    if admission != crate::sched::Admission::Admitted {
        model.status = "approvals busy; try again".into();
    } else {
        model.status = "resolving approval…".into();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::menu::MenuOutcome;
    use crate::sidebar::{GitGlyphs, RowKind, SidebarRow};
    use termwiz::input::{KeyCode, Modifiers};
    use thegn_core::approval_request::source_ref;
    use thegn_core::notification::NotificationKind;

    const SHA: &str = "4babb0901f2c3d4e5f60718293a4b5c6d7e8f901";
    const WORKTREE: &str = "/repo/worktrees/feat";

    /// A model holding one pending approval, and that approval's row.
    fn fixture(description: Option<&str>) -> (FrameModel, Notification) {
        let n = Notification {
            id: 1,
            kind: NotificationKind::AgentAttention,
            source_ref: source_ref("linear:THE-1", "code", SHA),
            message: "requester-controlled text".into(),
            created_at_ms: 1,
            read: false,
            worktree_path: WORKTREE.into(),
        };
        let mut row = SidebarRow::base(RowKind::Worktree, 1, "feat", "app");
        row.worktree_path = Some(WORKTREE.into());
        row.git = Some(GitGlyphs {
            branch_diff: Some(Default::default()),
            ..Default::default()
        });
        let mut model = FrameModel {
            sidebar_rows: vec![row],
            ..Default::default()
        };
        model.panel.notifications = vec![n.clone()];
        model
            .panel
            .pending_approval_refs
            .insert(n.source_ref.clone());
        if let Some(text) = description {
            model
                .panel
                .approval_descriptions
                .insert(n.source_ref.clone(), text.into());
        }
        (model, n)
    }

    fn detail() -> ApprovalDetail {
        ApprovalDetail {
            source_ref: source_ref("linear:THE-1", "code", SHA),
            issue: "linear:THE-1".into(),
            stage: "code".into(),
            sha: SHA.into(),
            description: Some("land linear:THE-1 after stage code @ 4babb09".into()),
            pending: true,
            worktree: WORKTREE.into(),
            kind: "lane land",
            age: "5m".into(),
            diff: Some("+310 -84".into()),
            ttl_secs: 3600,
        }
    }

    fn tags(menu: &MenuOverlay) -> Vec<&'static str> {
        menu.items()
            .iter()
            .filter_map(|item| match &item.choice {
                MenuChoice::Confirm { tag, .. } => Some(*tag),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn resolve_body_names_the_triple_decision_and_panel_approver() {
        let b = resolve_body("linear:THE-1", "code", "abcdef1", Decision::Approve);
        assert_eq!(b["issue_id"], "linear:THE-1");
        assert_eq!(b["stage"], "code");
        assert_eq!(b["commit_sha"], "abcdef1");
        assert_eq!(b["decision"], "approve");
        assert_eq!(b["approver"], "panel");
        assert_eq!(
            resolve_body("a:b", "s", "abcdef1", Decision::Reject)["decision"],
            "reject"
        );
    }

    #[test]
    fn detail_lines_snapshot() {
        assert_eq!(
            detail_lines(&detail()),
            [
                "land linear:THE-1 after stage code @ 4babb09",
                "issue      linear:THE-1",
                "stage      code",
                "kind       lane land",
                "commit     4babb09 4babb0901f2c3d4e5f60718293a4b5c6d7e8f901",
                "diffstat   +310 -84 (branch vs base, as of now)",
                "worktree   /repo/worktrees/feat",
                "age        5m",
                "grant TTL  1h once approved",
                "requester  not recorded",
            ]
        );
    }

    #[test]
    fn detail_lines_unverified_shows_warning_and_unknowns() {
        let lines = detail_lines(&ApprovalDetail {
            description: None,
            worktree: String::new(),
            diff: None,
            ttl_secs: 0,
            ..detail()
        });
        for expected in [
            "diffstat   unknown",
            "worktree   unknown",
            "grant TTL  no expiry",
        ] {
            assert!(lines.iter().any(|line| line == expected), "{lines:?}");
        }
        assert!(lines.join(" ").starts_with(UNVERIFIED_LINE), "{lines:?}");
    }

    #[test]
    fn detail_lines_wrap_long_values_and_strip_controls() {
        let lines = detail_lines(&ApprovalDetail {
            description: Some("word ".repeat(40)),
            worktree: format!("/repo/\x1b{}", "w".repeat(150)),
            ..detail()
        });
        assert!(
            lines
                .iter()
                .all(|line| line.chars().count() <= LABEL_COLS + VALUE_COLS),
            "{lines:?}"
        );
        let text = lines.concat();
        assert!(!text.contains('\x1b'), "{text:?}");
        assert_eq!(text.matches("word").count(), 40, "{lines:?}");
    }

    #[test]
    fn detail_comes_from_the_model_and_never_shows_the_message() {
        let (model, n) = fixture(Some("land it"));
        let d = approval_detail(&model, &n, 60).expect("approval row");
        assert_eq!(d.diff.as_deref(), Some("+0 -0"));
        assert_eq!(d.kind, "lane land");
        assert!(d.pending);
        let text = detail_lines(&d).join("\n");
        assert!(text.contains("land it"), "{text}");
        assert!(!text.contains("requester-controlled"), "{text}");
    }

    #[test]
    fn y_on_unverified_row_is_refused_with_reason() {
        let (mut model, n) = fixture(None);
        let mut menu = None;
        open(&mut model, &mut menu, &n, Some(Decision::Approve), 3600);
        assert!(menu.is_none());
        assert_eq!(model.status, REFUSE_UNVERIFIED);
    }

    #[test]
    fn unverified_row_opens_a_reject_only_menu() {
        for pressed in [Some(Decision::Reject), None] {
            let (mut model, n) = fixture(None);
            let mut menu = None;
            open(&mut model, &mut menu, &n, pressed, 3600);
            assert_eq!(tags(&menu.expect("menu opens")), ["approval-reject"]);
        }
    }

    #[test]
    fn y_on_verified_row_opens_modal_defaulting_to_cancel() {
        let (mut model, n) = fixture(Some("land it"));
        // A repeated press only reopens the modal: no press count or time
        // window ever answers the request.
        for _ in 0..2 {
            let mut menu = None;
            open(&mut model, &mut menu, &n, Some(Decision::Approve), 3600);
            let menu = menu.expect("menu opens");
            assert_eq!(tags(&menu), ["approval-approve", "approval-reject"]);
            assert_eq!(menu.items()[menu.selected()].choice, MenuChoice::Dismiss);
        }
    }

    #[test]
    fn detail_names_the_kind_but_never_a_requester() {
        let (model, mut n) = fixture(None);
        for (issue, stage, kind) in [
            ("outward:linear:THE-1", "issues.comment", "outward action"),
            ("rule:lead:x", "arm", "rule arming"),
            ("linear:THE-1", "start.code", "automation proposal"),
        ] {
            n.source_ref = source_ref(issue, stage, SHA);
            let d = approval_detail(&model, &n, 60).expect("approval row");
            assert_eq!(d.kind, kind);
            let lines = detail_lines(&d);
            assert!(
                lines.iter().any(|line| line == "requester  not recorded"),
                "{lines:?}"
            );
        }
    }

    #[test]
    fn repeating_the_opening_key_never_answers() {
        for (pressed, key) in [(Decision::Approve, 'y'), (Decision::Reject, 'n')] {
            let (mut model, n) = fixture(Some("land it"));
            let mut menu = None;
            open(&mut model, &mut menu, &n, Some(pressed), 3600);
            assert_eq!(
                menu.expect("menu opens")
                    .handle_key(&KeyCode::Char(key), Modifiers::NONE),
                MenuOutcome::Pending
            );
        }
    }

    #[test]
    fn answered_request_is_read_only() {
        let (mut model, n) = fixture(Some("land it"));
        model.panel.pending_approval_refs.clear();
        let mut menu = None;
        open(&mut model, &mut menu, &n, None, 3600);
        assert!(tags(&menu.expect("menu opens")).is_empty());
        assert_eq!(
            admit(&model, &n.source_ref, Decision::Approve),
            Err("approval request is no longer pending")
        );
    }

    #[test]
    fn admit_refuses_approve_without_description() {
        let (mut model, n) = fixture(Some("land it"));
        assert!(admit(&model, &n.source_ref, Decision::Approve).is_ok());
        // A hydration dropped the trusted record while the modal was open.
        model.panel.approval_descriptions.clear();
        assert_eq!(
            admit(&model, &n.source_ref, Decision::Approve),
            Err(REFUSE_UNVERIFIED)
        );
        assert!(admit(&model, &n.source_ref, Decision::Reject).is_ok());
    }
}
