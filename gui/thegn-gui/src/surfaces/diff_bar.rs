//! What the diff surface's buttons are, and whether each may be used.
//!
//! One pure function of the surface state decides **both** how a button is
//! painted (label, enabled, selected) and whether a click or a key may act on
//! it, and says **why** it is off in the words the screen and the screen
//! reader both use. The view, the click handler, the key handler and the
//! accessibility tree all ask here, so they cannot disagree.
//!
//! The three views of the file list are named for what they compare:
//!
//! | Button     | `against` | Compares                         | Staging acts on |
//! |------------|-----------|----------------------------------|-----------------|
//! | `Branch`   | `base`    | worktree with the branch's base  | nothing (read)  |
//! | `Unstaged` | `index`   | worktree with the index          | stages          |
//! | `Staged`   | `head`    | the index with `HEAD`            | unstages        |
//!
//! The commit message editor's preview is always the **index** (what a commit
//! takes), whichever view is open.

use thegn_proto::control_dto::{GitDiffAgainst, GitStageHunk, GitStageTarget};

use super::diff::{DiffMode, DiffState, FileLoad};
use super::stale;

/// The hit codes of the diff surface's buttons (`SurfaceHit::Action`).
pub mod code {
    /// Stage the selected file.
    pub const STAGE: u8 = 0;
    /// Unstage the selected file.
    pub const UNSTAGE: u8 = 1;
    /// Discard the selected file's worktree changes (opens a confirmation).
    pub const DISCARD: u8 = 2;
    /// Flip unified and side by side.
    pub const LAYOUT: u8 = 3;
    /// Fetch.
    pub const FETCH: u8 = 4;
    /// Pull (confirms).
    pub const PULL: u8 = 5;
    /// Push (confirms).
    pub const PUSH: u8 = 6;
    /// Commit the index with the message.
    pub const COMMIT: u8 = 7;
    /// The next page of hunks.
    pub const MORE_HUNKS: u8 = 8;
    /// The next page of files.
    pub const MORE_FILES: u8 = 9;
    /// Show the branch view.
    pub const VIEW_BRANCH: u8 = 10;
    /// Stage or unstage the selected hunk.
    pub const HUNK: u8 = 11;
    /// Stage or unstage the selected lines.
    pub const LINES: u8 = 12;
    /// Unstage everything.
    pub const UNSTAGE_ALL: u8 = 13;
    /// Show the unstaged view.
    pub const VIEW_UNSTAGED: u8 = 14;
    /// Show the staged view.
    pub const VIEW_STAGED: u8 = 15;
}

/// The reason shown when the daemon lacks the index routes.
pub const NEEDS_INDEX: &str = "this daemon has no git index controls (git-index.v1)";
pub const NEEDS_REVIEWED_DISCARD: &str =
    "this daemon does not support reviewed discard (git-discard.v1)";

/// What the bar needs from outside the diff's own state.
#[derive(Clone, Copy, Debug)]
pub struct Env<'a> {
    /// The daemon advertised `git-index.v1`.
    pub index_v1: bool,
    /// The daemon safely handles reviewed discards.
    pub reviewed_discard: bool,
    /// The worktree's git data is stale.
    pub stale: bool,
    /// A git operation is running anywhere (the panel's too).
    pub git_busy: Option<&'a str>,
    /// The staged paths the panel reported (`None`: not known).
    pub staged: Option<&'a [String]>,
}

/// A button's weight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Weight {
    /// An ordinary outlined button.
    Plain,
    /// The one filled button of the bar (Commit).
    Primary,
}

/// One button.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    /// Its hit code (see [`code`]).
    pub code: u8,
    /// What it says.
    pub label: String,
    /// Whether it can be used now.
    pub enabled: bool,
    /// Why not, when it cannot.
    pub reason: Option<String>,
    /// The current one of a set of views.
    pub selected: bool,
    /// Its weight.
    pub weight: Weight,
}

impl Item {
    fn new(code: u8, label: &str) -> Self {
        Self {
            code,
            label: label.into(),
            enabled: true,
            reason: None,
            selected: false,
            weight: Weight::Plain,
        }
    }

    fn unless(mut self, why: Option<String>) -> Self {
        if let Some(why) = why {
            self.enabled = false;
            self.reason = Some(why);
        }
        self
    }
}

/// The first reason a mutation is off: the daemon, a refresh to wait for, a
/// running operation.
fn blocked(s: &DiffState, env: &Env<'_>, needs_index: bool) -> Option<String> {
    if needs_index && !env.index_v1 {
        return Some(NEEDS_INDEX.into());
    }
    if env.stale {
        return Some(stale::MUTATION_REASON.into());
    }
    if let Some(op) = s.busy.as_deref().or(env.git_busy) {
        return Some(format!("{op} is in progress"));
    }
    None
}

/// Where the selection stands, for hunk and line staging: the diff must be
/// ready, name a fingerprint, and have a hunk to act on.
fn hunk_problem(s: &DiffState) -> Option<String> {
    let FileLoad::Ready(body) = &s.file else {
        return Some("the diff is still loading".into());
    };
    if s.diff_id.is_empty() {
        return Some("waiting for the diff's fingerprint".into());
    }
    match body.hunks.get(s.hunk_selected) {
        None => Some("this file has no hunk to select".into()),
        Some(h) if h.truncated => Some("this hunk was cut to fit the reply".into()),
        Some(_) => None,
    }
}

/// The staging target of a view: the unstaged view stages, the staged view
/// unstages, the branch view does neither.
pub fn stage_target(against: GitDiffAgainst) -> Option<GitStageTarget> {
    match against {
        GitDiffAgainst::Index => Some(GitStageTarget::Unstaged),
        GitDiffAgainst::Head => Some(GitStageTarget::Staged),
        GitDiffAgainst::Base => None,
    }
}

/// What a hunk or line staging request is made of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinesPlan {
    /// The file.
    pub path: String,
    /// Stage (from the unstaged view) or unstage (from the staged view).
    pub target: GitStageTarget,
    /// The fingerprint the diff on screen was read under.
    pub diff_id: String,
    /// The hunk and, for a selection, its rows.
    pub hunks: Vec<GitStageHunk>,
}

/// The request for the whole selected hunk (`lines = false`) or the selected
/// rows of it, or why there is none.
pub fn lines_plan(s: &DiffState, env: &Env<'_>, lines: bool) -> Result<LinesPlan, String> {
    if let Some(why) = blocked(s, env, true) {
        return Err(why);
    }
    let Some(target) = stage_target(s.against) else {
        return Err("switch to Unstaged or Staged to stage parts of a file".into());
    };
    if let Some(why) = hunk_problem(s) {
        return Err(why);
    }
    let Some(file) = s.selected_file() else {
        return Err("select a changed file first".into());
    };
    let range = if lines {
        if s.mode != DiffMode::Unified {
            return Err("select lines in the unified view".into());
        }
        let rows = match &s.file {
            FileLoad::Ready(b) => b.hunks.get(s.hunk_selected).map_or(0, |h| h.lines.len()),
            _ => 0,
        };
        let Some(range) = super::diff::selected_line_range(s.line_anchor, s.line_selected, rows)
        else {
            return Err("select lines first (click a line, Shift+click or Shift+Up/Down)".into());
        };
        Some(vec![range])
    } else {
        None
    };
    Ok(LinesPlan {
        path: file.path.clone(),
        target,
        diff_id: s.diff_id.clone(),
        hunks: vec![GitStageHunk {
            index: s.hunk_selected,
            lines: range,
        }],
    })
}

/// A file the user is about to discard, as the daemon needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Discard {
    /// Path relative to the worktree.
    pub path: String,
    /// An untracked file (discarding it deletes it).
    pub untracked: bool,
    /// The blob id the client observed.
    pub blob: String,
}

/// The reason a file with this `blob` cannot be discarded, if it cannot.
pub fn discard_gap(blob: &str) -> Option<String> {
    blob.is_empty().then(|| {
        "the daemon sent no content id for this file (deleted, a symlink, a directory or past \
         its first 200 rows)"
            .into()
    })
}

/// The files a discard from the diff would name, or why it cannot be made.
pub fn discard_plan(s: &DiffState, env: &Env<'_>) -> Result<Vec<Discard>, String> {
    if let Some(why) = blocked(s, env, true) {
        return Err(why);
    }
    if !env.reviewed_discard {
        return Err(NEEDS_REVIEWED_DISCARD.into());
    }
    if s.against != GitDiffAgainst::Index {
        return Err("discard works on the Unstaged view: it drops worktree changes".into());
    }
    let Some(file) = s.selected_file() else {
        return Err("select a changed file first".into());
    };
    // A file with no content id names that gap before anything else: nothing
    // loaded can match an id the daemon never sent.
    if let Some(why) = discard_gap(&file.blob) {
        return Err(why);
    }
    let FileLoad::Ready(preview) = &s.file else {
        return Err("load this file's Unstaged preview before discarding it".into());
    };
    if preview.path != file.path || preview.blob != file.blob {
        return Err("the loaded preview no longer matches the selected file and content".into());
    }
    Ok(vec![Discard {
        path: file.path.clone(),
        untracked: false,
        blob: file.blob.clone(),
    }])
}

/// The first row of buttons: what acts on the selection and on the repository.
pub fn bar(s: &DiffState, env: &Env<'_>) -> Vec<Item> {
    let mut v = Vec::new();
    let has_file = s.selected_file().is_some();
    let no_file = (!has_file).then(|| "select a changed file first".to_owned());
    if s.against == GitDiffAgainst::Head {
        v.push(
            Item::new(code::UNSTAGE, "Unstage file")
                .unless(blocked(s, env, true).or(no_file.clone())),
        );
    } else {
        v.push(Item::new(code::STAGE, "Stage file").unless(blocked(s, env, false).or(no_file)));
    }
    if env.index_v1 {
        if let Some(target) = stage_target(s.against) {
            let (hunk, lines) = match target {
                GitStageTarget::Unstaged => ("Stage hunk", "Stage lines"),
                GitStageTarget::Staged => ("Unstage hunk", "Unstage lines"),
            };
            v.push(Item::new(code::HUNK, hunk).unless(lines_plan(s, env, false).err()));
            v.push(Item::new(code::LINES, lines).unless(lines_plan(s, env, true).err()));
        }
        if s.against == GitDiffAgainst::Head {
            let nothing = env
                .staged
                .is_some_and(<[String]>::is_empty)
                .then(|| "nothing is staged".to_owned());
            v.push(
                Item::new(code::UNSTAGE_ALL, "Unstage all")
                    .unless(blocked(s, env, true).or(nothing)),
            );
        }
        v.push(Item::new(code::DISCARD, "Discard…").unless(discard_plan(s, env).err()));
    }
    for (c, label) in [
        (code::FETCH, "Fetch"),
        (code::PULL, "Pull"),
        (code::PUSH, "Push"),
    ] {
        // Fetch changes nothing the user sees as theirs, so a stale view does
        // not hold it back; pull and push act on the data shown.
        let why = if c == code::FETCH {
            s.busy
                .as_deref()
                .or(env.git_busy)
                .map(|op| format!("{op} is in progress"))
        } else {
            blocked(s, env, false)
        };
        v.push(Item::new(c, label).unless(why));
    }
    v
}

/// The commit button: it needs a message, live data and a non-empty index.
pub fn commit(s: &DiffState, env: &Env<'_>) -> Item {
    let why = blocked(s, env, false)
        .or_else(|| {
            s.message
                .text()
                .trim()
                .is_empty()
                .then(|| "write a commit message first".into())
        })
        .or_else(|| {
            env.staged
                .is_some_and(<[String]>::is_empty)
                .then(|| "nothing is staged: stage files first".into())
        });
    let mut item = Item::new(code::COMMIT, "Commit").unless(why);
    item.weight = Weight::Primary;
    item
}

/// The second row: which comparison the list shows, the layout, and paging.
pub fn views(s: &DiffState, env: &Env<'_>) -> Vec<Item> {
    let mut v = Vec::new();
    let idle = s.busy.is_none() && env.git_busy.is_none();
    if env.index_v1 {
        for (c, label, against) in [
            (code::VIEW_BRANCH, "Branch", GitDiffAgainst::Base),
            (code::VIEW_UNSTAGED, "Unstaged", GitDiffAgainst::Index),
            (code::VIEW_STAGED, "Staged", GitDiffAgainst::Head),
        ] {
            let mut item = Item::new(c, label)
                .unless((!idle).then(|| "wait for the operation in progress to finish".to_owned()));
            item.selected = s.against == against;
            v.push(item);
        }
    }
    v.push(Item::new(
        code::LAYOUT,
        match s.mode {
            DiffMode::Unified => "Side by side",
            DiffMode::SideBySide => "Unified",
        },
    ));
    if matches!(&s.file, FileLoad::Ready(b) if b.next_offset.is_some()) {
        v.push(
            Item::new(code::MORE_HUNKS, "More hunks")
                .unless((!idle || s.hunk_page_pending).then(|| "loading".to_owned())),
        );
    }
    if s.next_file_offset.is_some() {
        v.push(
            Item::new(code::MORE_FILES, "More files")
                .unless((!idle || s.file_page_pending).then(|| "loading".to_owned())),
        );
    }
    v
}

/// The button with `code`, wherever it is (first row, second row or commit).
pub fn item(s: &DiffState, env: &Env<'_>, code: u8) -> Option<Item> {
    if code == self::code::COMMIT {
        return Some(commit(s, env));
    }
    bar(s, env)
        .into_iter()
        .chain(views(s, env))
        .find(|i| i.code == code)
}

/// What a header line under the buttons says when nothing else needs saying:
/// the view's meaning, in a sentence.
pub fn caption_for(against: GitDiffAgainst, index_v1: bool) -> &'static str {
    if !index_v1 {
        return "Git index controls are not available on this daemon";
    }
    match against {
        GitDiffAgainst::Base => {
            "Branch: your worktree against its base · staging is in the Unstaged and Staged views"
        }
        GitDiffAgainst::Index => {
            "Unstaged: worktree against the index · click a line, Shift+click or Shift+↑/↓ for a range"
        }
        GitDiffAgainst::Head => "Staged: the index against HEAD · this is what a commit takes",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_proto::control_dto::{
        GitDiffFile, GitDiffFileBody, GitDiffHunk, GitDiffLine, GitDiffLineKind,
    };

    fn env() -> Env<'static> {
        Env {
            index_v1: true,
            reviewed_discard: true,
            stale: false,
            git_busy: None,
            staged: None,
        }
    }

    fn state(against: GitDiffAgainst) -> DiffState {
        let mut s = DiffState::new("/w".into());
        s.against = against;
        s.diff_id = "f".repeat(64);
        s.files = vec![GitDiffFile {
            path: "a.rs".into(),
            old_path: None,
            is_submodule: false,
            additions: 2,
            deletions: 1,
            hunks: 1,
            blob: "bb".into(),
        }];
        let line = |kind, text: &str| GitDiffLine {
            kind,
            text: text.into(),
            old_lineno: None,
            new_lineno: None,
        };
        s.file = FileLoad::Ready(GitDiffFileBody {
            path: "a.rs".into(),
            blob: "bb".into(),
            total_hunks: 1,
            next_offset: None,
            hunks: vec![GitDiffHunk {
                header: "@@".into(),
                truncated: false,
                lines: vec![
                    line(GitDiffLineKind::Context, "a"),
                    line(GitDiffLineKind::Del, "b"),
                    line(GitDiffLineKind::Add, "c"),
                ],
            }],
        });
        s
    }

    fn find(items: &[Item], c: u8) -> Item {
        items.iter().find(|i| i.code == c).cloned().unwrap()
    }

    #[test]
    fn the_unstaged_view_stages_the_staged_view_unstages_the_branch_view_neither() {
        let e = env();
        let unstaged = bar(&state(GitDiffAgainst::Index), &e);
        assert_eq!(find(&unstaged, code::HUNK).label, "Stage hunk");
        assert_eq!(find(&unstaged, code::LINES).label, "Stage lines");
        assert!(unstaged.iter().all(|i| i.code != code::UNSTAGE_ALL));
        let staged = bar(&state(GitDiffAgainst::Head), &e);
        assert_eq!(find(&staged, code::HUNK).label, "Unstage hunk");
        assert_eq!(find(&staged, code::UNSTAGE).label, "Unstage file");
        assert!(staged.iter().any(|i| i.code == code::UNSTAGE_ALL));
        let branch = bar(&state(GitDiffAgainst::Base), &e);
        assert!(
            branch
                .iter()
                .all(|i| i.code != code::HUNK && i.code != code::LINES)
        );
        assert_eq!(find(&branch, code::STAGE).label, "Stage file");
    }

    #[test]
    fn a_line_stage_needs_a_selection_and_says_how_to_make_one() {
        let e = env();
        let mut s = state(GitDiffAgainst::Index);
        let item = find(&bar(&s, &e), code::LINES);
        assert!(!item.enabled);
        assert!(item.reason.unwrap().contains("Shift"));
        s.select_line(2, 3, false);
        s.select_line(3, 3, true);
        let plan = lines_plan(&s, &e, true).unwrap();
        assert_eq!(plan.target, GitStageTarget::Unstaged);
        assert_eq!(plan.hunks[0].lines, Some(vec![[2, 3]]));
        assert_eq!(plan.diff_id, "f".repeat(64));
    }

    #[test]
    fn lines_are_selected_in_the_unified_view_only() {
        let mut s = state(GitDiffAgainst::Index);
        s.select_line(1, 3, false);
        s.mode = DiffMode::SideBySide;
        assert!(
            lines_plan(&s, &env(), true)
                .unwrap_err()
                .contains("unified")
        );
        assert!(
            lines_plan(&s, &env(), false).is_ok(),
            "a whole hunk does not need it"
        );
    }

    #[test]
    fn a_missing_fingerprint_or_a_cut_hunk_is_never_staged() {
        let mut s = state(GitDiffAgainst::Index);
        s.diff_id.clear();
        assert!(lines_plan(&s, &env(), false).is_err());
        let mut s = state(GitDiffAgainst::Index);
        if let FileLoad::Ready(b) = &mut s.file {
            b.hunks[0].truncated = true;
        }
        assert!(lines_plan(&s, &env(), false).unwrap_err().contains("cut"));
    }

    #[test]
    fn stale_data_and_a_running_operation_turn_every_mutation_off_with_a_reason() {
        let s = state(GitDiffAgainst::Index);
        let mut e = env();
        e.stale = true;
        for i in bar(&s, &e).iter().filter(|i| i.code != code::FETCH) {
            assert!(!i.enabled, "{}", i.label);
            assert_eq!(
                i.reason.as_deref(),
                Some(stale::MUTATION_REASON),
                "{}",
                i.label
            );
        }
        assert!(
            find(&bar(&s, &e), code::FETCH).enabled,
            "a fetch is not held back"
        );
        assert!(!commit(&s, &e).enabled);
        e.stale = false;
        e.git_busy = Some("push");
        for i in bar(&s, &e) {
            assert!(!i.enabled, "{}", i.label);
            assert_eq!(i.reason.as_deref(), Some("push is in progress"));
        }
    }

    #[test]
    fn without_the_daemon_feature_the_index_controls_are_not_offered() {
        let mut e = env();
        e.index_v1 = false;
        let s = state(GitDiffAgainst::Base);
        let codes: Vec<u8> = bar(&s, &e).iter().map(|i| i.code).collect();
        assert!(!codes.contains(&code::HUNK) && !codes.contains(&code::DISCARD));
        assert!(views(&s, &e).iter().all(|i| i.code == code::LAYOUT));
        assert!(codes.contains(&code::STAGE), "the plain file stage stays");
    }

    #[test]
    fn discard_needs_the_unstaged_view_and_a_blob_and_names_the_blob() {
        let e = env();
        let s = state(GitDiffAgainst::Index);
        let plan = discard_plan(&s, &e).unwrap();
        assert_eq!(
            plan,
            vec![Discard {
                path: "a.rs".into(),
                untracked: false,
                blob: "bb".into()
            }]
        );
        let staged = state(GitDiffAgainst::Head);
        assert!(discard_plan(&staged, &e).unwrap_err().contains("Unstaged"));
        let mut blobless = state(GitDiffAgainst::Index);
        blobless.files[0].blob.clear();
        assert!(
            discard_plan(&blobless, &e)
                .unwrap_err()
                .contains("content id")
        );
        let mut stale = env();
        stale.stale = true;
        assert!(discard_plan(&s, &stale).is_err());
    }

    #[test]
    fn discard_requires_the_reviewed_discard_capability() {
        let mut e = env();
        e.reviewed_discard = false;
        assert_eq!(
            discard_plan(&state(GitDiffAgainst::Index), &e).unwrap_err(),
            NEEDS_REVIEWED_DISCARD
        );
    }

    #[test]
    fn the_view_buttons_name_what_they_compare_and_mark_the_current_one() {
        let e = env();
        let v = views(&state(GitDiffAgainst::Head), &e);
        let labels: Vec<_> = v.iter().map(|i| (i.label.as_str(), i.selected)).collect();
        assert_eq!(
            labels[..3],
            [("Branch", false), ("Unstaged", false), ("Staged", true)]
        );
        for against in [
            GitDiffAgainst::Base,
            GitDiffAgainst::Index,
            GitDiffAgainst::Head,
        ] {
            assert!(!caption_for(against, true).is_empty());
        }
        assert!(caption_for(GitDiffAgainst::Head, true).contains("commit takes"));
    }

    #[test]
    fn commit_needs_a_message_and_a_non_empty_index() {
        let mut s = state(GitDiffAgainst::Index);
        let staged = vec!["a.rs".to_string()];
        let mut e = env();
        e.staged = Some(&staged);
        assert_eq!(
            commit(&s, &e).reason.as_deref(),
            Some("write a commit message first")
        );
        s.message.set_text("fix it");
        assert!(commit(&s, &e).enabled);
        let none: Vec<String> = Vec::new();
        e.staged = Some(&none);
        assert!(commit(&s, &e).reason.unwrap().contains("nothing is staged"));
    }

    #[test]
    fn selection_moves_clamp_extend_and_remember_the_anchor() {
        let mut s = DiffState::new("/w".into());
        s.step_line(1, 5, false);
        assert_eq!(s.selection(), Some((1, 1)), "starts at the first row");
        s.step_line(2, 5, true);
        assert_eq!(s.selection(), Some((1, 3)));
        s.step_line(-9, 5, true);
        assert_eq!(s.selection(), Some((1, 1)));
        s.select_line(4, 5, false);
        s.select_line(2, 5, true);
        assert_eq!(s.selection(), Some((2, 4)), "an upward range is normalised");
        s.select_line(9, 5, false);
        assert_eq!(
            s.selection(),
            Some((2, 4)),
            "a row the hunk lacks selects nothing"
        );
        s.clear_selection();
        assert_eq!(s.selection(), None);
    }

    #[test]
    fn a_restored_place_follows_the_path_then_the_row_then_the_last() {
        let mut s = state(GitDiffAgainst::Index);
        let template = s.files[0].clone();
        let extra = |p: &str| GitDiffFile {
            path: p.into(),
            ..template.clone()
        };
        s.files = vec![extra("a.rs"), extra("b.rs"), extra("c.rs")];
        s.selected = 1;
        s.hunk_selected = 2;
        s.remember_place();
        assert_eq!(s.restored_row(), Some(1));
        s.files = vec![extra("c.rs"), extra("b.rs")];
        assert_eq!(
            s.restored_row(),
            Some(1),
            "the same path, wherever it moved"
        );
        s.files = vec![extra("c.rs"), extra("d.rs")];
        assert_eq!(s.restored_row(), Some(1), "the row it left");
        s.files = vec![extra("c.rs")];
        assert_eq!(
            s.restored_row(),
            Some(0),
            "the last row when the list shrank"
        );
        s.files.clear();
        assert_eq!(s.restored_row(), None);
    }
}
