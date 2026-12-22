//! The demo's git: a tiny index per worktree, so staging, unstaging,
//! discarding and committing in demo mode change what the panel and the diff
//! show (a file moves between the Unstaged and Staged views, the commit
//! preview follows, a discarded file leaves), as a real daemon's would.
//!
//! The model is the panel's own file list (`panel_for`) as porcelain columns:
//! `x` is the index column, `y` the worktree column.

use std::collections::HashMap;

use thegn_proto::control_dto::{
    GitDiffAgainst, GitDiffFile, GitDiffHunk, GitDiffLine, GitDiffLineKind,
};

use crate::net::GitFile;

struct DemoFile {
    path: String,
    x: char,
    y: char,
    /// Hunks in the file's whole diff.
    hunks: u32,
    /// How many of them are in the index. A file whose hunks are all staged
    /// has nothing left in the unstaged view.
    staged: u32,
}

/// A file's hunk count: varies with the name so the rows differ.
fn hunks_of(path: &str) -> u32 {
    1 + path.len() as u32 % 3
}

struct Tree {
    files: Vec<DemoFile>,
    /// Bumps on every change of the index, like the daemon's index tree id.
    rev: u32,
}

/// Every demo worktree's files, seeded on first use.
#[derive(Default)]
pub(super) struct GitModel {
    trees: HashMap<String, Tree>,
}

impl GitModel {
    fn tree(&mut self, worktree: &str) -> &mut Tree {
        self.trees.entry(worktree.to_owned()).or_insert_with(|| {
            let files = match super::panel_for(worktree).git {
                Ok(files) => files
                    .into_iter()
                    .map(|f| {
                        let mut c = f.code.chars();
                        let (x, y) = (c.next().unwrap_or(' '), c.next().unwrap_or(' '));
                        let hunks = hunks_of(&f.path);
                        DemoFile {
                            staged: if matches!(x, 'M' | 'A') { hunks } else { 0 },
                            hunks,
                            path: f.path,
                            x,
                            y,
                        }
                    })
                    .collect(),
                Err(_) => Vec::new(),
            };
            Tree { files, rev: 0 }
        })
    }

    /// Whether the worktree's panel lists files at all (a failing git part
    /// stays failing).
    pub fn serves(&mut self, worktree: &str) -> bool {
        super::panel_for(worktree).git.is_ok()
    }

    /// The panel's file rows.
    pub fn panel_files(&mut self, worktree: &str) -> Vec<GitFile> {
        self.tree(worktree)
            .files
            .iter()
            .map(|f| GitFile {
                code: format!("{}{}", f.x, f.y),
                path: f.path.clone(),
                blob: blob_of(f),
            })
            .collect()
    }

    /// The index tree id the panel reports with them.
    pub fn index_tree(&mut self, worktree: &str) -> String {
        format!("demo-index-tree-{}", self.tree(worktree).rev)
    }

    /// The diff's file list for a comparison: the branch view lists every
    /// changed file, the unstaged view what the worktree changed past the
    /// index, the staged view what the index changed past `HEAD`.
    pub fn diff_files(&mut self, worktree: &str, against: GitDiffAgainst) -> Vec<GitDiffFile> {
        self.tree(worktree)
            .files
            .iter()
            .filter(|f| f.x != '?' && f.y != '?')
            .filter(|f| match against {
                GitDiffAgainst::Base => f.x != ' ' || f.y != ' ',
                GitDiffAgainst::Index => f.y != ' ',
                GitDiffAgainst::Head => f.x != ' ',
            })
            .map(|f| {
                // Sizes that vary by file, so the rows are not all the same.
                let n = f.path.len() as u32;
                GitDiffFile {
                    path: f.path.clone(),
                    old_path: None,
                    is_submodule: false,
                    additions: 2 + n % 17,
                    deletions: n % 5,
                    hunks: shown_hunks(f, against),
                    blob: blob_of(f),
                }
            })
            .collect()
    }

    /// Stage whole files (`whole`), or one more hunk of each (a part of a
    /// file: it stays in the unstaged view until its last hunk is staged, then
    /// leaves it). Returns how many files changed.
    pub fn stage(&mut self, worktree: &str, paths: &[String], whole: bool) -> usize {
        let t = self.tree(worktree);
        let mut n = 0;
        for f in t.files.iter_mut().filter(|f| paths.contains(&f.path)) {
            if f.y == ' ' {
                continue;
            }
            f.x = if f.y == '?' || f.x == 'A' { 'A' } else { 'M' };
            f.staged = if whole || f.y == '?' {
                f.hunks
            } else {
                (f.staged + 1).min(f.hunks)
            };
            if f.staged >= f.hunks {
                f.y = ' ';
            }
            n += 1;
        }
        t.rev += 1;
        n
    }

    /// Unstage the paths (all of them when `paths` is `None`); with `whole`
    /// false, one hunk of each. A file that was added goes back to untracked;
    /// a modified one has its worktree change back.
    pub fn unstage(&mut self, worktree: &str, paths: Option<&[String]>, whole: bool) -> usize {
        let t = self.tree(worktree);
        let mut n = 0;
        for f in t
            .files
            .iter_mut()
            .filter(|f| f.x != ' ' && paths.is_none_or(|p| p.contains(&f.path)))
        {
            f.staged = if whole { 0 } else { f.staged.saturating_sub(1) };
            if f.y == ' ' {
                f.y = 'M';
            }
            if f.staged == 0 {
                if f.x == 'A' {
                    f.y = '?';
                    f.x = '?';
                } else {
                    f.x = ' ';
                }
            }
            n += 1;
        }
        t.rev += 1;
        n
    }

    /// Discard a file's worktree changes. `false` when it had none.
    pub fn discard(&mut self, worktree: &str, path: &str) -> bool {
        let t = self.tree(worktree);
        let Some(at) = t.files.iter().position(|f| f.path == path && f.y != ' ') else {
            return false;
        };
        if t.files[at].y == '?' || t.files[at].x == ' ' {
            t.files.remove(at);
        } else {
            t.files[at].y = ' ';
        }
        true
    }

    /// Commit the index: what was staged is no longer a change.
    pub fn commit(&mut self, worktree: &str) {
        let t = self.tree(worktree);
        t.files.retain_mut(|f| {
            f.x = ' ';
            f.y != ' '
        });
        t.rev += 1;
    }
}

/// The hunks of a file in a view: the branch view has them all, the staged
/// view those in the index, the unstaged view those still left.
fn shown_hunks(f: &DemoFile, against: GitDiffAgainst) -> u32 {
    match against {
        GitDiffAgainst::Base => f.hunks,
        GitDiffAgainst::Head => f.staged.max(1),
        GitDiffAgainst::Index => (f.hunks - f.staged.min(f.hunks)).max(1),
    }
}

/// `n` demo hunks of a file's diff.
pub(super) fn hunks(n: u32) -> Vec<GitDiffHunk> {
    let line = |kind, text: &str, old, new| GitDiffLine {
        kind,
        text: text.into(),
        old_lineno: old,
        new_lineno: new,
    };
    (0..n.max(1))
        .map(|i| {
            let at = 1 + u64::from(i) * 20;
            GitDiffHunk {
                header: format!("@@ -{at},3 +{at},4 @@"),
                truncated: false,
                lines: vec![
                    line(GitDiffLineKind::Context, "fn main() {", Some(at), Some(at)),
                    line(
                        GitDiffLineKind::Del,
                        "    println!(\"hello\");",
                        Some(at + 1),
                        None,
                    ),
                    line(
                        GitDiffLineKind::Add,
                        "    println!(\"hello, diff\");",
                        None,
                        Some(at + 1),
                    ),
                    line(GitDiffLineKind::Add, "    Ok(())", None, Some(at + 2)),
                    line(GitDiffLineKind::Context, "}", Some(at + 2), Some(at + 3)),
                ],
            }
        })
        .collect()
}

impl GitModel {
    /// The hunks a file's diff has in a view (what the daemon would return).
    pub fn hunk_count(&mut self, worktree: &str, path: &str, against: GitDiffAgainst) -> u32 {
        self.tree(worktree)
            .files
            .iter()
            .find(|f| f.path == path)
            .map_or(1, |f| shown_hunks(f, against))
    }
}

/// The blob id the daemon would give: any file with a worktree change that
/// still exists has one.
fn blob_of(f: &DemoFile) -> String {
    if f.y == ' ' || f.y == 'D' {
        String::new()
    } else {
        format!("demo-blob-{}", f.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WT: &str = "/home/demo/code/thegn/merry-stream";

    fn paths(model: &mut GitModel, against: GitDiffAgainst) -> Vec<String> {
        model
            .diff_files(WT, against)
            .into_iter()
            .map(|f| f.path)
            .collect()
    }

    #[test]
    fn staging_moves_a_file_from_the_unstaged_view_to_the_staged_one() {
        let mut m = GitModel::default();
        let view = "gui/thegn-gui/src/view.rs".to_string();
        assert!(paths(&mut m, GitDiffAgainst::Index).contains(&view));
        assert!(!paths(&mut m, GitDiffAgainst::Head).contains(&view));
        assert_eq!(m.stage(WT, std::slice::from_ref(&view), true), 1);
        assert!(!paths(&mut m, GitDiffAgainst::Index).contains(&view));
        assert!(paths(&mut m, GitDiffAgainst::Head).contains(&view));
        assert!(
            m.panel_files(WT)
                .iter()
                .any(|f| f.path == view && f.code == "M ")
        );
        assert_eq!(m.unstage(WT, Some(std::slice::from_ref(&view)), true), 1);
        assert!(paths(&mut m, GitDiffAgainst::Index).contains(&view));
    }

    #[test]
    fn a_hunk_stage_leaves_the_file_in_both_views_and_every_change_moves_the_index_tree() {
        let mut m = GitModel::default();
        let before = m.index_tree(WT);
        let view = "gui/thegn-gui/src/view.rs".to_string();
        m.stage(WT, std::slice::from_ref(&view), false);
        assert!(paths(&mut m, GitDiffAgainst::Index).contains(&view));
        assert!(paths(&mut m, GitDiffAgainst::Head).contains(&view));
        assert_ne!(m.index_tree(WT), before);
    }

    #[test]
    fn staging_the_last_hunk_of_a_file_takes_it_out_of_the_unstaged_view() {
        let mut m = GitModel::default();
        let view = "gui/thegn-gui/src/view.rs".to_string();
        let one = std::slice::from_ref(&view);
        let total = m.hunk_count(WT, &view, GitDiffAgainst::Base);
        assert!(total >= 2, "the demo file has several hunks");
        for staged in 1..total {
            m.stage(WT, one, false);
            assert!(
                paths(&mut m, GitDiffAgainst::Index).contains(&view),
                "{staged} of {total}"
            );
            assert_eq!(
                m.hunk_count(WT, &view, GitDiffAgainst::Index),
                total - staged
            );
            assert_eq!(m.hunk_count(WT, &view, GitDiffAgainst::Head), staged);
        }
        m.stage(WT, one, false);
        assert!(
            !paths(&mut m, GitDiffAgainst::Index).contains(&view),
            "every hunk is staged: nothing left to stage"
        );
        assert!(paths(&mut m, GitDiffAgainst::Head).contains(&view));
        // Unstaging one hunk brings it back with that hunk.
        m.unstage(WT, Some(one), false);
        assert!(paths(&mut m, GitDiffAgainst::Index).contains(&view));
        assert_eq!(m.hunk_count(WT, &view, GitDiffAgainst::Index), 1);
    }

    #[test]
    fn unstage_all_empties_the_staged_view_and_discard_removes_the_file() {
        let mut m = GitModel::default();
        assert!(!paths(&mut m, GitDiffAgainst::Head).is_empty());
        m.unstage(WT, None, true);
        assert!(paths(&mut m, GitDiffAgainst::Head).is_empty());
        let view = "gui/thegn-gui/src/view.rs";
        assert!(m.discard(WT, view));
        assert!(!m.panel_files(WT).iter().any(|f| f.path == view));
        assert!(!m.discard(WT, view), "nothing left to discard");
    }

    #[test]
    fn commit_clears_the_index_column() {
        let mut m = GitModel::default();
        m.commit(WT);
        assert!(paths(&mut m, GitDiffAgainst::Head).is_empty());
        assert!(m.panel_files(WT).iter().all(|f| !f.is_staged()));
    }
}
