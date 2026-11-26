//! Staging from the panel's Changes section: stage, unstage and discard the
//! focused file, and unstage everything.
//!
//! The same rules as the diff surface: nothing is sent while another git
//! operation runs or the git data is stale, unstaging needs the daemon's
//! `git-index.v1`, and a discard only ever opens the confirmation dialog,
//! naming the file and carrying the blob id the panel last listed for it.

use super::menu::{Menu, MenuAction, MenuItem};
use super::{App, Effect, NetCmd, PanelState};
use crate::actions::{PanelKey, UiAction};
use crate::net::GitFile;
use crate::surfaces::diff_bar::{Discard, NEEDS_INDEX, NEEDS_REVIEWED_DISCARD, discard_gap};
use crate::surfaces::stale;
use crate::surfaces::toast::Level;

/// What may be done to one changed file, each as `Ok` or the reason it may not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileOps {
    /// Stage the worktree changes (adds an untracked file).
    pub stage: Result<(), String>,
    /// Take the staged change out of the index.
    pub unstage: Result<(), String>,
    /// Discard the worktree changes (after a confirmation).
    pub discard: Result<(), String>,
}

/// What the file operations depend on outside the file.
#[derive(Clone, Copy, Debug)]
pub struct Env<'a> {
    /// The daemon advertised `git-index.v1`.
    pub index_v1: bool,
    /// The daemon safely handles reviewed discards.
    pub reviewed_discard: bool,
    /// The worktree's git data is stale.
    pub stale: bool,
    /// A git operation is running anywhere.
    pub git_busy: Option<&'a str>,
}

fn blocked(env: &Env<'_>) -> Option<String> {
    if env.stale {
        return Some(stale::MUTATION_REASON.into());
    }
    env.git_busy.map(|op| format!("{op} is in progress"))
}

/// What may be done to `file`.
pub fn file_ops(file: &GitFile, env: &Env<'_>) -> FileOps {
    let guard = |extra: Option<String>| match blocked(env).or(extra) {
        Some(why) => Err(why),
        None => Ok(()),
    };
    FileOps {
        stage: guard((!file.is_unstaged()).then(|| "nothing unstaged in this file".to_string())),
        unstage: guard(if !env.index_v1 {
            Some(NEEDS_INDEX.to_string())
        } else if !file.is_staged() {
            Some("nothing staged in this file".to_string())
        } else {
            None
        }),
        discard: guard(if !env.index_v1 {
            Some(NEEDS_INDEX.to_string())
        } else if !env.reviewed_discard {
            Some(NEEDS_REVIEWED_DISCARD.to_string())
        } else if file.code != " M" && !file.is_untracked() {
            Some(
                "rollback is limited to unstaged-only tracked files or untracked files; staged, deleted and renamed paths are not safe here".to_string(),
            )
        } else if !file.is_unstaged() {
            Some("no worktree changes to discard".to_string())
        } else {
            discard_gap(&file.blob)
        }),
    }
}

/// Whether "Unstage all" may be used given the listed files.
pub fn unstage_all(files: &[GitFile], env: &Env<'_>) -> Result<(), String> {
    if !env.index_v1 {
        return Err(NEEDS_INDEX.into());
    }
    if let Some(why) = blocked(env) {
        return Err(why);
    }
    if files.iter().any(GitFile::is_staged) {
        Ok(())
    } else {
        Err("nothing is staged".into())
    }
}

/// A porcelain two-letter code in words, for the accessibility tree and a
/// tooltip: `staged modified, unstaged deleted`.
pub fn status_words(code: &str) -> String {
    let word = |c: char| match c {
        'M' => Some("modified"),
        'A' => Some("added"),
        'D' => Some("deleted"),
        'R' => Some("renamed"),
        'C' => Some("copied"),
        'U' => Some("conflicted"),
        'T' => Some("type changed"),
        _ => None,
    };
    let mut c = code.chars();
    let (x, y) = (c.next().unwrap_or(' '), c.next().unwrap_or(' '));
    if code == "??" {
        return "untracked".into();
    }
    let mut parts = Vec::new();
    if let Some(w) = word(x) {
        parts.push(format!("staged {w}"));
    }
    if let Some(w) = word(y) {
        parts.push(format!("unstaged {w}"));
    }
    if parts.is_empty() {
        "changed".into()
    } else {
        parts.join(", ")
    }
}

/// `n staged · m unstaged`, for the Changes section.
pub fn counts(files: &[GitFile]) -> String {
    let staged = files.iter().filter(|f| f.is_staged()).count();
    let unstaged = files.iter().filter(|f| f.is_unstaged()).count();
    format!("{staged} staged · {unstaged} unstaged")
}

impl App {
    /// What the panel's file operations depend on, for `worktree`.
    pub(crate) fn panel_git_env(&self, worktree: &str) -> (bool, bool, Option<String>) {
        (
            self.daemon_features.git_index_v1,
            self.git_stale(worktree).is_some(),
            self.surfaces.git_busy.clone(),
        )
    }

    /// The panel's listed files for the worktree it shows.
    pub(crate) fn panel_files(&self) -> Option<(String, Vec<GitFile>)> {
        let worktree = self.panel_worktree()?;
        let Some(PanelState::Ready(data)) = self.panel.get(&worktree) else {
            return None;
        };
        Some((worktree, data.git.as_ref().ok()?.clone()))
    }

    /// The operations the panel's file `i` allows right now.
    pub(crate) fn panel_file_ops(&self, i: usize) -> Option<(GitFile, FileOps)> {
        let (worktree, files) = self.panel_files()?;
        let file = files.get(i)?.clone();
        let (index_v1, stale, busy) = self.panel_git_env(&worktree);
        let ops = file_ops(
            &file,
            &Env {
                index_v1,
                reviewed_discard: self.daemon_features.git_discard_v1,
                stale,
                git_busy: busy.as_deref(),
            },
        );
        Some((file, ops))
    }

    /// A stage, unstage or discard key (or a row's chip) on panel file `i`.
    pub(super) fn panel_file_op(&mut self, op: PanelKey, i: usize, fx: &mut Vec<Effect>) {
        let Some((worktree, _)) = self.panel_files() else {
            return;
        };
        let Some((file, ops)) = self.panel_file_ops(i) else {
            return;
        };
        let (verdict, label) = match op {
            PanelKey::Stage => (ops.stage, "stage"),
            PanelKey::Unstage => (ops.unstage, "unstage"),
            PanelKey::Discard => (ops.discard, "discard"),
            _ => return,
        };
        if let Err(why) = verdict {
            self.notify(Level::Info, &format!("{label} {}: {why}", file.path));
            return;
        }
        match op {
            PanelKey::Stage => {
                if let Some(req) = self.begin_git_op(&worktree, "stage") {
                    fx.push(Effect::Net(NetCmd::GitStage {
                        worktree,
                        paths: vec![file.path],
                        staged: true,
                        req,
                    }));
                }
            }
            PanelKey::Unstage => {
                if let Some(req) = self.begin_git_op(&worktree, "unstage") {
                    fx.push(Effect::Net(NetCmd::GitUnstage {
                        worktree,
                        paths: vec![file.path],
                        all: false,
                        req,
                    }));
                }
            }
            PanelKey::Discard => self.confirm_discard(
                &worktree,
                &[Discard {
                    untracked: file.is_untracked(),
                    path: file.path,
                    blob: file.blob,
                }],
            ),
            _ => {}
        }
        self.input_chrome();
    }

    /// Where the keyboard opens the menu of panel file `i`: just under its
    /// row, from where the last frame put it.
    pub(super) fn file_menu_anchor(&self, i: usize) -> (f32, f32) {
        let Some(panel) = self.layout().panel else {
            return self.pointer;
        };
        let header = crate::ui::tokens::size::SECTION_HEADER_H * self.scale;
        let ext = self.panel_scroll.extent.borrow();
        let row = ext
            .items
            .iter()
            .find(|(item, ..)| *item == super::panel_focus::PanelItem::File(i as u16));
        let y = match row {
            Some(&(_, top, h)) => panel.y + header + top - self.panel_scroll.offset.get() + h,
            None => panel.y + panel.h * 0.3,
        };
        (panel.x + panel.w * 0.4, y)
    }

    /// Open the context menu of panel file `i` at `anchor`: its operations,
    /// each shown disabled with its reason when it may not run.
    pub(super) fn open_panel_file_menu(&mut self, i: usize, anchor: (f32, f32)) {
        let Some((file, ops)) = self.panel_file_ops(i) else {
            return;
        };
        let gate = |item: MenuItem, verdict: &Result<(), String>| match verdict {
            Ok(()) => item,
            Err(why) => item.unless(false, why),
        };
        let items = vec![
            gate(
                MenuItem::ui("Stage", UiAction::Panel(PanelKey::Stage)).hint(Some("S".into())),
                &ops.stage,
            ),
            gate(
                MenuItem::ui("Unstage", UiAction::Panel(PanelKey::Unstage)).hint(Some("U".into())),
                &ops.unstage,
            ),
            MenuItem::ui("Open full diff…", UiAction::ShowDiff).gap(),
            gate(
                MenuItem::ui("Discard changes…", UiAction::Panel(PanelKey::Discard))
                    .hint(Some("D".into()))
                    .danger()
                    .gap(),
                &ops.discard,
            ),
            MenuItem {
                action: MenuAction::Copy(file.path.clone()),
                ..MenuItem::ui("Copy path", UiAction::ShowDiff).gap()
            },
        ];
        self.palette = None;
        self.menu = Some(Menu::new(anchor, items));
        self.input_chrome();
    }

    /// "Unstage all" from the panel.
    pub(super) fn panel_unstage_all(&mut self, fx: &mut Vec<Effect>) {
        let Some((worktree, files)) = self.panel_files() else {
            return;
        };
        let (index_v1, stale, busy) = self.panel_git_env(&worktree);
        let env = Env {
            index_v1,
            reviewed_discard: self.daemon_features.git_discard_v1,
            stale,
            git_busy: busy.as_deref(),
        };
        if let Err(why) = unstage_all(&files, &env) {
            self.notify(Level::Info, &format!("unstage all: {why}"));
            return;
        }
        if let Some(req) = self.begin_git_op(&worktree, "unstage all") {
            fx.push(Effect::Net(NetCmd::GitUnstage {
                worktree,
                paths: Vec::new(),
                all: true,
                req,
            }));
        }
        self.input_chrome();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(code: &str, blob: &str) -> GitFile {
        GitFile {
            code: code.into(),
            path: "a.rs".into(),
            blob: blob.into(),
        }
    }

    fn env() -> Env<'static> {
        Env {
            index_v1: true,
            reviewed_discard: true,
            stale: false,
            git_busy: None,
        }
    }

    #[test]
    fn each_status_code_allows_what_it_shows() {
        let unstaged = file(" M", "b");
        let ops = file_ops(&unstaged, &env());
        assert!(ops.stage.is_ok() && ops.discard.is_ok());
        assert!(ops.unstage.unwrap_err().contains("nothing staged"));
        let staged = file("M ", "b");
        let ops = file_ops(&staged, &env());
        assert!(ops.unstage.is_ok());
        assert!(ops.stage.is_err() && ops.discard.is_err());
        let both = file("MM", "b");
        let ops = file_ops(&both, &env());
        assert!(ops.stage.is_ok() && ops.unstage.is_ok() && ops.discard.is_err());
        let untracked = file("??", "b");
        assert!(
            file_ops(&untracked, &env()).stage.is_ok(),
            "staging adds it"
        );
    }

    #[test]
    fn discard_requires_the_reviewed_discard_capability() {
        let mut e = env();
        e.reviewed_discard = false;
        assert_eq!(
            file_ops(&file(" M", "b"), &e).discard.unwrap_err(),
            NEEDS_REVIEWED_DISCARD
        );
    }

    #[test]
    fn a_file_with_no_blob_cannot_be_discarded_and_the_reason_says_so() {
        let ops = file_ops(&file(" M", ""), &env());
        assert!(ops.stage.is_ok());
        assert!(ops.discard.unwrap_err().contains("content id"));
    }

    #[test]
    fn stale_data_busy_and_a_missing_feature_turn_the_operations_off() {
        let f = file("MM", "b");
        let mut e = env();
        e.stale = true;
        let ops = file_ops(&f, &e);
        for v in [&ops.stage, &ops.unstage, &ops.discard] {
            assert_eq!(v.as_ref().unwrap_err(), stale::MUTATION_REASON);
        }
        e.stale = false;
        e.git_busy = Some("push");
        assert_eq!(file_ops(&f, &e).stage.unwrap_err(), "push is in progress");
        e.git_busy = None;
        e.index_v1 = false;
        let ops = file_ops(&f, &e);
        assert!(ops.stage.is_ok(), "the plain stage needs no index route");
        assert_eq!(ops.unstage.unwrap_err(), NEEDS_INDEX);
        assert_eq!(ops.discard.unwrap_err(), NEEDS_INDEX);
    }

    #[test]
    fn unstage_all_needs_something_staged_and_the_feature() {
        let files = vec![file(" M", "b"), file("M ", "b")];
        assert!(unstage_all(&files, &env()).is_ok());
        assert!(unstage_all(&files[..1], &env()).is_err());
        let mut e = env();
        e.index_v1 = false;
        assert!(unstage_all(&files, &e).is_err());
    }

    #[test]
    fn a_status_code_reads_as_staged_and_unstaged_words() {
        assert_eq!(status_words("MM"), "staged modified, unstaged modified");
        assert_eq!(status_words("M "), "staged modified");
        assert_eq!(status_words(" D"), "unstaged deleted");
        assert_eq!(status_words("??"), "untracked");
        assert_eq!(status_words("A "), "staged added");
        assert_eq!(status_words("  "), "changed");
    }

    #[test]
    fn the_counts_name_both_columns_of_the_status() {
        let files = vec![
            file(" M", ""),
            file("M ", ""),
            file("MM", ""),
            file("??", ""),
        ];
        assert_eq!(counts(&files), "2 staged · 3 unstaged");
    }
}
