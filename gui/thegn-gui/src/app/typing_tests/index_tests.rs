//! The git index controls, CI controls, panel staging and links, through the
//! app's front door: what is sent, when it is refused, and what the user is
//! told. Everything here runs against a scripted daemon (the test answers the
//! requests the app emits), so the order of events is the test's to choose.

use thegn_proto::control_dto::{
    CiControlCaps, CiRerunScope, GitDiffAgainst, GitDiffFileBody, GitDiffHunk, GitDiffLine,
    GitDiffLineKind, GitDiscardReply, GitDiscardSkipped, GitStageTarget,
};

use super::*;
use crate::app::dialog::Focus as DialogFocus;
use crate::app::panel_focus::PanelItem;
use crate::net::{CiOp, GitStatus, MutationError, PanelPart, PanelSection, ViewBody};
use crate::surfaces::checks::CiButton;

const ID1: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const ID2: &str = "2222222222222222222222222222222222222222222222222222222222222222";

fn body(path: &str) -> GitDiffFileBody {
    let line = |kind, text: &str| GitDiffLine {
        kind,
        text: text.into(),
        old_lineno: None,
        new_lineno: None,
    };
    GitDiffFileBody {
        path: path.into(),
        blob: format!("blob-{path}"),
        total_hunks: 2,
        next_offset: None,
        hunks: vec![
            GitDiffHunk {
                header: "@@ -1,3 +1,4 @@".into(),
                truncated: false,
                lines: vec![
                    line(GitDiffLineKind::Context, "one"),
                    line(GitDiffLineKind::Del, "two"),
                    line(GitDiffLineKind::Add, "TWO"),
                    line(GitDiffLineKind::Add, "three"),
                    line(GitDiffLineKind::Context, "four"),
                ],
            },
            GitDiffHunk {
                header: "@@ -20,2 +21,2 @@".into(),
                truncated: false,
                lines: vec![line(GitDiffLineKind::Add, "tail")],
            },
        ],
    }
}

/// Answer every read the app emitted (a list, then the first file's hunks under
/// `diff_id`) until it has nothing left to ask.
fn answer_reads(a: &mut App, mut fx: Vec<Effect>, diff_id: &str) {
    for _ in 0..6 {
        let mut next = Vec::new();
        for e in &fx {
            let Effect::Net(cmd) = e else { continue };
            match cmd {
                NetCmd::GitDiffListAgainst { req, .. } | NetCmd::GitDiffList { req, .. } => {
                    next.extend(a.update(UiEvent::Net(NetEvent::GitDiffList {
                        req: *req,
                        result: Ok(reply(&["a.rs", "b.rs"])),
                    })));
                }
                NetCmd::GitDiffFileAgainst { req, path, .. } => {
                    next.extend(a.update(UiEvent::Net(NetEvent::GitDiffFileFingerprint {
                        req: *req,
                        result: Ok((diff_id.into(), body(path))),
                    })));
                }
                _ => {}
            }
        }
        if next.is_empty() {
            return;
        }
        fx = next;
    }
}

/// The diff open on the Unstaged view of `a.rs`, its hunks read under `ID1`,
/// the diff (not the editor) holding the keyboard.
fn unstaged_app() -> App {
    let mut a = app();
    let wt = a.panel_worktree().expect("demo selection");
    let mut data = demo::panel_for("/home/demo/code/thegn/merry-stream");
    // A discard from the diff is limited to a file the panel lists as
    // unstaged-only (` M`), at the content id the diff list carries.
    if let Ok(rows) = &mut data.git {
        rows.push(crate::net::GitFile {
            code: " M".into(),
            path: "a.rs".into(),
            blob: "blob-a.rs".into(),
        });
    }
    a.update(UiEvent::Net(NetEvent::panel(wt, data)));
    let fx = act(&mut a, UiAction::ShowDiff);
    answer_reads(&mut a, fx, ID1);
    feed(&mut a, &chord(Key::Char('g'), Mods::CTRL));
    assert_eq!(diff(&a).focus, DiffFocus::Diff);
    let fx = feed(&mut a, &letter('2'));
    answer_reads(&mut a, fx, ID1);
    assert_eq!(diff(&a).against, GitDiffAgainst::Index);
    assert_eq!(diff(&a).diff_id, ID1);
    a
}

/// A hunk or line staging request, as it was sent.
struct Sent {
    req: u64,
    target: GitStageTarget,
    id: String,
    lines: Vec<[usize; 2]>,
    hunk: usize,
}

fn stage_lines(fx: &[Effect]) -> Option<Sent> {
    nets(fx).into_iter().find_map(|c| match c {
        NetCmd::GitStageLines {
            req,
            target,
            diff_id,
            hunks,
            ..
        } => Some(Sent {
            req: *req,
            target: *target,
            id: diff_id.clone(),
            lines: hunks[0].lines.clone().unwrap_or_default(),
            hunk: hunks[0].index,
        }),
        _ => None,
    })
}

fn precondition(detail: &str) -> MutationError {
    MutationError {
        code: Some("failed_precondition".into()),
        message: detail.into(),
    }
}

// ---- the three views ------------------------------------------------------------------

#[test]
fn the_views_are_labelled_by_what_they_compare_and_the_commit_preview_is_always_the_index() {
    let mut a = unstaged_app();
    let staged = a.staged_for(&diff(&a).worktree).unwrap();
    assert_eq!(
        staged,
        ["gui/thegn-gui/src/app.rs", "gui/thegn-gui/src/layout.rs"],
        "what the panel lists in the index column"
    );
    for (key, against) in [
        ('1', GitDiffAgainst::Base),
        ('2', GitDiffAgainst::Index),
        ('3', GitDiffAgainst::Head),
    ] {
        let fx = feed(&mut a, &letter(key));
        assert_eq!(diff(&a).against, against);
        // A switch reads the list again for that comparison.
        assert!(
            nets(&fx).iter().any(
                |c| matches!(c, NetCmd::GitDiffListAgainst { against: got, .. } if *got == against)
            ),
            "{key}: {fx:?}"
        );
        answer_reads(&mut a, fx, ID1);
        // The preview below the editor does not move with the view.
        assert_eq!(a.staged_for(&diff(&a).worktree).unwrap(), staged, "{key}");
        let labels: Vec<String> = a
            .with_diff(|s, env| {
                crate::surfaces::diff_bar::views(s, env)
                    .into_iter()
                    .filter(|i| i.selected)
                    .map(|i| i.label)
                    .collect()
            })
            .unwrap();
        assert_eq!(
            labels,
            [match against {
                GitDiffAgainst::Base => "Branch",
                GitDiffAgainst::Index => "Unstaged",
                GitDiffAgainst::Head => "Staged",
            }]
        );
    }
}

// ---- hunk and line staging ------------------------------------------------------------

#[test]
fn a_hunk_is_staged_under_the_files_fingerprint_which_is_replaced_before_the_next_stage() {
    let mut a = unstaged_app();
    let fx = feed(&mut a, &letter('s'));
    let Sent {
        req,
        target,
        id,
        lines,
        hunk,
    } = stage_lines(&fx).expect("s stages the hunk");
    assert_eq!(
        (target, id.as_str(), lines.is_empty(), hunk),
        (GitStageTarget::Unstaged, ID1, true, 0),
        "the whole first hunk under the fingerprint the diff was read with"
    );
    // One at a time: nothing goes out while it is in flight.
    let again = feed(&mut a, &letter('s'));
    assert!(stage_lines(&again).is_none(), "{again:?}");
    assert!(said(&a, "in progress"));
    // The daemon's answer reloads the list; the old fingerprint is gone, so no
    // stage can be built on it while the new diff is on its way.
    let after = a.update(UiEvent::Net(NetEvent::GitResult {
        req,
        operation: "stage hunk".into(),
        result: Ok("2 line changes".into()),
    }));
    assert_eq!(diff(&a).diff_id, "", "cleared with the reload");
    assert!(diff(&a).busy.is_none() && a.surfaces.git_busy.is_none());
    let early = feed(&mut a, &letter('s'));
    assert!(
        stage_lines(&early).is_none(),
        "no fingerprint yet: {early:?}"
    );
    answer_reads(&mut a, after, ID2);
    assert_eq!(
        diff(&a).diff_id,
        ID2,
        "the new diff's fingerprint replaces it"
    );
    let next = feed(&mut a, &letter('s'));
    assert_eq!(stage_lines(&next).map(|s| s.id).as_deref(), Some(ID2));
}

#[test]
fn lines_are_selected_by_keyboard_and_by_mouse_and_staged_as_one_range() {
    let mut a = unstaged_app();
    // Keyboard: Shift+Down three times from nothing is rows 1 to 3.
    for _ in 0..3 {
        feed(&mut a, &chord(Key::Down, Mods::SHIFT));
    }
    assert_eq!(diff(&a).selection(), Some((1, 3)));
    let fx = feed(&mut a, &letter('s'));
    let sent = stage_lines(&fx).expect("s stages the selected lines");
    let req = sent.req;
    assert_eq!(sent.lines, [[1, 3]]);
    a.update(UiEvent::Net(NetEvent::GitResult {
        req,
        operation: "stage lines".into(),
        result: Ok("2 line changes".into()),
    }));
    // Mouse: a click selects one row, Shift+click extends from it.
    let mut a = unstaged_app();
    let mut fx = Vec::new();
    a.surface_click(crate::surfaces::SurfaceHit::Link(1), &mut fx);
    assert_eq!(diff(&a).selection(), Some((2, 2)));
    a.set_mods(Mods::SHIFT);
    a.surface_click(crate::surfaces::SurfaceHit::Link(3), &mut fx);
    a.set_mods(Mods::NONE);
    assert_eq!(diff(&a).selection(), Some((2, 4)));
    let fx = feed(&mut a, &letter('s'));
    assert_eq!(stage_lines(&fx).map(|s| s.lines), Some(vec![[2, 4]]));
    // Esc drops the selection first and only then leaves.
    feed(&mut a, &chord(Key::Escape, Mods::NONE));
    assert!(a.overlay().is_some() && diff(&a).selection().is_none());
    feed(&mut a, &chord(Key::Escape, Mods::NONE));
    assert!(a.overlay().is_none());
}

#[test]
fn the_staged_view_unstages_what_the_unstaged_view_stages() {
    let mut a = unstaged_app();
    let fx = feed(&mut a, &letter('3'));
    answer_reads(&mut a, fx, ID1);
    feed(&mut a, &chord(Key::Down, Mods::SHIFT));
    let fx = feed(&mut a, &letter('s'));
    let sent = stage_lines(&fx).expect("lines");
    assert_eq!(sent.target, GitStageTarget::Staged);
    assert_eq!(sent.lines, [[1, 1]]);
    // The branch view stages no part of a file, and says so.
    let mut b = unstaged_app();
    let fx = feed(&mut b, &letter('1'));
    answer_reads(&mut b, fx, ID1);
    let fx = feed(&mut b, &letter('s'));
    assert!(stage_lines(&fx).is_none());
    assert!(
        nets(&fx)
            .iter()
            .any(|c| matches!(c, NetCmd::GitStage { .. })),
        "in the branch view `s` stages the whole file the way the button does"
    );
}

#[test]
fn a_stale_fingerprint_refusal_reloads_in_place_and_says_so() {
    let mut a = unstaged_app();
    let fx = feed(&mut a, &chord(Key::Down, Mods::NONE));
    assert_eq!(diff(&a).selected, 1, "the second file");
    answer_reads(&mut a, fx, ID1);
    feed(&mut a, &chord(Key::PageDown, Mods::NONE));
    assert_eq!(diff(&a).hunk_selected, 1);
    let fx = feed(&mut a, &letter('s'));
    let req = stage_lines(&fx)
        .expect("staging the second hunk of b.rs")
        .req;
    let reload = a.update(UiEvent::Net(NetEvent::GitResult {
        req,
        operation: "stage hunk".into(),
        result: Err(precondition(
            "diff_id no longer matches the current file diff",
        )),
    }));
    assert!(said(&a, "nothing was staged"));
    assert!(said(&a, "reloaded"));
    assert!(
        nets(&reload)
            .iter()
            .any(|c| matches!(c, NetCmd::GitDiffListAgainst { .. })),
        "the diff is read again"
    );
    assert!(diff(&a).restore.is_some(), "the place is remembered");
    answer_reads(&mut a, reload, ID2);
    // Back on b.rs and the hunk the user was on, under the new fingerprint.
    assert_eq!(diff(&a).selected, 1, "not sent back to the first file");
    assert_eq!(diff(&a).hunk_selected, 1);
    assert_eq!(diff(&a).diff_id, ID2);
    assert!(diff(&a).restore.is_none());
}

#[test]
fn a_fully_staged_file_is_gone_from_the_unstaged_list_once_the_reload_answers() {
    let mut a = unstaged_app();
    assert_eq!(
        diff(&a)
            .files
            .iter()
            .map(|f| f.path.as_str())
            .collect::<Vec<_>>(),
        ["a.rs", "b.rs"]
    );
    let fx = feed(&mut a, &letter('s'));
    let req = stage_lines(&fx).expect("stage the hunk").req;
    let reload = a.update(UiEvent::Net(NetEvent::GitResult {
        req,
        operation: "stage hunk".into(),
        result: Ok("a.rs: 2 line changes".into()),
    }));
    let list_req = nets(&reload)
        .into_iter()
        .find_map(|c| match c {
            NetCmd::GitDiffListAgainst { req, against, .. } => {
                assert_eq!(
                    *against,
                    GitDiffAgainst::Index,
                    "the same view is read again"
                );
                Some(*req)
            }
            _ => None,
        })
        .expect("the unstaged list is read again");
    // The daemon's refreshed `git.diff against=index` no longer has a.rs: the
    // list is replaced, not merged, so the staged file leaves it.
    let mut only_b = reply(&["b.rs"]);
    only_b.diff_id = "refreshed".into();
    let next = a.update(UiEvent::Net(NetEvent::GitDiffList {
        req: list_req,
        result: Ok(only_b),
    }));
    assert_eq!(
        diff(&a)
            .files
            .iter()
            .map(|f| f.path.as_str())
            .collect::<Vec<_>>(),
        ["b.rs"],
        "a.rs is gone"
    );
    assert_eq!(diff(&a).selected, 0, "the selection lands on what is left");
    assert!(
        nets(&next).iter().any(|c| matches!(c,
            NetCmd::GitDiffFileAgainst { path, .. } if path == "b.rs")),
        "and its hunks are read"
    );
}

// ---- discard ---------------------------------------------------------------------------

fn discards(fx: &[Effect]) -> Vec<(String, String, bool)> {
    nets(fx)
        .into_iter()
        .filter_map(|c| match c {
            NetCmd::GitDiscard { files, .. } => Some(
                files
                    .iter()
                    .map(|f| (f.path.clone(), f.expected_blob.clone(), f.untracked))
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        })
        .flatten()
        .collect()
}

#[test]
fn discard_asks_first_names_the_file_defaults_to_cancel_and_sends_the_blob_it_was_shown() {
    let mut a = unstaged_app();
    let fx = feed(&mut a, &letter('d'));
    assert!(discards(&fx).is_empty(), "the key only asks: {fx:?}");
    let d = a.dialog.as_ref().expect("the confirmation");
    assert!(matches!(d.purpose, Purpose::DiscardFiles { .. }));
    let text = d.lines.join("\n");
    assert!(
        text.contains("a.rs") && text.contains("cannot be undone"),
        "{text}"
    );
    assert_eq!(
        (d.buttons[0].label.as_str(), d.focus),
        ("Cancel", DialogFocus::Button(0))
    );
    // Enter on a fresh dialog discards nothing.
    let fx = feed(&mut a, &chord(Key::Enter, Mods::NONE));
    assert!(discards(&fx).is_empty() && a.dialog.is_none(), "{fx:?}");
    // The destructive button, reached on purpose, sends it with the blob.
    feed(&mut a, &letter('d'));
    feed(&mut a, &chord(Key::Tab, Mods::NONE));
    assert_eq!(a.dialog.as_ref().unwrap().focus, DialogFocus::Button(1));
    let fx = feed(&mut a, &chord(Key::Enter, Mods::NONE));
    assert_eq!(discards(&fx), [("a.rs".into(), "blob-a.rs".into(), false)]);
    let req = nets(&fx)
        .into_iter()
        .find_map(|c| match c {
            NetCmd::GitDiscard { req, .. } => Some(*req),
            _ => None,
        })
        .unwrap();
    assert!(a.dialog.as_ref().unwrap().busy.is_some());
    // A second Enter cannot send it twice.
    let again = feed(&mut a, &chord(Key::Enter, Mods::NONE));
    assert!(discards(&again).is_empty());
    // The daemon left a file alone: the reason is shown, the list reloads.
    let fx = a.update(UiEvent::Net(NetEvent::GitDiscardResult {
        req,
        result: Ok(GitDiscardReply {
            discarded: 0,
            skipped: vec![GitDiscardSkipped {
                path: "a.rs".into(),
                reason: "content changed since review".into(),
            }],
        }),
    }));
    let d = a.dialog.as_ref().expect("the report");
    assert!(matches!(d.purpose, Purpose::DiscardReport));
    assert!(
        d.lines
            .join("\n")
            .contains("a.rs: content changed since review")
    );
    assert!(
        nets(&fx)
            .iter()
            .any(|c| matches!(c, NetCmd::GitDiffListAgainst { .. }))
    );
    assert!(a.surfaces.git_busy.is_none());
}

#[test]
fn discard_is_off_in_the_wrong_view_when_busy_when_stale_and_without_the_feature() {
    // The staged and branch views do not discard worktree changes.
    for key in ['3', '1'] {
        let mut a = unstaged_app();
        let fx = feed(&mut a, &letter(key));
        answer_reads(&mut a, fx, ID1);
        feed(&mut a, &letter('d'));
        assert!(a.dialog.is_none(), "{key}");
        assert!(
            a.with_diff(|s, env| crate::surfaces::diff_bar::item(
                s,
                env,
                crate::surfaces::diff_bar::code::DISCARD
            ))
            .flatten()
            .is_some_and(|i| !i.enabled && i.reason.is_some())
        );
    }
    // A file the daemon gave no blob for is not offered.
    let mut a = unstaged_app();
    if let Some(Overlay::Diff(s)) = a.surfaces.overlay.as_mut() {
        s.files[0].blob.clear();
    }
    feed(&mut a, &letter('d'));
    assert!(a.dialog.is_none());
    assert!(said(&a, "content id"));
    // Busy: a stage in flight holds the discard back.
    let mut a = unstaged_app();
    feed(&mut a, &letter('s'));
    feed(&mut a, &letter('d'));
    assert!(a.dialog.is_none());
    // No feature: nothing.
    let mut a = unstaged_app();
    let mut f = a.daemon_features;
    f.git_index_v1 = false;
    a.update(UiEvent::Net(NetEvent::Features(f)));
    feed(&mut a, &letter('d'));
    assert!(a.dialog.is_none());
}

#[test]
fn a_stale_panel_turns_every_staging_control_off() {
    let mut a = unstaged_app();
    let wt = diff(&a).worktree.clone();
    a.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Panel {
            worktree: wt,
            section: PanelSection::Git,
        },
        epoch: 1,
        rev: 1,
        stale: Some(true),
        stale_since_ms: Some(1),
        body: ViewBody::Panel(PanelPart::Git(Ok(GitStatus::default()))),
    }));
    for key in ['s', 'f', 'd'] {
        let fx = feed(&mut a, &letter(key));
        assert!(
            nets(&fx).is_empty() && a.dialog.is_none(),
            "{key}: stale data sends nothing: {fx:?}"
        );
    }
}

#[test]
fn a_refusal_is_typed_not_matched_on_its_words() {
    let a = precondition("anything at all");
    assert!(a.is_precondition() && !a.is_unimplemented());
    let b = MutationError {
        code: Some("unimplemented".into()),
        message: "stale diff_id".into(),
    };
    assert!(
        b.is_unimplemented() && !b.is_precondition(),
        "the words do not decide"
    );
    assert!(!MutationError::from("stale diff_id failed_precondition").is_precondition());
}

// ---- the panel's Changes section --------------------------------------------------------

fn focus_file(a: &mut App, n: u16) {
    act(a, UiAction::FocusPanel);
    let at = a
        .panel_items()
        .iter()
        .position(|i| *i == PanelItem::File(n))
        .expect("the file is listed");
    for _ in 0..at {
        feed(a, &letter('j'));
    }
    assert_eq!(a.panel_focus_item(), Some(PanelItem::File(n)));
}

fn only_net(fx: &[Effect]) -> Option<&NetCmd> {
    let n = nets(fx);
    (n.len() == 1).then(|| n[0])
}

#[test]
fn the_panel_stages_unstages_and_discards_the_focused_file_by_key() {
    // File 1 is " M" (unstaged only), file 0 is "M " (staged only).
    let mut a = panel_app();
    focus_file(&mut a, 1);
    let fx = feed(&mut a, &letter('s'));
    assert!(matches!(
        only_net(&fx),
        Some(NetCmd::GitStage { paths, staged: true, .. }) if paths == &["gui/thegn-gui/src/view.rs"]
    ));
    // The unstaged-only file has nothing to unstage: no request, and the user is told.
    let mut a = panel_app();
    focus_file(&mut a, 1);
    let fx = feed(&mut a, &letter('u'));
    assert!(nets(&fx).is_empty() && said(&a, "nothing staged"), "{fx:?}");
    // The staged-only file unstages.
    let mut a = panel_app();
    focus_file(&mut a, 0);
    let fx = feed(&mut a, &letter('u'));
    assert!(matches!(
        only_net(&fx),
        Some(NetCmd::GitUnstage { paths, all: false, .. }) if paths == &["gui/thegn-gui/src/app.rs"]
    ));
    // And has no worktree change to discard.
    let mut a = panel_app();
    focus_file(&mut a, 0);
    feed(&mut a, &letter('d'));
    assert!(a.dialog.is_none() && said(&a, "rollback is limited"));
    // Discard on a changed file asks first, with the blob the panel listed.
    let mut a = panel_app();
    focus_file(&mut a, 1);
    let fx = feed(&mut a, &letter('d'));
    assert!(discards(&fx).is_empty(), "only asks");
    let Purpose::DiscardFiles { files, .. } = &a.dialog.as_ref().expect("dialog").purpose else {
        panic!("not a discard dialog")
    };
    assert_eq!(
        (
            files[0].path.as_str(),
            files[0].blob.as_str(),
            files[0].untracked
        ),
        (
            "gui/thegn-gui/src/view.rs",
            "demo-blob-gui/thegn-gui/src/view.rs",
            false
        )
    );
    // An untracked file is named as one that will be deleted.
    let mut a = panel_app();
    focus_file(&mut a, 3);
    feed(&mut a, &letter('d'));
    assert!(
        a.dialog
            .as_ref()
            .unwrap()
            .lines
            .join("\n")
            .contains("it will be deleted")
    );
    // On a button instead of a file the keys say what they act on.
    let mut a = panel_app();
    act(&mut a, UiAction::FocusPanel);
    let fx = feed(&mut a, &letter('s'));
    assert!(nets(&fx).is_empty() && said(&a, "changed file"));
}

#[test]
fn rollback_opens_the_unstaged_diff_for_single_file_review() {
    let mut a = panel_app();
    let fx = act(&mut a, UiAction::Rollback);
    assert!(matches!(
        only_net(&fx),
        Some(NetCmd::GitDiffListAgainst {
            against: GitDiffAgainst::Index,
            ..
        })
    ));
    assert!(matches!(
        a.surfaces.overlay,
        Some(crate::surfaces::Overlay::Diff(ref state))
            if state.against == GitDiffAgainst::Index
    ));
    assert!(
        a.dialog.is_none(),
        "rollback opens a review surface, not a batch confirm"
    );
}

#[test]
fn rollback_reviews_confirms_reports_and_refreshes_the_daemon_result() {
    fn reviewed_app(path: &str, blob: &str) -> App {
        let mut a = panel_app();
        let fx = act(&mut a, UiAction::Rollback);
        let list_req = nets(&fx)
            .into_iter()
            .find_map(|c| match c {
                NetCmd::GitDiffListAgainst { req, against, .. } => {
                    assert_eq!(*against, GitDiffAgainst::Index);
                    Some(*req)
                }
                _ => None,
            })
            .expect("rollback asks the daemon for the unstaged file list");
        // The list and the preview carry the same content id: discard refuses
        // a preview that no longer matches the listed file.
        let mut listed = reply(&[path]);
        listed.files[0].blob = blob.into();
        let fx = a.update(UiEvent::Net(NetEvent::GitDiffList {
            req: list_req,
            result: Ok(listed),
        }));
        let (file_req, file_path) = nets(&fx)
            .into_iter()
            .find_map(|c| match c {
                NetCmd::GitDiffFileAgainst {
                    req, path, against, ..
                } => {
                    assert_eq!(*against, GitDiffAgainst::Index);
                    Some((*req, path.clone()))
                }
                _ => None,
            })
            .expect("the selected file preview is requested");
        let mut preview = body(&file_path);
        preview.blob = blob.into();
        a.update(UiEvent::Net(NetEvent::GitDiffFileFingerprint {
            req: file_req,
            result: Ok(("reviewed-diff".into(), preview)),
        }));
        // The diff opens on its message editor; the discard key is the diff's.
        feed(&mut a, &chord(Key::Char('g'), Mods::CTRL));
        assert_eq!(diff(&a).focus, DiffFocus::Diff);
        a
    }

    let path = "gui/thegn-gui/src/view.rs";

    // Cancel is the default. It closes the dialog without sending a mutation,
    // leaving the reviewed file and its preview in the worktree view.
    let mut cancelled = reviewed_app(path, "reviewed-blob");
    let before = diff(&cancelled).files[0].blob.clone();
    feed(&mut cancelled, &letter('d'));
    assert_eq!(
        cancelled.dialog.as_ref().unwrap().buttons[0].label,
        "Cancel"
    );
    let fx = feed(&mut cancelled, &chord(Key::Enter, Mods::NONE));
    assert!(discards(&fx).is_empty());
    assert!(cancelled.dialog.is_none());
    assert_eq!(diff(&cancelled).files[0].blob, before);

    // The confirmed path sends exactly the reviewed blob. A successful daemon
    // result closes confirmation, reports success and replaces the file list.
    let mut accepted = reviewed_app(path, "reviewed-blob");
    feed(&mut accepted, &letter('d'));
    feed(&mut accepted, &chord(Key::Tab, Mods::NONE));
    let fx = feed(&mut accepted, &chord(Key::Enter, Mods::NONE));
    assert_eq!(
        discards(&fx),
        [(path.into(), "reviewed-blob".into(), false)]
    );
    let req = nets(&fx)
        .into_iter()
        .find_map(|c| match c {
            NetCmd::GitDiscard { req, .. } => Some(*req),
            _ => None,
        })
        .expect("confirmation sends the reviewed discard");
    let fx = accepted.update(UiEvent::Net(NetEvent::GitDiscardResult {
        req,
        result: Ok(GitDiscardReply {
            discarded: 1,
            skipped: Vec::new(),
        }),
    }));
    assert!(accepted.dialog.is_none());
    assert!(said(&accepted, "discarded 1 file"));
    let refresh_req = nets(&fx)
        .into_iter()
        .find_map(|c| match c {
            NetCmd::GitDiffListAgainst { req, .. } => Some(*req),
            _ => None,
        })
        .expect("success refreshes the reviewed list");
    accepted.update(UiEvent::Net(NetEvent::GitDiffList {
        req: refresh_req,
        result: Ok(reply(&[])),
    }));
    assert!(
        diff(&accepted).files.is_empty(),
        "the discarded file is gone"
    );

    // A stale reviewed blob is reported with the daemon's refusal reason, then
    // the refreshed list and preview carry the newer content id.
    let mut stale = reviewed_app(path, "old-reviewed-blob");
    feed(&mut stale, &letter('d'));
    feed(&mut stale, &chord(Key::Tab, Mods::NONE));
    let fx = feed(&mut stale, &chord(Key::Enter, Mods::NONE));
    let req = nets(&fx)
        .into_iter()
        .find_map(|c| match c {
            NetCmd::GitDiscard { req, .. } => Some(*req),
            _ => None,
        })
        .expect("confirmed stale content reaches the daemon");
    let fx = stale.update(UiEvent::Net(NetEvent::GitDiscardResult {
        req,
        result: Ok(GitDiscardReply {
            discarded: 0,
            skipped: vec![GitDiscardSkipped {
                path: path.into(),
                reason: "content changed since review".into(),
            }],
        }),
    }));
    assert!(matches!(
        stale.dialog.as_ref().unwrap().purpose,
        Purpose::DiscardReport
    ));
    assert!(
        stale
            .dialog
            .as_ref()
            .unwrap()
            .lines
            .join("\n")
            .contains("content changed since review")
    );
    let refresh_req = nets(&fx)
        .into_iter()
        .find_map(|c| match c {
            NetCmd::GitDiffListAgainst { req, .. } => Some(*req),
            _ => None,
        })
        .expect("a refusal also refreshes the list");
    let mut refreshed = reply(&[path]);
    refreshed.files[0].blob = "new-reviewed-blob".into();
    let fx = stale.update(UiEvent::Net(NetEvent::GitDiffList {
        req: refresh_req,
        result: Ok(refreshed),
    }));
    let file_req = nets(&fx)
        .into_iter()
        .find_map(|c| match c {
            NetCmd::GitDiffFileAgainst { req, .. } => Some(*req),
            _ => None,
        })
        .expect("the refused file's preview reloads");
    let mut preview = body(path);
    preview.blob = "new-reviewed-blob".into();
    stale.update(UiEvent::Net(NetEvent::GitDiffFileFingerprint {
        req: file_req,
        result: Ok(("fresh-diff".into(), preview)),
    }));
    assert_eq!(diff(&stale).files[0].blob, "new-reviewed-blob");
    assert!(matches!(
        diff(&stale).file,
        crate::surfaces::diff::FileLoad::Ready(_)
    ));
}

#[test]
fn the_panel_unstages_everything_and_does_not_resend_while_it_runs() {
    let mut a = panel_app();
    assert!(
        a.panel_items().contains(&PanelItem::UnstageAll),
        "something is staged"
    );
    let fx = click_action(&mut a, 14);
    assert!(
        matches!(only_net(&fx), Some(NetCmd::GitUnstage { all: true, paths, .. }) if paths.is_empty()),
        "{fx:?}"
    );
    assert!(a.surfaces.git_busy.is_some());
    let again = click_action(&mut a, 14);
    assert!(
        nets(&again).is_empty(),
        "no second request in flight: {again:?}"
    );
    let other = feed(&mut a, &letter('s'));
    assert!(nets(&other).is_empty());
}

#[test]
fn the_panel_unstage_all_row_appears_only_while_something_is_staged() {
    let mut a = panel_app();
    let wt = a.panel_worktree().unwrap();
    let mut data = demo::panel_for("/home/demo/code/thegn/merry-stream");
    data.git = Ok(vec![crate::net::GitFile {
        code: " M".into(),
        path: "x.rs".into(),
        blob: "b".into(),
    }]);
    a.update(UiEvent::Net(NetEvent::panel(wt, data)));
    assert!(!a.panel_items().contains(&PanelItem::UnstageAll));
}

#[test]
fn a_right_click_on_a_changed_file_opens_its_menu_with_each_entry_gated() {
    let mut a = panel_app();
    let mut fx = Vec::new();
    a.surface_press(
        crate::hit::Hit::Surface(crate::surfaces::SurfaceHit::PanelRow(0)),
        PointerButton::Right,
        &mut fx,
    );
    let m = a.menu.as_ref().expect("a menu");
    let by = |l: &str| m.items.iter().find(|i| i.label == l).unwrap();
    assert!(by("Unstage").enabled, "file 0 is staged");
    assert!(
        !by("Stage").enabled
            && by("Stage").reason.as_deref() == Some("nothing unstaged in this file")
    );
    assert!(!by("Discard changes…").enabled && by("Discard changes…").danger);
}

// ---- CI controls --------------------------------------------------------------------------

fn checks_app(caps: CiControlCaps, run_state: &str) -> App {
    let mut a = panel_app();
    a.update(UiEvent::Net(NetEvent::Features(DaemonFeatures {
        views_v1: true,
        sidebar_v1: true,
        git_index_v1: true,
        ci_control_v1: true,
        ..Default::default()
    })));
    let fx = act(&mut a, UiAction::OpenCi);
    let req = nets(&fx)
        .into_iter()
        .find_map(|c| match c {
            NetCmd::ReviewFetch { req, .. } => Some(*req),
            _ => None,
        })
        .expect("the checks are fetched");
    a.update(UiEvent::Net(NetEvent::ReviewData {
        req,
        surface: crate::net::ReviewSurface::Checks,
        result: Ok(serde_json::json!({"checks": {
            "caps": caps,
            "runs": [{"id": 42, "name": "CI", "state": run_state}]
        }})),
    }));
    a
}

fn ci_cmds(fx: &[Effect]) -> Vec<(String, Option<CiRerunScope>, u64)> {
    nets(fx)
        .into_iter()
        .filter_map(|c| match c {
            NetCmd::CiRerun {
                run_id, scope, req, ..
            } => Some((run_id.clone(), Some(*scope), *req)),
            NetCmd::CiCancel { run_id, req, .. } => Some((run_id.clone(), None, *req)),
            _ => None,
        })
        .collect()
}

fn all_caps() -> CiControlCaps {
    CiControlCaps {
        trigger: false,
        rerun_all: true,
        rerun_failed: true,
        rerun_failed_or_canceled: false,
        cancel: true,
    }
}

#[test]
fn the_ci_buttons_are_enabled_strictly_by_caps_and_the_runs_state() {
    for (state, caps, want) in [
        ("fail", all_caps(), [true, true, false]),
        ("pass", all_caps(), [true, false, false]),
        ("running", all_caps(), [false, false, true]),
        ("fail", CiControlCaps::default(), [false, false, false]),
        (
            "running",
            CiControlCaps {
                cancel: false,
                ..all_caps()
            },
            [false, false, false],
        ),
    ] {
        let a = checks_app(caps, state);
        let Some(Overlay::Checks(s)) = a.surfaces.overlay.as_ref() else {
            panic!("checks overlay")
        };
        let got = [CiButton::RerunAll, CiButton::RerunFailed, CiButton::Cancel].map(|b| {
            crate::surfaces::checks::availability(s.checks.first(), b, a.ci_env()).is_ok()
        });
        assert_eq!(got, want, "{state} {caps:?}");
    }
    // Without the daemon feature nothing is on, whatever the provider says.
    let mut a = checks_app(all_caps(), "fail");
    let mut f = a.daemon_features;
    f.ci_control_v1 = false;
    a.update(UiEvent::Net(NetEvent::Features(f)));
    let fx = click_action(&mut a, CiButton::RerunAll.code());
    assert!(ci_cmds(&fx).is_empty(), "{fx:?}");
}

#[test]
fn a_rerun_is_sent_once_toasts_the_result_and_refetches() {
    let mut a = checks_app(all_caps(), "fail");
    let fx = click_action(&mut a, CiButton::RerunFailed.code());
    let sent = ci_cmds(&fx);
    assert_eq!(sent.len(), 1, "{fx:?}");
    assert_eq!(
        (sent[0].0.as_str(), sent[0].1),
        ("42", Some(CiRerunScope::Failed))
    );
    let again = click_action(&mut a, CiButton::RerunAll.code());
    assert!(
        ci_cmds(&again).is_empty(),
        "in flight: nothing more is sent"
    );
    let fx = a.update(UiEvent::Net(NetEvent::CiResult {
        req: sent[0].2,
        op: CiOp::RerunFailed,
        run_id: "42".into(),
        result: Ok("requested".into()),
    }));
    assert!(said(&a, "rerun failed jobs requested"));
    assert!(
        nets(&fx).iter().any(|c| matches!(
            c,
            NetCmd::ReviewFetch {
                surface: crate::net::ReviewSurface::Checks,
                ..
            }
        )),
        "the list is read again"
    );
    let Some(Overlay::Checks(s)) = a.surfaces.overlay.as_ref() else {
        panic!("checks")
    };
    assert!(s.busy.is_none());
    // Free again.
    assert_eq!(
        ci_cmds(&click_action(&mut a, CiButton::RerunAll.code())).len(),
        1
    );
}

#[test]
fn trigger_palette_action_uses_the_selected_workflow_and_refuses_missing_provider_support() {
    let mut unavailable = checks_app(all_caps(), "fail");
    let fx = click_action(&mut unavailable, CiButton::Trigger.code());
    assert!(
        nets(&fx)
            .iter()
            .all(|command| !matches!(command, NetCmd::CiTrigger { .. })),
        "an unavailable provider sends no trigger"
    );

    let mut caps = all_caps();
    caps.trigger = true;
    let mut a = checks_app(caps, "fail");
    let worktree = match a.surfaces.overlay.as_ref() {
        Some(Overlay::Checks(state)) => state.worktree.clone(),
        _ => panic!("checks overlay"),
    };
    let fx = act(&mut a, UiAction::CiTrigger);
    assert!(nets(&fx).iter().any(|command| matches!(
        command,
        NetCmd::CiTrigger {
            worktree: target,
            workflow,
            inputs,
            ..
        } if target == &worktree && workflow == "CI" && inputs.is_empty()
    )));
    let mut a = checks_app(caps, "fail");
    let fx = click_action(&mut a, CiButton::Trigger.code());
    assert!(nets(&fx).iter().any(|command| matches!(
        command,
        NetCmd::CiTrigger { workflow, .. } if workflow == "CI"
    )));
}

#[test]
fn cancel_confirms_with_keep_running_as_the_default_and_a_missing_provider_op_says_so() {
    let mut a = checks_app(all_caps(), "running");
    let fx = click_action(&mut a, CiButton::Cancel.code());
    assert!(ci_cmds(&fx).is_empty(), "asks first");
    let d = a.dialog.as_ref().expect("confirmation");
    assert_eq!(
        (d.buttons[0].label.as_str(), d.focus),
        ("Keep running", DialogFocus::Button(0))
    );
    let fx = feed(&mut a, &chord(Key::Enter, Mods::NONE));
    assert!(
        ci_cmds(&fx).is_empty() && a.dialog.is_none(),
        "Enter on a fresh dialog cancels nothing"
    );
    click_action(&mut a, CiButton::Cancel.code());
    feed(&mut a, &chord(Key::Tab, Mods::NONE));
    let fx = feed(&mut a, &chord(Key::Enter, Mods::NONE));
    let sent = ci_cmds(&fx);
    assert_eq!((sent[0].0.as_str(), sent[0].1), ("42", None));
    a.update(UiEvent::Net(NetEvent::CiResult {
        req: sent[0].2,
        op: CiOp::Cancel,
        run_id: "42".into(),
        result: Err(MutationError {
            code: Some("unimplemented".into()),
            message: "provider has no cancel".into(),
        }),
    }));
    assert!(said(&a, "not supported by this provider"));
    let Some(Overlay::Checks(s)) = a.surfaces.overlay.as_ref() else {
        panic!("checks")
    };
    assert!(s.busy.is_none());
}

// ---- links in review text and notifications -----------------------------------------------------

fn pr_app(description: &str) -> App {
    let mut a = panel_app();
    act(&mut a, UiAction::OpenPr);
    if let Some(Overlay::PullRequest(s)) = a.surfaces.overlay.as_mut() {
        s.pull_request = Some(crate::surfaces::pr::PullRequest {
            number: 1,
            title: "t".into(),
            state: "OPEN".into(),
            description: description.into(),
            ..Default::default()
        });
    }
    a
}

fn opened(fx: &[Effect]) -> Vec<&str> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::OpenUrl(u) => Some(u.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_dangerous_link_in_a_pull_request_is_never_opened_by_key_or_by_mouse() {
    let text = "[a](javascript:alert(1)) [b](file:///etc/passwd) [c](https://user:pw@evil.example/) \
                [d](ssh://host) [[page]]";
    for how in ["key", "mouse"] {
        let mut a = pr_app(text);
        let n = match a.surfaces.overlay.as_ref() {
            Some(Overlay::PullRequest(s)) => s.links().len(),
            _ => 0,
        };
        assert_eq!(n, 5);
        for i in 0..n {
            let fx = if how == "key" {
                feed(&mut a, &chord(Key::Tab, Mods::NONE));
                feed(&mut a, &chord(Key::Enter, Mods::NONE))
            } else {
                let mut fx = Vec::new();
                a.surface_press(
                    crate::hit::Hit::Surface(crate::surfaces::SurfaceHit::Link(i as u16)),
                    PointerButton::Left,
                    &mut fx,
                );
                fx
            };
            assert!(opened(&fx).is_empty(), "{how} link {i}: {fx:?}");
            assert!(said(&a, "link not opened"), "{how} link {i} says why");
        }
    }
}

#[test]
fn a_link_whose_text_is_not_its_address_needs_a_second_activation_and_shows_the_address() {
    let mut a = pr_app("see [the docs](https://example.com/docs) and [more](https://example.org)");
    feed(&mut a, &chord(Key::Tab, Mods::NONE));
    let fx = feed(&mut a, &chord(Key::Enter, Mods::NONE));
    assert!(
        opened(&fx).is_empty(),
        "the first activation only shows where it goes"
    );
    assert!(said(&a, "https://example.com/docs"));
    a.set_key_repeat(true);
    let fx = feed(&mut a, &chord(Key::Enter, Mods::NONE));
    assert!(opened(&fx).is_empty(), "holding Enter is not a second one");
    let fx = feed(&mut a, &chord(Key::Enter, Mods::NONE));
    assert_eq!(opened(&fx), ["https://example.com/docs"]);
    // A page of another kind of link: Tab walks, Shift+Tab walks back.
    let Some(Overlay::PullRequest(s)) = a.surfaces.overlay.as_ref() else {
        panic!("pr")
    };
    assert_eq!(s.link, Some(0));
    feed(&mut a, &chord(Key::Tab, Mods::SHIFT));
    let Some(Overlay::PullRequest(s)) = a.surfaces.overlay.as_ref() else {
        panic!("pr")
    };
    assert_eq!(s.link, Some(s.links().len() - 1), "wraps");
}

#[test]
fn a_notification_address_goes_through_the_same_gate() {
    let mut a = app();
    let mut fx = Vec::new();
    a.open_surface_link("javascript:alert(1)", None, &mut fx);
    a.open_surface_link("file:///etc/passwd", None, &mut fx);
    a.open_surface_link("https://user@evil.example/", None, &mut fx);
    assert!(opened(&fx).is_empty());
    a.open_surface_link("https://example.com/n/1", None, &mut fx);
    assert_eq!(opened(&fx), ["https://example.com/n/1"]);
}
