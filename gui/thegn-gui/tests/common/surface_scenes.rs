//! App states for the chrome surfaces (help, settings, key bindings, the
//! inbox, toasts and the status bar's widgets): the pixel goldens and the
//! GPU-vs-CPU comparison share them.
//!
//! Each one calms the interface first (reduced motion): the tests step no
//! clock, and an animation that has not started draws nothing.

use super::{Rig, type_text};
use thegn_gui::actions::UiAction;
use thegn_gui::app::{KeyInput, UiEvent};
use thegn_gui::demo;
use thegn_gui::net::Topic;
use thegn_gui::net::{DaemonFeatures, NetEvent, ViewBody};
use thegn_gui::surfaces::settings::Change;
use thegn_gui::surfaces::toast::Level;
use thegn_proto::control_dto::{
    GitDiffFile, GitDiffFileBody, GitDiffHunk, GitDiffLine, GitDiffLineKind, GitDiffReply,
    SearchQueryReply, SearchReplaceReply, SearchResultRow,
};
use thegn_term::input::{Key, Mods};

/// Reduced motion: every fade lands at once, nothing arms a timer.
pub fn calm(r: &mut Rig) {
    r.app
        .apply_change(Change::ReducedMotion(true), &mut Vec::new());
}

/// A key press with no text.
pub fn press(r: &mut Rig, key: Key) {
    press_with(r, key, Mods::NONE);
}

/// A key press with modifiers and no text.
pub fn press_with(r: &mut Rig, key: Key, mods: Mods) {
    r.update(UiEvent::Key(KeyInput {
        key: Some(key),
        text: None,
        mods,
    }));
}

/// The help, on the page for the focused pane, over a running session.
pub fn help_open(r: &mut Rig) {
    r.attach_demo("build-7f3a", 14);
    calm(r);
    r.act(UiAction::OpenHelp);
}

/// Synchronized input across two interactive shells; the observer is left out.
pub fn sync_panes(r: &mut Rig) {
    r.attach_demo("build-7f3a", 14);
    r.open_demo_shell(UiAction::SplitRight);
    r.open_demo_shell(UiAction::SplitDown);
    r.act(UiAction::SyncPanes);
}

/// The help with a search typed: the contents become the results.
pub fn help_search(r: &mut Rig) {
    r.attach_demo("build-7f3a", 14);
    calm(r);
    r.act(UiAction::OpenHelp);
    type_text(r, "palette");
}

/// The keybindings page, generated from the keymap in force.
pub fn help_keys(r: &mut Rig) {
    calm(r);
    r.act(UiAction::OpenHelp);
    // Back to the first entry, one down: the keybindings page follows the welcome page.
    press_with(r, Key::Home, Mods::CTRL);
    press(r, Key::Down);
    press(r, Key::Enter);
}

/// The theme picker with a preview showing.
pub fn settings_themes(r: &mut Rig) {
    r.attach_demo("build-7f3a", 14);
    calm(r);
    r.act(UiAction::OpenSettings);
    for _ in 0..3 {
        press(r, Key::Down);
    }
}

/// The display settings, including the bundled terminal face status.
pub fn settings_display(r: &mut Rig) {
    calm(r);
    r.act(UiAction::OpenSettings);
    press(r, Key::Tab);
}

/// The terminal tab: switches and the OSC 52 caution.
pub fn settings_terminal(r: &mut Rig) {
    calm(r);
    r.act(UiAction::OpenSettings);
    press(r, Key::Tab);
    press(r, Key::Tab);
    press(r, Key::Down);
}

/// The keyboard tab with "app keys first" on, so the masthead chip shows too.
pub fn settings_keyboard(r: &mut Rig) {
    calm(r);
    r.act(UiAction::OpenSettings);
    press(r, Key::Tab);
    press(r, Key::Tab);
    press(r, Key::Tab);
    press(r, Key::Enter);
}

/// The key-binding viewer with a filter typed.
pub fn keymap_open(r: &mut Rig) {
    calm(r);
    r.act(UiAction::OpenKeymap);
    type_text(r, "split");
}

/// The inbox with a few notifications, one of each level.
pub fn inbox_open(r: &mut Rig) {
    calm(r);
    r.app.notify(Level::Success, "Connected to the daemon");
    r.app.notify(
        Level::Warn,
        "kill refused: observer pane (toggle interactive first, Ctrl+Shift+I)",
    );
    r.app.notify(Level::Error, "daemon: connection refused");
    r.app.notify(Level::Info, "font 15px");
    r.act(UiAction::OpenInbox);
}

/// Daemon-backed rows, including a URL/worktree item and a wrapped body.
pub fn inbox_daemon(r: &mut Rig) {
    calm(r);
    // The rows say how old they are ("1d ago"): pinned, a golden that reads
    // the real clock stops matching whenever a day boundary passes.
    r.app.set_fixed_wall_ms(Some(1_795_129_600_000));
    r.update(UiEvent::Net(NetEvent::Features(DaemonFeatures {
        views_v1: true,
        notifications_v1: true,
        ..Default::default()
    })));
    r.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Notifications,
        epoch: 1,
        rev: 1,
        stale: Some(false),
        stale_since_ms: None,
        body: ViewBody::Notifications(thegn_gui::net::views::NotificationsData {
            items: vec![
                thegn_gui::net::views::NotificationData {
                    id: 17,
                    kind: "warn".into(),
                    title: "Review requested".into(),
                    body: "The review has a long detail line that wraps into the second row line."
                        .into(),
                    worktree: Some("/home/demo/code/thegn/merry-stream".into()),
                    repo: Some("thegn".into()),
                    url: Some("https://example.com/review/17".into()),
                    created_at: 1_795_000_000,
                    read: false,
                },
                thegn_gui::net::views::NotificationData {
                    id: 18,
                    kind: "error".into(),
                    title: "Build failed".into(),
                    body: "Tests need attention.".into(),
                    worktree: None,
                    repo: Some("thegn".into()),
                    url: None,
                    created_at: 1_795_000_060,
                    read: false,
                },
                thegn_gui::net::views::NotificationData {
                    id: 19,
                    kind: "info".into(),
                    title: "A read notification".into(),
                    body: String::new(),
                    worktree: None,
                    repo: None,
                    url: None,
                    created_at: 1_795_000_120,
                    read: true,
                },
            ],
            unread: 2,
            truncated: false,
        }),
    }));
    r.act(UiAction::OpenInbox);
}

/// The inbox after the daemon refuses the topic for a remote pairing.
pub fn inbox_notifications_refused(r: &mut Rig) {
    calm(r);
    r.update(UiEvent::Net(NetEvent::Features(DaemonFeatures {
        views_v1: true,
        notifications_v1: true,
        ..Default::default()
    })));
    r.update(UiEvent::Net(NetEvent::Notice(
        "refused (forbidden_topic:notifications): denied".into(),
    )));
    r.act(UiAction::OpenInbox);
}

/// One diff line.
fn dl(kind: GitDiffLineKind, old: Option<u64>, new: Option<u64>, text: &str) -> GitDiffLine {
    GitDiffLine {
        kind,
        text: text.into(),
        old_lineno: old,
        new_lineno: new,
    }
}

/// The diff overlay: four changed files, the first fetched, with two hunks
/// (a replacement among context, and a pure addition), and a commit message
/// being typed.
pub fn diff_open(r: &mut Rig) {
    calm(r);
    r.act(UiAction::ShowDiff);
    r.update(UiEvent::Net(NetEvent::GitDiffList {
        req: 0,
        result: Ok(scene_list()),
    }));
    r.update(UiEvent::Net(NetEvent::GitDiffFile {
        req: 0,
        result: Ok(scene_body()),
    }));
    if let Some(thegn_gui::surfaces::Overlay::Diff(state)) = r.app.surfaces.overlay.as_mut() {
        state.message.set_text(
            "feat(gui): improve diff review\n\nKeep the operation visible while the diff is open.",
        );
    }
}

/// The scene's file list: four changed files.
fn scene_list() -> GitDiffReply {
    let file = |path: &str, additions, deletions, hunks| GitDiffFile {
        path: path.into(),
        old_path: None,
        is_submodule: false,
        additions,
        deletions,
        hunks,
        blob: format!("blob-{path}"),
    };
    GitDiffReply {
        worktree: demo::worktrees()[1].path.clone(),
        diff_id: "scene-diff".into(),
        base: "main".into(),
        target: "a1b2c3d".into(),
        total_files: 4,
        next_offset: None,
        file: None,
        files: vec![
            file("src/main.rs", 6, 3, 2),
            file("src/view/diff.rs", 120, 0, 1),
            file("README.md", 2, 2, 1),
            file("Cargo.toml", 0, 4, 1),
        ],
    }
}

/// The first file's hunks: a replacement among context, and a pure addition.
fn scene_body() -> GitDiffFileBody {
    use GitDiffLineKind::{Add, Context, Del};
    GitDiffFileBody {
        path: "src/main.rs".into(),
        blob: "blob-src/main.rs".into(),
        total_hunks: 2,
        next_offset: None,
        hunks: vec![
            GitDiffHunk {
                header: "@@ -10,9 +10,10 @@ fn main()".into(),
                truncated: false,
                lines: vec![
                    dl(Context, Some(10), Some(10), "fn main() {"),
                    dl(Context, Some(11), Some(11), "    let cfg = Config::load();"),
                    dl(
                        Del,
                        Some(12),
                        None,
                        "    let client = Client::new(cfg.url);",
                    ),
                    dl(Del, Some(13), None, "    client.connect().unwrap();"),
                    dl(
                        Add,
                        None,
                        Some(12),
                        "    let client = Client::with_retry(cfg.url, 3);",
                    ),
                    dl(Add, None, Some(13), "    client.connect().await?;"),
                    dl(Add, None, Some(14), "    client.hello().await?;"),
                    dl(Context, Some(14), Some(15), "    run(client, cfg);"),
                    dl(Context, Some(15), Some(16), "}"),
                    dl(Context, Some(16), Some(17), ""),
                ],
            },
            GitDiffHunk {
                header: "@@ -40,3 +41,6 @@ fn run()".into(),
                truncated: false,
                lines: vec![
                    dl(
                        Context,
                        Some(40),
                        Some(41),
                        "fn run(client: Client, cfg: Config) {",
                    ),
                    dl(Del, Some(41), None, "    loop {}"),
                    dl(Add, None, Some(42), "    loop {"),
                    dl(Add, None, Some(43), "        client.poll();"),
                    dl(Add, None, Some(44), "    }"),
                    dl(Context, Some(42), Some(45), "}"),
                ],
            },
        ],
    }
}

/// The panel of the selected worktree, as the daemon serves it (one file is
/// staged), so the diff surface can say what a commit would take.
fn panel_staged(r: &mut Rig) {
    let worktree = r.app.panel_worktree().expect("a selected worktree");
    r.update(UiEvent::Net(NetEvent::panel(
        worktree,
        super::panel_ready(),
    )));
}

/// The diff with the message editor holding the keyboard (a focus ring on it),
/// the staged set named under it.
pub fn diff_commit_editor_focused(r: &mut Rig) {
    panel_staged(r);
    diff_open(r);
}

/// The diff with the keyboard on the file list and hunk (a ring on the list),
/// the editor idle.
pub fn diff_list_focused(r: &mut Rig) {
    panel_staged(r);
    diff_open(r);
    press_with(r, Key::Char('g'), Mods::CTRL);
}

/// Push, asking first: worktree, branch and remote named, Cancel the default.
pub fn git_sync_confirmation(r: &mut Rig) {
    r.attach_demo("build-7f3a", 14);
    calm(r);
    panel_staged(r);
    r.act(UiAction::GitPush);
}

/// The unsaid half of "stale": the panel and the sidebar show what was last
/// known, dimmed and dated, and the write buttons say they are waiting.
pub fn stale_panel(r: &mut Rig) {
    use thegn_gui::net::{DaemonFeatures, PanelPart};
    const NOW: u64 = 1_800_000_000_000;
    r.attach_demo("build-7f3a", 14);
    calm(r);
    r.app.set_fixed_wall_ms(Some(NOW));
    r.update(UiEvent::Net(NetEvent::Features(DaemonFeatures {
        views_v1: true,
        observer_readonly: true,
        sidebar_v1: true,
        ..Default::default()
    })));
    let worktree = r.app.panel_worktree().expect("a selected worktree");
    r.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Panel {
            worktree,
            section: thegn_gui::net::PanelSection::Whole,
        },
        epoch: 1,
        rev: 1,
        stale: Some(true),
        stale_since_ms: Some(NOW - 7 * 60_000),
        body: ViewBody::Panel(PanelPart::Whole(super::panel_ready())),
    }));
    r.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Sidebar,
        epoch: 1,
        rev: 1,
        stale: Some(true),
        stale_since_ms: Some(NOW - 2 * 60_000),
        body: ViewBody::Sidebar(demo::sidebar_detail()),
    }));
}

/// The reply to a fetch was lost: the screen says the outcome is unknown and
/// is being checked, and the git buttons stay off until the panel is re-read.
pub fn git_outcome_unknown(r: &mut Rig) {
    use thegn_gui::net::{MutationError, NetCmd, PanelPart};
    r.attach_demo("build-7f3a", 14);
    calm(r);
    r.update(UiEvent::Net(NetEvent::Features(DaemonFeatures {
        views_v1: true,
        observer_readonly: true,
        sidebar_v1: true,
        ..Default::default()
    })));
    let worktree = r.app.panel_worktree().expect("a selected worktree");
    r.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Panel {
            worktree,
            section: thegn_gui::net::PanelSection::Whole,
        },
        epoch: 1,
        rev: 1,
        stale: None,
        stale_since_ms: None,
        body: ViewBody::Panel(PanelPart::Whole(super::panel_ready())),
    }));
    let fx = r.act(UiAction::GitFetch);
    let req = fx
        .iter()
        .find_map(|e| match e {
            thegn_gui::app::Effect::Net(NetCmd::GitSync { req, .. }) => Some(*req),
            _ => None,
        })
        .expect("a fetch is sent");
    r.update(UiEvent::Net(NetEvent::GitResult {
        req,
        operation: "fetch".into(),
        result: Err(MutationError {
            code: Some("outcome_unknown".into()),
            message: thegn_gui::net::fault::OUTCOME_UNKNOWN_TEXT.into(),
        }),
    }));
}

/// The daemon's newest panel body could not be decoded (a newer daemon): the
/// last readable copy stays, dimmed and dated, and says why it is not live.
pub fn panel_unreadable(r: &mut Rig) {
    use thegn_gui::net::PanelPart;
    const NOW: u64 = 1_800_000_000_000;
    r.attach_demo("build-7f3a", 14);
    calm(r);
    r.app.set_fixed_wall_ms(Some(NOW));
    r.update(UiEvent::Net(NetEvent::Features(DaemonFeatures {
        views_v1: true,
        observer_readonly: true,
        sidebar_v1: true,
        ..Default::default()
    })));
    let worktree = r.app.panel_worktree().expect("a selected worktree");
    let topic = Topic::Panel {
        worktree,
        section: thegn_gui::net::PanelSection::Whole,
    };
    r.update(UiEvent::Net(NetEvent::View {
        topic: topic.clone(),
        epoch: 1,
        rev: 1,
        stale: None,
        stale_since_ms: None,
        body: ViewBody::Panel(PanelPart::Whole(super::panel_ready())),
    }));
    r.update(UiEvent::Net(NetEvent::View {
        topic,
        epoch: 1,
        rev: 2,
        stale: None,
        stale_since_ms: None,
        body: ViewBody::Malformed,
    }));
}

/// The same with nothing readable held yet: not "Loading…", not empty.
pub fn panel_unreadable_empty(r: &mut Rig) {
    r.attach_demo("build-7f3a", 14);
    calm(r);
    r.update(UiEvent::Net(NetEvent::Features(DaemonFeatures {
        views_v1: true,
        observer_readonly: true,
        sidebar_v1: true,
        ..Default::default()
    })));
    let worktree = r.app.panel_worktree().expect("a selected worktree");
    r.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Panel {
            worktree,
            section: thegn_gui::net::PanelSection::Whole,
        },
        epoch: 1,
        rev: 1,
        stale: None,
        stale_since_ms: None,
        body: ViewBody::Malformed,
    }));
}

/// An overlay's topic the daemon sent in a shape this build cannot read.
pub fn pipeline_unreadable(r: &mut Rig) {
    calm(r);
    r.app.daemon_features.pipeline_v1 = true;
    r.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Pipeline,
        epoch: 1,
        rev: 1,
        stale: None,
        stale_since_ms: None,
        body: ViewBody::Malformed,
    }));
    r.act(UiAction::OpenPipelineBoard);
}

/// The diff over stale git data: the caption says since when, the write
/// buttons are off.
pub fn diff_stale(r: &mut Rig) {
    use thegn_gui::net::PanelPart;
    const NOW: u64 = 1_800_000_000_000;
    r.app.set_fixed_wall_ms(Some(NOW));
    let worktree = r.app.panel_worktree().expect("a selected worktree");
    r.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Panel {
            worktree,
            section: thegn_gui::net::PanelSection::Whole,
        },
        epoch: 1,
        rev: 1,
        stale: Some(true),
        stale_since_ms: Some(NOW - 90_000),
        body: ViewBody::Panel(PanelPart::Whole(super::panel_ready())),
    }));
    diff_open(r);
}

/// "pull req" in the palette: the pull-request surface first, the mutating
/// pull nowhere near the top.
pub fn palette_pull_request_ranked(r: &mut Rig) {
    r.attach_demo("agent-2c91", 60);
    calm(r);
    r.act(UiAction::OpenPalette);
    type_text(r, "pull req");
}

pub fn diff_side_by_side_open(r: &mut Rig) {
    diff_open(r);
    // The editor holds the keyboard on open: hand it to the diff, then flip.
    press_with(r, Key::Char('g'), Mods::CTRL);
    press(r, Key::Tab);
}

/// The diff of a daemon with the index controls, on `against`: the panel's
/// staged set under the editor, the first file's hunks read under a
/// fingerprint, the keyboard on the diff.
fn diff_indexed(r: &mut Rig, against: thegn_proto::control_dto::GitDiffAgainst) {
    // A discard from the diff is limited to a file the panel lists as
    // unstaged-only, at the content id the diff list carries: list the scene's
    // first file that way.
    let worktree = r.app.panel_worktree().expect("a selected worktree");
    let mut data = super::panel_ready();
    if let Ok(rows) = &mut data.git {
        rows.push(thegn_gui::net::GitFile {
            code: " M".into(),
            path: "src/main.rs".into(),
            blob: "blob-src/main.rs".into(),
        });
    }
    r.update(UiEvent::Net(NetEvent::panel(worktree, data)));
    r.app.daemon_features.git_index_v1 = true;
    r.app.daemon_features.git_discard_v1 = true;
    diff_open(r);
    if let Some(thegn_gui::surfaces::Overlay::Diff(state)) = r.app.surfaces.overlay.as_mut() {
        state.against = against;
        state.diff_id = "a".repeat(64);
    }
    press_with(r, Key::Char('g'), Mods::CTRL);
}

/// The Unstaged view with four lines of the first hunk selected.
pub fn diff_git_index(r: &mut Rig) {
    diff_indexed(r, thegn_proto::control_dto::GitDiffAgainst::Index);
    if let Some(thegn_gui::surfaces::Overlay::Diff(state)) = r.app.surfaces.overlay.as_mut() {
        state.select_line(3, 10, false);
        state.select_line(6, 10, true);
    }
}

/// The Staged view: what a commit would take, with Unstage in the bar.
pub fn diff_staged_view(r: &mut Rig) {
    diff_indexed(r, thegn_proto::control_dto::GitDiffAgainst::Head);
}

/// "Discard…": the confirmation, naming the file, Cancel the default.
pub fn diff_discard_confirm(r: &mut Rig) {
    diff_indexed(r, thegn_proto::control_dto::GitDiffAgainst::Index);
    press(r, Key::Char('d'));
}

/// The daemon left a file alone: the dialog says which and why.
pub fn diff_discard_report(r: &mut Rig) {
    use thegn_gui::app::Effect;
    use thegn_gui::net::NetCmd;
    diff_discard_confirm(r);
    press(r, Key::Tab);
    let fx = r.update(UiEvent::Key(KeyInput {
        key: Some(Key::Enter),
        text: None,
        mods: Mods::NONE,
    }));
    let req = fx
        .into_iter()
        .find_map(|e| match e {
            Effect::Net(NetCmd::GitDiscard { req, .. }) => Some(req),
            _ => None,
        })
        .expect("the destructive button sends the discard");
    let fx = r.update(UiEvent::Net(NetEvent::GitDiscardResult {
        req,
        result: Ok(thegn_proto::control_dto::GitDiscardReply {
            discarded: 2,
            skipped: vec![
                thegn_proto::control_dto::GitDiscardSkipped {
                    path: "src/main.rs".into(),
                    reason: "content changed since review".into(),
                },
                thegn_proto::control_dto::GitDiscardSkipped {
                    path: "src/view/diff.rs".into(),
                    reason: "path crosses a symlink".into(),
                },
            ],
        }),
    }));
    // The daemon's list again, as it would arrive after the reload.
    answer_reload(r, fx);
}

/// Answer the reads a reload asks for: the four files, then the first one's
/// hunks under a new fingerprint.
fn answer_reload(r: &mut Rig, fx: Vec<thegn_gui::app::Effect>) {
    use thegn_gui::app::Effect;
    use thegn_gui::net::NetCmd;
    for e in fx {
        let Effect::Net(cmd) = e else { continue };
        match cmd {
            NetCmd::GitDiffListAgainst { req, .. } => {
                let next = r.update(UiEvent::Net(NetEvent::GitDiffList {
                    req,
                    result: Ok(scene_list()),
                }));
                answer_reload(r, next);
            }
            NetCmd::GitDiffFileAgainst { req, .. } => {
                r.update(UiEvent::Net(NetEvent::GitDiffFileFingerprint {
                    req,
                    result: Ok(("b".repeat(64), scene_body())),
                }));
            }
            _ => {}
        }
    }
}

/// A stage in flight: every control off, the bar says what is running.
pub fn diff_stage_in_flight(r: &mut Rig) {
    diff_indexed(r, thegn_proto::control_dto::GitDiffAgainst::Index);
    press(r, Key::Char('s'));
}

pub fn pr_open(r: &mut Rig) {
    calm(r);
    r.act(UiAction::OpenPr);
    let pr = demo::review::snapshot().pull_request.expect("demo PR");
    r.update(UiEvent::Net(NetEvent::ReviewData {
        req: 0,
        surface: thegn_gui::net::ReviewSurface::PullRequest,
        result: Ok(serde_json::json!({"pr":pr})),
    }));
}

/// A pull request whose description and review threads carry links, the
/// conversation fetched seven minutes ago and cut short by the daemon, the
/// keyboard on the first link.
pub fn pr_conversation(r: &mut Rig) {
    pr_with_conversation(r, false);
    press(r, Key::Tab);
}

/// The same conversation after the connection dropped: dimmed, dated.
pub fn pr_conversation_stale(r: &mut Rig) {
    pr_with_conversation(r, true);
}

fn pr_with_conversation(r: &mut Rig, stale: bool) {
    use thegn_gui::net::review::{ReviewComment, ReviewSnapshot, ReviewThread};
    const NOW: u64 = 1_800_000_000_000;
    calm(r);
    r.app.set_fixed_wall_ms(Some(NOW));
    r.app.daemon_features.review_v1 = true;
    r.act(UiAction::OpenPr);
    let mut pr = demo::review::snapshot().pull_request.expect("demo PR");
    pr.description = "Adds the review surfaces.\n\nSee [the design notes](https://example.com/design) \
        and the [tracking issue](https://example.com/issues/2171).\n\n- reviewed by [the bot](https://example.com/bot)"
        .into();
    r.update(UiEvent::Net(NetEvent::ReviewData {
        req: 0,
        surface: thegn_gui::net::ReviewSurface::PullRequest,
        result: Ok(serde_json::json!({"pr": pr})),
    }));
    let comment = |who: &str, body: &str| ReviewComment {
        id: format!("c-{who}"),
        author: who.into(),
        body: body.into(),
        created_at: "2026-11-19".into(),
    };
    let worktree = r.app.panel_worktree().expect("a selected worktree");
    r.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Panel {
            worktree,
            section: thegn_gui::net::PanelSection::Review,
        },
        epoch: 1,
        rev: 1,
        stale: Some(stale),
        stale_since_ms: stale.then_some(NOW - 600_000),
        body: ViewBody::PanelReview(Box::new(ReviewSnapshot {
            base: "main".into(),
            mergeability: Some("mergeable".into()),
            labels: vec!["gui".into()],
            comments: vec![comment(
                "reviewer-one",
                "Looks right. Notes in [the RFC](https://example.com/rfc).",
            )],
            threads: vec![
                ReviewThread {
                    id: "t1".into(),
                    path: "src/view/diff.rs".into(),
                    line: Some(120),
                    resolved: false,
                    comments: vec![comment(
                        "reviewer-two",
                        "Should this clamp? See [the spec](https://example.com/spec).",
                    )],
                },
                ReviewThread {
                    id: "t2".into(),
                    path: "src/app/links.rs".into(),
                    line: Some(14),
                    resolved: true,
                    comments: vec![comment("author", "Fixed in the next push.")],
                },
            ],
            conversation_fetched_at: i64::try_from((NOW - 420_000) / 1000).unwrap_or(0),
            truncated: true,
            ..ReviewSnapshot::default()
        })),
    }));
}

pub fn checks_open(r: &mut Rig) {
    calm(r);
    r.act(UiAction::OpenCi);
    let checks = demo::review::snapshot().checks;
    r.update(UiEvent::Net(NetEvent::ReviewData {
        req: 0,
        surface: thegn_gui::net::ReviewSurface::Checks,
        result: Ok(serde_json::json!({"checks":{"runs":checks}})),
    }));
    // The failing job is the one worth reading.
    press(r, Key::Down);
}

/// The checks of a provider that reruns, reruns only failures and cancels,
/// the failed run selected: Rerun all and Rerun failed on, Cancel off with
/// its reason.
pub fn checks_ci_controls(r: &mut Rig) {
    r.app.daemon_features.ci_control_v1 = true;
    checks_open(r);
}

/// A daemon without `ci-control.v1`: the three buttons are off and say why.
pub fn checks_ci_unavailable(r: &mut Rig) {
    checks_open(r);
}

/// A running run on a provider that cancels, the cancel asked for: the
/// confirmation, Keep running the default.
pub fn ci_cancel_confirm(r: &mut Rig) {
    r.app.daemon_features.ci_control_v1 = true;
    calm(r);
    r.act(UiAction::OpenCi);
    r.update(UiEvent::Net(NetEvent::ReviewData {
        req: 0,
        surface: thegn_gui::net::ReviewSurface::Checks,
        result: Ok(serde_json::json!({"checks": {
            "caps": {"rerun_all": true, "rerun_failed": true, "cancel": true},
            "runs": [{"id": 4242, "name": "ci / test", "state": "running",
                      "jobs": [{"id": "9", "name": "unit", "state": "running"},
                               {"id": "10", "name": "lint", "state": "pass"}]}]
        }})),
    }));
    // The Cancel button, pressed (its hit region is found, not guessed).
    r.frame();
    let map = r.view.hit_map();
    let rect = map
        .lock()
        .iter()
        .find(|(_, region, _)| {
            region.hit == thegn_gui::hit::Hit::Surface(thegn_gui::surfaces::SurfaceHit::Action(1))
        })
        .map(|(_, _, rect)| rect)
        .expect("the Cancel button is on screen");
    r.update(UiEvent::PointerMoved {
        x: rect.x + rect.w / 2.0,
        y: rect.y + rect.h / 2.0,
    });
    for pressed in [true, false] {
        r.update(UiEvent::Button {
            button: thegn_gui::app::PointerButton::Left,
            pressed,
        });
    }
}

pub fn queues_open(r: &mut Rig) {
    calm(r);
    r.act(UiAction::OpenMergeQueue);
    let d = demo::review::snapshot();
    r.update(UiEvent::Net(NetEvent::ReviewData { req: 0, surface: thegn_gui::net::ReviewSurface::Queues, result: Ok(serde_json::json!({
        "merge":{"queue":d.merge_queue},
        "pr_queue_reply":{"configured":true,"rows":[
            {"key":"prq-2171","title":"PR #2171 · native client shell","state":"review","author":"reviewer-one","waiting_reason":"2 reviewers"},
            {"key":"prq-2168","title":"PR #2168 · diff improvements","state":"blocked","waiting_reason":"checks failing"}
        ],"truncated":false},
        "issues":{"issues":d.issues}
    })) }));
}

/// The account picker with active, signed-in and unavailable account rows.
pub fn bindings_picker(r: &mut Rig) {
    calm(r);
    let fx = r.act(UiAction::SwitchAccount);
    let (worktree, req) = fx
        .into_iter()
        .find_map(|effect| match effect {
            thegn_gui::app::Effect::Net(thegn_gui::net::NetCmd::BindingsList { worktree, req }) => {
                Some((worktree, req))
            }
            _ => None,
        })
        .expect("picker opened with a worktree");
    r.update(UiEvent::Net(thegn_gui::net::NetEvent::BindingsList {
        req,
        result: Ok(demo::bindings::snapshot(worktree)),
    }));
}

/// Toasts stacked in the corner, and every status-bar widget showing.
pub fn toasts_and_widgets(r: &mut Rig) {
    r.attach_demo("build-7f3a", 14);
    calm(r);
    for (topic, body) in [
        (
            Topic::Weather,
            ViewBody::Weather(Some(demo::widgets::weather())),
        ),
        (Topic::Metrics, ViewBody::Metrics(demo::widgets::metrics())),
        (Topic::Usage, ViewBody::Usage(demo::widgets::usage())),
    ] {
        r.update(UiEvent::Net(NetEvent::View {
            topic,
            epoch: 1,
            rev: 1,
            stale: None,
            stale_since_ms: None,
            body,
        }));
    }
    r.app.notify(
        Level::Warn,
        "kill refused: observer pane (toggle interactive first, Ctrl+Shift+I)",
    );
    r.app.notify(Level::Success, "Copied 3 lines");
    r.app.notify(Level::Error, "daemon: connection refused");
}

/// Account usage over a persisted topic body, including its stale age.
pub fn usage_open(r: &mut Rig) {
    calm(r);
    const NOW: u64 = 1_800_000_000_000;
    r.app.set_fixed_wall_ms(Some(NOW));
    r.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Usage,
        epoch: 1,
        rev: 1,
        stale: Some(true),
        stale_since_ms: Some(NOW - 5 * 60_000),
        body: ViewBody::Usage(demo::widgets::usage_at((NOW / 1000) as i64)),
    }));
    r.act(UiAction::OpenUsage);
}

/// Wall clock the pipeline and calendar scenes pin (2027-01-15T08:00:00Z).
const SCENE_NOW: i64 = 1_800_000_000_000;

fn pipeline_row(
    id: i64,
    stage: &str,
    status: &str,
    issue: &str,
    wt: &str,
    agent: &str,
    age_ms: i64,
) -> thegn_proto::view::PipelineRowView {
    thegn_proto::view::PipelineRowView {
        id,
        stage: stage.into(),
        status: status.into(),
        issue: issue.into(),
        worktree: wt.into(),
        worktree_path: format!("/work/{wt}"),
        agent: agent.into(),
        dispatched_at_ms: SCENE_NOW - age_ms,
        age: String::new(),
        session_id: None,
    }
}

fn pipeline_rows() -> Vec<thegn_proto::view::PipelineRowView> {
    vec![
        pipeline_row(
            1,
            "implement",
            "running",
            "GUI-42",
            "merry-stream",
            "codex",
            4 * 60_000 + 2_000,
        ),
        pipeline_row(
            2,
            "implement",
            "waiting_human",
            "GUI-47",
            "bright-field",
            "codex",
            3_725_000,
        ),
        pipeline_row(
            3,
            "implement",
            "failed",
            "GUI-31",
            "old-branch",
            "codex",
            86_400_000,
        ),
        pipeline_row(
            4,
            "review",
            "queued",
            "GUI-39",
            "quiet-river",
            "reviewer",
            90_000,
        ),
        pipeline_row(
            5,
            "review",
            "pr_open",
            "GUI-40",
            "calm-lake",
            "reviewer",
            20 * 60_000,
        ),
        pipeline_row(
            6,
            "land",
            "done",
            "GUI-35",
            "swift-bay",
            "lander",
            2 * 86_400_000,
        ),
    ]
}

pub fn pipeline_open(r: &mut Rig) {
    calm(r);
    r.app.daemon_features.pipeline_v1 = true;
    r.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Pipeline,
        epoch: 1,
        rev: 1,
        stale: Some(false),
        stale_since_ms: None,
        body: ViewBody::Pipeline(thegn_proto::view::PipelineView {
            rows: pipeline_rows(),
            truncated: false,
        }),
    }));
    r.app.set_fixed_wall_ms(Some(SCENE_NOW as u64));
    r.act(UiAction::OpenPipelineBoard);
}

pub fn pipeline_stale(r: &mut Rig) {
    pipeline_open(r);
    r.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Pipeline,
        epoch: 1,
        rev: 2,
        stale: Some(true),
        stale_since_ms: Some(SCENE_NOW as u64 - 100_000),
        body: ViewBody::Pipeline(thegn_proto::view::PipelineView {
            rows: pipeline_rows(),
            truncated: true,
        }),
    }));
}

pub fn pipeline_refused(r: &mut Rig) {
    calm(r);
    r.app.daemon_features.pipeline_v1 = true;
    r.update(UiEvent::Net(NetEvent::Notice(
        "refused (forbidden_topic:pipeline): denied".into(),
    )));
    r.act(UiAction::OpenPipelineBoard);
}

pub fn pipeline_empty(r: &mut Rig) {
    calm(r);
    r.app.daemon_features.pipeline_v1 = true;
    r.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Pipeline,
        epoch: 1,
        rev: 1,
        stale: None,
        stale_since_ms: None,
        body: ViewBody::Pipeline(Default::default()),
    }));
    r.act(UiAction::OpenPipelineBoard);
}

pub fn shares_open(r: &mut Rig) {
    calm(r);
    r.app.daemon_features.shares_v1 = true;
    let data = thegn_proto::view::SharesView {
        items: vec![
            thegn_proto::view::ShareViewItem {
                kind: "share".into(),
                target: "port 3000".into(),
                url: Some("https://preview.example.test/app".into()),
                expires_at_ms: Some(1_800_000_060_000),
                worktree: "/work/merry-stream".into(),
                ..Default::default()
            },
            thegn_proto::view::ShareViewItem {
                kind: "forward".into(),
                target: "8080 → 18080".into(),
                url: None,
                expires_at_ms: None,
                worktree: "/work/quiet-river".into(),
                ..Default::default()
            },
            thegn_proto::view::ShareViewItem {
                kind: "share".into(),
                target: "port 5173".into(),
                url: Some(
                    "https://docs.example.test/preview/very/long/path/that/keeps/going".into(),
                ),
                expires_at_ms: Some(1_800_003_600_000),
                worktree: "/work/bright-field".into(),
                ..Default::default()
            },
        ],
        truncated: false,
    };
    r.app.set_fixed_wall_ms(Some(1_800_000_000_000));
    r.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Shares,
        epoch: 1,
        rev: 1,
        stale: Some(false),
        stale_since_ms: None,
        body: ViewBody::Shares(data),
    }));
    r.act(UiAction::OpenShares);
}

pub fn shares_refused(r: &mut Rig) {
    calm(r);
    r.app.daemon_features.shares_v1 = true;
    r.update(UiEvent::Net(NetEvent::Notice(
        "refused (forbidden_topic:shares): denied".into(),
    )));
    r.act(UiAction::OpenShares);
}

pub fn shares_empty(r: &mut Rig) {
    calm(r);
    r.app.daemon_features.shares_v1 = true;
    r.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Shares,
        epoch: 1,
        rev: 1,
        stale: None,
        stale_since_ms: None,
        body: ViewBody::Shares(Default::default()),
    }));
    r.act(UiAction::OpenShares);
}

/// Metrics targets and the shell's most recent client frame statistics.
pub fn monitor_open(r: &mut Rig) {
    monitor_data(r);
    r.act(UiAction::OpenMonitor);
}

/// The calendar scenes' clock: 2027-03-10T12:00:00Z, four days before the US
/// changes clocks and eighteen before Europe does.
const CAL_NOW: u64 = 1_804_680_000_000;
/// 2027-03-14T10:00:00Z: Los Angeles goes from -8 to -7.
const LA_CHANGE: i64 = 1_805_018_400_000;
/// 2027-03-28T01:00:00Z: Berlin goes from +1 to +2.
const BERLIN_CHANGE: i64 = 1_806_195_600_000;

fn cal_event(title: &str, calendar: &str, when: serde_json::Value) -> serde_json::Value {
    serde_json::json!({ "title": title, "calendar": calendar, "when": when })
}

fn cal_timed(date: &str, start: u32, end_date: &str, end: u32) -> serde_json::Value {
    serde_json::json!({ "all_day": false, "start_date": date, "start_minute": start, "end_date": end_date, "end_minute": end })
}

fn cal_all_day(date: &str, end_date: &str) -> serde_json::Value {
    serde_json::json!({ "all_day": true, "start_date": date, "end_date": end_date })
}

/// March 2027 as the daemon would send it to a user in Los Angeles.
fn calendar_body() -> thegn_proto::view::CalendarView {
    use thegn_proto::view::{CalendarClockZone, CalendarDayView, CalendarView};
    let day = |date: &str, events: Vec<serde_json::Value>| CalendarDayView {
        date: date.into(),
        events,
    };
    let planning = cal_event(
        "Quarterly planning",
        "work",
        cal_all_day("2027-03-10", "2027-03-11"),
    );
    let deploy = cal_event(
        "Deploy window",
        "ops",
        cal_timed("2027-03-10", 23 * 60, "2027-03-11", 90),
    );
    let offsite = cal_event(
        "Team offsite",
        "work",
        cal_all_day("2027-03-15", "2027-03-18"),
    );
    let clock = |label: &str,
                 zone: &str,
                 format: &str,
                 offset: i32,
                 next: Option<i64>,
                 after: Option<i32>,
                 home: bool| CalendarClockZone {
        label: label.into(),
        zone: zone.into(),
        format: format.into(),
        show_date: false,
        is_home: home,
        utc_offset_minutes: offset,
        next_transition_at_ms: next,
        offset_after_minutes: after,
    };
    CalendarView {
        year: 2027,
        month: 3,
        grid_start: "2027-03-01".into(),
        grid_end: "2027-04-04".into(),
        week_start: "monday".into(),
        show_agenda: true,
        agenda_rows: 5,
        show_markers: true,
        has_sources: true,
        home_zone: "America/Los_Angeles".into(),
        home_utc_offset_minutes: -480,
        home_next_transition_at_ms: Some(LA_CHANGE),
        home_offset_after_minutes: Some(-420),
        clocks: vec![
            clock(
                "home",
                "America/Los_Angeles",
                "h24",
                -480,
                Some(LA_CHANGE),
                Some(-420),
                true,
            ),
            clock(
                "berlin",
                "Europe/Berlin",
                "h24",
                60,
                Some(BERLIN_CHANGE),
                Some(120),
                false,
            ),
            clock("kolkata", "Asia/Kolkata", "h24", 330, None, None, false),
            clock("tokyo", "Asia/Tokyo", "h24", 540, None, None, false),
        ],
        days: vec![
            day(
                "2027-03-02",
                vec![cal_event(
                    "Dentist",
                    "home",
                    cal_timed("2027-03-02", 8 * 60 + 30, "2027-03-02", 9 * 60 + 30),
                )],
            ),
            day(
                "2027-03-10",
                vec![
                    deploy.clone(),
                    cal_event(
                        "Design review",
                        "work",
                        cal_timed("2027-03-10", 13 * 60, "2027-03-10", 14 * 60 + 30),
                    ),
                    planning,
                    cal_event(
                        "Standup",
                        "work",
                        cal_timed("2027-03-10", 9 * 60 + 30, "2027-03-10", 10 * 60),
                    ),
                ],
            ),
            day("2027-03-11", vec![deploy]),
            day("2027-03-15", vec![offsite.clone()]),
            day("2027-03-16", vec![offsite.clone()]),
            day("2027-03-17", vec![offsite]),
            day(
                "2027-03-22",
                vec![cal_event(
                    "Release",
                    "ops",
                    cal_timed("2027-03-22", 10 * 60, "2027-03-22", 11 * 60),
                )],
            ),
        ],
        ..Default::default()
    }
}

fn calendar_publish(r: &mut Rig, stale: Option<bool>, since: Option<u64>) {
    calm(r);
    r.app.set_fixed_wall_ms(Some(CAL_NOW));
    r.app.daemon_features.calendar_v1 = true;
    r.app.daemon_features.views_v1 = true;
    r.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Calendar {
            year: 2027,
            month: 3,
        },
        epoch: 1,
        rev: 1,
        stale,
        stale_since_ms: since,
        body: ViewBody::Calendar(Box::new(calendar_body())),
    }));
}

/// Calendar month, selected day, event agenda and configured clocks.
pub fn calendar_open(r: &mut Rig) {
    calendar_publish(r, Some(false), None);
    r.act(UiAction::OpenCalendar);
}

/// The same month, last known and five minutes old.
pub fn calendar_stale(r: &mut Rig) {
    calendar_publish(r, Some(true), Some(CAL_NOW - 5 * 60_000));
    r.act(UiAction::OpenCalendar);
}

/// A month the daemon refused.
pub fn calendar_refused(r: &mut Rig) {
    calm(r);
    r.app.set_fixed_wall_ms(Some(CAL_NOW));
    r.app.daemon_features.calendar_v1 = true;
    r.app.daemon_features.views_v1 = true;
    r.update(UiEvent::Net(NetEvent::Notice(
        "refused (forbidden_topic:calendar:2027-03): denied".into(),
    )));
    r.act(UiAction::OpenCalendar);
}

/// The metrics topic and client frame figures, with the overlay still shut.
pub fn monitor_data(r: &mut Rig) {
    calm(r);
    r.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Metrics,
        epoch: 1,
        rev: 1,
        stale: Some(false),
        stale_since_ms: None,
        body: ViewBody::Metrics(demo::widgets::metrics()),
    }));
    r.facts.presented = 1240;
    r.facts.skipped = 37;
    r.facts.cpu_p50_ms = 3.25;
    r.facts.cpu_p99_ms = 8.75;
    r.facts.cpu_samples = 240;
    r.facts.last_draws = 18;
    r.facts.last_bytes = 4096;
}

/// The right panel with the keyboard on it, on a changed file.
pub fn panel_focused(r: &mut Rig) {
    super::scenes::one_pane(r);
    calm(r);
    r.app.daemon_features.git_index_v1 = true;
    r.act(UiAction::FocusPanel);
    // The three sync buttons, "Unstage all", the first file, the second.
    for _ in 0..6 {
        press(r, Key::Down);
    }
}

/// The right-click menu of a changed file: stage, unstage, discard, each
/// gated by the file's own status.
pub fn panel_file_menu(r: &mut Rig) {
    super::scenes::one_pane(r);
    calm(r);
    r.app.daemon_features.git_index_v1 = true;
    r.act(UiAction::FocusPanel);
    // The three sync buttons, "Unstage all", the first file, the second.
    for _ in 0..6 {
        press(r, Key::Down);
    }
    press(r, Key::Char('m'));
}

/// Discard from the panel on an untracked file: the confirmation says the
/// file will be deleted, in full, wrapped to the box.
pub fn panel_discard_confirm(r: &mut Rig) {
    super::scenes::one_pane(r);
    calm(r);
    r.app.daemon_features.git_index_v1 = true;
    r.app.daemon_features.git_discard_v1 = true;
    r.act(UiAction::FocusPanel);
    // The sync buttons, "Unstage all", then the four files: the last is untracked.
    for _ in 0..8 {
        press(r, Key::Down);
    }
    press(r, Key::Char('d'));
}

/// The panel with the keyboard on the pull request row.
pub fn panel_focused_pr(r: &mut Rig) {
    super::scenes::one_pane(r);
    calm(r);
    r.act(UiAction::FocusPanel);
    press(r, Key::PageDown);
}

/// The usage topic refused: the overlay says so, and shows no figures.
pub fn usage_refused(r: &mut Rig) {
    calm(r);
    r.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Usage,
        epoch: 1,
        rev: 1,
        stale: Some(false),
        stale_since_ms: None,
        body: ViewBody::Usage(demo::widgets::usage()),
    }));
    r.update(UiEvent::Net(NetEvent::Notice(
        "refused (forbidden_topic:usage): denied".into(),
    )));
    r.act(UiAction::OpenUsage);
}

/// "Paste from register" over a shell, with three registers filled.
pub fn register_picker(r: &mut Rig) {
    r.attach_demo("build-7f3a", 14);
    r.open_demo_shell(UiAction::SplitRight);
    calm(r);
    let mut cfg = r.app.prefs().clone();
    cfg.registers
        .insert('a', "git rebase --onto main feature~3 feature".into());
    cfg.registers
        .insert('b', "cargo nextest run -p thegn-gui\n--no-fail-fast".into());
    cfg.registers
        .insert('"', "cargo nextest run -p thegn-gui\n--no-fail-fast".into());
    r.app.set_prefs(cfg);
    r.act(UiAction::PasteRegister);
}

/// The usage overlay scrolled down: the lower accounts, the upper rows gone.
pub fn usage_scrolled(r: &mut Rig) {
    usage_open(r);
    for _ in 0..4 {
        press(r, Key::Down);
    }
}

/// The monitor over a stale scrape, so the targets are dimmed and dated while
/// the client's own block stays live.
pub fn monitor_stale(r: &mut Rig) {
    calm(r);
    const NOW: u64 = 1_800_000_000_000;
    r.app.set_fixed_wall_ms(Some(NOW));
    r.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Metrics,
        epoch: 1,
        rev: 1,
        stale: Some(true),
        stale_since_ms: Some(NOW - 90_000),
        body: ViewBody::Metrics(demo::widgets::metrics()),
    }));
    r.facts.presented = 3;
    r.facts.skipped = 1;
    r.facts.cpu_samples = 3;
    r.facts.cpu_p50_ms = 18.4;
    r.facts.cpu_p99_ms = 18.4;
    r.act(UiAction::OpenMonitor);
}

/// The panel walked to its last item in whatever window the rig has: the
/// column scrolled, the focused row on screen.
pub fn panel_scrolled(r: &mut Rig) {
    super::scenes::one_pane(r);
    calm(r);
    r.act(UiAction::FocusPanel);
    // The user sees the panel before walking it: the scroll keeps the focused
    // row on screen from where the last frame put the rows.
    r.settle(80);
    press(r, Key::End);
}

/// Global search with grouped file matches and a visible highlighted query.
pub fn global_search(r: &mut Rig) {
    calm(r);
    r.update(UiEvent::Net(NetEvent::Features(DaemonFeatures {
        search_v1: true,
        ..Default::default()
    })));
    r.act(UiAction::SearchFiles);
    type_text(r, "main");
    press(r, Key::Enter);
    let generation = match r.app.overlay() {
        Some(thegn_gui::surfaces::Overlay::Search(state)) => state.generation,
        _ => 0,
    };
    r.update(UiEvent::Net(NetEvent::SearchQueryResult {
        generation,
        result: Ok(SearchQueryReply {
            results: vec![
                SearchResultRow {
                    path: "src/main.rs".into(),
                    line: 18,
                    column: 5,
                    preview: "fn main() {".into(),
                    replacement: None,
                    worktree: "/demo/alpha".into(),
                },
                SearchResultRow {
                    path: "src/main.rs".into(),
                    line: 24,
                    column: 9,
                    preview: "run_main();".into(),
                    replacement: None,
                    worktree: "/demo/alpha".into(),
                },
                SearchResultRow {
                    path: "src/lib.rs".into(),
                    line: 3,
                    column: 1,
                    preview: "mod main;".into(),
                    replacement: None,
                    worktree: "/demo/alpha".into(),
                },
            ],
            offset: 0,
            truncated: false,
        }),
    }));
}

/// The daemon launch catalog picker with all row kinds and one disabled entry.
pub fn launch_picker(r: &mut Rig) {
    calm(r);
    r.act(UiAction::FocusSidebar);
    r.update(UiEvent::Net(NetEvent::LaunchFeature(true)));
    let fx = r.act(UiAction::LaunchMenu);
    let generation = fx
        .into_iter()
        .find_map(|e| match e {
            thegn_gui::app::Effect::Net(thegn_gui::net::NetCmd::LaunchCatalog { generation }) => {
                Some(generation)
            }
            _ => None,
        })
        .expect("launch picker requests catalog");
    r.update(UiEvent::Net(NetEvent::LaunchCatalogResult {
        generation,
        result: Ok(thegn_proto::control_dto::LaunchCatalogReply {
            entries: vec![
                thegn_proto::control_dto::LaunchCatalogEntry {
                    id: "preset:review".into(),
                    label: "Code review".into(),
                    kind: "preset".into(),
                    description: "Two panes for review and tests".into(),
                    launchable: true,
                },
                thegn_proto::control_dto::LaunchCatalogEntry {
                    id: "agent:claude".into(),
                    label: "Claude".into(),
                    kind: "agent".into(),
                    description: "Interactive coding agent".into(),
                    launchable: true,
                },
                thegn_proto::control_dto::LaunchCatalogEntry {
                    id: "tool:lazygit".into(),
                    label: "Lazygit".into(),
                    kind: "tool".into(),
                    description: "Git terminal interface".into(),
                    launchable: true,
                },
                thegn_proto::control_dto::LaunchCatalogEntry {
                    id: "shell".into(),
                    label: "Shell".into(),
                    kind: "shell".into(),
                    description: "Interactive shell".into(),
                    launchable: true,
                },
                thegn_proto::control_dto::LaunchCatalogEntry {
                    id: "tool:missing".into(),
                    label: "Unavailable tool".into(),
                    kind: "tool".into(),
                    description: "Not configured on this daemon".into(),
                    launchable: false,
                },
            ],
        }),
    }));
}

/// The Exec route's typed no_scope refusal, with the picker left open.
pub fn launch_exec_refused(r: &mut Rig) {
    launch_picker(r);
    press(r, Key::Enter);
    let generation = match r.app.overlay() {
        Some(thegn_gui::surfaces::Overlay::Launch(state)) => state.generation,
        _ => 0,
    };
    r.update(UiEvent::Net(NetEvent::LaunchOpenResult {
        generation,
        result: Err(thegn_gui::net::MutationError {
            code: Some("no_scope".into()),
            message: "missing required scope: exec".into(),
        }),
    }));
}

/// The guarded replacement confirm, initially focused on Cancel.
pub fn search_replace_confirm(r: &mut Rig) {
    calm(r);
    r.update(UiEvent::Net(NetEvent::Features(DaemonFeatures {
        search_v1: true,
        ..Default::default()
    })));
    r.act(UiAction::SearchReplaceOpen);
    type_text(r, "main");
    press(r, Key::Tab);
    type_text(r, "start");
    press(r, Key::Enter);
    let generation = match r.app.overlay() {
        Some(thegn_gui::surfaces::Overlay::Search(state)) => state.generation,
        _ => 0,
    };
    r.update(UiEvent::Net(NetEvent::SearchReplaceResult {
        generation,
        result: Ok(SearchReplaceReply {
            plan_id: "demo-plan-01".into(),
            replacements: vec![
                SearchResultRow {
                    path: "src/main.rs".into(),
                    line: 18,
                    column: 5,
                    preview: "fn main() {".into(),
                    replacement: Some("fn start() {".into()),
                    worktree: "/demo/alpha".into(),
                },
                SearchResultRow {
                    path: "src/lib.rs".into(),
                    line: 3,
                    column: 1,
                    preview: "mod main;".into(),
                    replacement: Some("mod start;".into()),
                    worktree: "/demo/alpha".into(),
                },
            ],
            applied: 0,
            files: Vec::new(),
        }),
    }));
    press(r, Key::Enter);
}

/// The generation of the search overlay's latest request.
fn search_generation(r: &Rig) -> u64 {
    match r.app.overlay() {
        Some(thegn_gui::surfaces::Overlay::Search(state)) => state.generation,
        _ => 0,
    }
}

/// A preview confirmed and applied: one file written, one not.
pub fn search_replace_applied(r: &mut Rig) {
    search_replace_confirm(r);
    press(r, Key::Right);
    press(r, Key::Enter);
    let generation = search_generation(r);
    r.update(UiEvent::Net(NetEvent::SearchReplaceResult {
        generation,
        result: Ok(SearchReplaceReply {
            plan_id: "demo-plan-01".into(),
            replacements: Vec::new(),
            applied: 1,
            files: vec![
                thegn_proto::control_dto::SearchApplyFile {
                    path: "src/main.rs".into(),
                    applied: 1,
                    error: None,
                },
                thegn_proto::control_dto::SearchApplyFile {
                    path: "src/lib.rs".into(),
                    applied: 0,
                    error: Some("the final rename failed: permission denied".into()),
                },
            ],
        }),
    }));
}

/// An apply the daemon refused because the files moved on since the preview.
pub fn search_replace_stale(r: &mut Rig) {
    search_replace_confirm(r);
    press(r, Key::Right);
    press(r, Key::Enter);
    let generation = search_generation(r);
    r.update(UiEvent::Net(NetEvent::SearchReplaceResult {
        generation,
        result: Err(thegn_gui::net::MutationError {
            code: Some("failed_precondition".into()),
            message: "plan does not match the files".into(),
        }),
    }));
}

/// A glob the daemon would refuse, stopped in its field before any request.
pub fn search_invalid_glob(r: &mut Rig) {
    calm(r);
    r.update(UiEvent::Net(NetEvent::Features(DaemonFeatures {
        search_v1: true,
        ..Default::default()
    })));
    r.act(UiAction::SearchFiles);
    type_text(r, "main");
    press(r, Key::Tab);
    type_text(r, "/etc/*");
}

/// The theme builder on the muted-text role, after a lighter nudge and a
/// base the user changed to nord.
pub fn theme_builder(r: &mut Rig) {
    calm(r);
    r.act(UiAction::ThemeBuilderOpen);
    press_with(r, Key::Right, Mods::ALT);
    for _ in 0..10 {
        press(r, Key::Down);
    }
    press_with(r, Key::Up, Mods::ALT);
    press_with(r, Key::Up, Mods::ALT);
}

/// A half-typed colour and a name that cannot be saved.
pub fn theme_builder_invalid(r: &mut Rig) {
    calm(r);
    r.act(UiAction::ThemeBuilderOpen);
    for _ in 0..7 {
        press(r, Key::Down);
    }
    type_text(r, "#12");
    press(r, Key::Tab);
    type_text(r, "My Theme!");
}
