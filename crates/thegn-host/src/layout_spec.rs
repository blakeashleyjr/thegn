//! An **abstract** pane-layout description: a tree of splits/stacks whose leaves
//! carry an optional *program* (not a live `PaneId`). This is what `CenterTree`
//! can't be — `CenterTree` holds concrete pane ids, fine for resurrect but
//! useless for "save a layout to reuse later" (the panes don't exist yet).
//!
//! `LayoutSpec` backs named layout snapshots (item 115), layout import/export
//! (item 99), and worktree-template layouts (item 54). It serializes to JSON.
//!
//! Conversions are decoupled from `Panes` via callbacks so the logic is unit
//! testable without spawning real PTYs:
//! - [`LayoutSpec::from_tab`] takes a `program_of: Fn(PaneId) -> Option<String>`
//!   (return `None` for a default shell).
//! - [`LayoutSpec::apply`] takes a `spawn: FnMut(Option<&str>) -> Option<PaneId>`.

use serde::{Deserialize, Serialize};

use crate::center::{Branch, CenterTree, Dir, PaneId};

/// An abstract layout node. Mirrors [`CenterTree`] but leaves hold an optional
/// command instead of a pane id.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum LayoutSpec {
    /// A single pane running `command` (`None` = the default worktree shell).
    Leaf { command: Option<String> },
    /// A weighted tiled split.
    Split {
        dir: Dir,
        children: Vec<LayoutBranch>,
    },
    /// A tabbed stack; `active` is the initially-visible member.
    Stack {
        panes: Vec<LayoutSpec>,
        active: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayoutBranch {
    pub weight: f32,
    pub child: LayoutSpec,
}

impl LayoutSpec {
    /// Capture the *shape* of a live `CenterTree`, recording each leaf's program
    /// (via `program_of`, which returns `None` for a plain shell so the snapshot
    /// re-opens a shell rather than re-exec'ing the login program by name).
    pub fn from_tab(tree: &CenterTree, program_of: &impl Fn(PaneId) -> Option<String>) -> Self {
        match tree {
            CenterTree::Leaf(id) => LayoutSpec::Leaf {
                command: program_of(*id),
            },
            CenterTree::Split { dir, children } => LayoutSpec::Split {
                dir: *dir,
                children: children
                    .iter()
                    .map(|b| LayoutBranch {
                        weight: b.weight,
                        child: LayoutSpec::from_tab(&b.child, program_of),
                    })
                    .collect(),
            },
            CenterTree::Stack { panes, active } => LayoutSpec::Stack {
                panes: panes
                    .iter()
                    .map(|id| LayoutSpec::Leaf {
                        command: program_of(*id),
                    })
                    .collect(),
                active: *active,
            },
        }
    }

    /// Build a live `CenterTree` by spawning a pane per leaf (`spawn` returns the
    /// new pane's id, or `None` if it couldn't be created — that leaf is then
    /// dropped). Returns the assembled tree and the focused pane (the first
    /// successfully-spawned leaf, top-left). Returns `None` if nothing spawned.
    pub fn apply(
        &self,
        spawn: &mut impl FnMut(Option<&str>) -> Option<PaneId>,
    ) -> Option<(CenterTree, PaneId)> {
        let mut first: Option<PaneId> = None;
        let tree = self.build(spawn, &mut first)?;
        first.map(|f| (tree, f))
    }

    fn build(
        &self,
        spawn: &mut impl FnMut(Option<&str>) -> Option<PaneId>,
        first: &mut Option<PaneId>,
    ) -> Option<CenterTree> {
        match self {
            LayoutSpec::Leaf { command } => {
                let id = spawn(command.as_deref())?;
                first.get_or_insert(id);
                Some(CenterTree::Leaf(id))
            }
            LayoutSpec::Split { dir, children } => {
                let built: Vec<Branch> = children
                    .iter()
                    .filter_map(|b| {
                        b.child.build(spawn, first).map(|child| Branch {
                            // Zero, negative, NaN or infinite (an imported `1e39`
                            // overflows `f32`) all fall back to an even share:
                            // an infinite weight starves its siblings to zero.
                            weight: if b.weight.is_finite() && b.weight > 0.0 {
                                b.weight
                            } else {
                                1.0
                            },
                            child,
                        })
                    })
                    .collect();
                match built.len() {
                    0 => None,
                    // A split that collapsed to one survivor is just that child.
                    1 => Some(built.into_iter().next().unwrap().child),
                    _ => Some(CenterTree::Split {
                        dir: *dir,
                        children: built,
                    }),
                }
            }
            LayoutSpec::Stack { panes, active } => {
                let mut ids: Vec<PaneId> = Vec::new();
                // Index into `ids` of the member to show: the saved active one
                // if it spawned, else the nearest survivor before it. Members
                // that failed to spawn shift later ones down, so the saved
                // index can't be reused as-is.
                let mut active_at = 0usize;
                for (i, p) in panes.iter().enumerate() {
                    let id = match p {
                        // Stacks only hold leaves; spawn each member's command.
                        LayoutSpec::Leaf { command } => spawn(command.as_deref()),
                        // A nested non-leaf in a stack is flattened to its first
                        // spawnable leaf (stacks are tab strips of single panes).
                        // Spawn only that leaf: building the whole subtree would
                        // start a pane per leaf and orphan all but the first.
                        other => other.spawn_first_leaf(spawn),
                    };
                    let Some(id) = id else { continue };
                    first.get_or_insert(id);
                    if i <= *active {
                        active_at = ids.len();
                    }
                    ids.push(id);
                }
                match ids.len() {
                    0 => None,
                    1 => Some(CenterTree::Leaf(ids[0])),
                    _ => Some(CenterTree::Stack {
                        active: active_at,
                        panes: ids,
                    }),
                }
            }
        }
    }

    /// Spawn the first leaf (depth-first, top-left) that spawns successfully,
    /// and nothing else. Used to flatten a nested split/stack into one stack
    /// member without leaving extra panes outside the built tree.
    fn spawn_first_leaf(
        &self,
        spawn: &mut impl FnMut(Option<&str>) -> Option<PaneId>,
    ) -> Option<PaneId> {
        match self {
            LayoutSpec::Leaf { command } => spawn(command.as_deref()),
            LayoutSpec::Split { children, .. } => children
                .iter()
                .find_map(|b| b.child.spawn_first_leaf(spawn)),
            LayoutSpec::Stack { panes, .. } => panes.iter().find_map(|p| p.spawn_first_leaf(spawn)),
        }
    }

    /// A shorthand layout: an even row-split running one pane per command (an
    /// empty command string → a plain shell). Backs the `commands = [...]`
    /// field of a worktree template (item 54).
    pub fn even_split(commands: &[String]) -> LayoutSpec {
        let children = commands
            .iter()
            .map(|c| LayoutBranch {
                weight: 1.0,
                child: LayoutSpec::Leaf {
                    command: (!c.trim().is_empty()).then(|| c.clone()),
                },
            })
            .collect();
        LayoutSpec::Split {
            dir: Dir::Row,
            children,
        }
    }

    /// Serialize to a pretty JSON string (for file export, item 99).
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    /// Parse from a JSON string (DB column or imported file).
    pub fn from_json(s: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(s)
    }
}

/// The new-worktree template list: `[[worktree_templates]]` from config plus
/// tmuxinator/sesh projects discovered under the user config dir (the layout
/// importer — each project's window commands become a `commands` even-split).
/// Config templates win name collisions; window-less imports are skipped.
/// Discovery is a handful of small file reads on an explicit user action
/// (opening the template picker) — ms-scale, never on the idle loop.
pub(crate) fn worktree_templates_with_imports(
    cfg: &thegn_core::config::Config,
) -> Vec<thegn_core::config::WorktreeTemplate> {
    let config_home = import_config_home(
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
    );
    merged_worktree_templates(cfg, config_home.as_deref())
}

/// The config home the layout importer scans: an absolute `$XDG_CONFIG_HOME`,
/// else an absolute `$HOME/.config`. A relative or empty value of either is
/// ignored — joining it would resolve against the host's working directory and
/// import whatever `.config/tmuxinator` happens to sit there.
fn import_config_home(
    xdg: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Option<std::path::PathBuf> {
    xdg.map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            home.map(std::path::PathBuf::from)
                .filter(|p| p.is_absolute())
                .map(|h| h.join(".config"))
        })
}

/// [`worktree_templates_with_imports`] with an explicit config home for tests.
fn merged_worktree_templates(
    cfg: &thegn_core::config::Config,
    config_home: Option<&std::path::Path>,
) -> Vec<thegn_core::config::WorktreeTemplate> {
    let mut out = cfg.worktree_templates.clone();
    if let Some(home) = config_home {
        for layout in thegn_core::layout_import::discover_layouts(home) {
            if layout.windows.is_empty() || out.iter().any(|t| t.name == layout.name) {
                continue;
            }
            out.push(layout.to_worktree_template());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_tab_records_programs_and_shells() {
        // feat split: [shell | nvim]; program_of maps shells to None.
        let tree = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(1),
                },
                Branch {
                    weight: 2.0,
                    child: CenterTree::Leaf(2),
                },
            ],
        };
        let program_of = |id: PaneId| match id {
            2 => Some("nvim".to_string()),
            _ => None, // shell
        };
        let spec = LayoutSpec::from_tab(&tree, &program_of);
        match spec {
            LayoutSpec::Split { dir, children } => {
                assert_eq!(dir, Dir::Row);
                assert_eq!(children.len(), 2);
                assert_eq!(children[0].child, LayoutSpec::Leaf { command: None });
                assert_eq!(children[1].weight, 2.0);
                assert_eq!(
                    children[1].child,
                    LayoutSpec::Leaf {
                        command: Some("nvim".into())
                    }
                );
            }
            other => panic!("expected split, got {other:?}"),
        }
    }

    #[test]
    fn apply_spawns_a_pane_per_leaf_and_picks_focus() {
        let spec = LayoutSpec::Split {
            dir: Dir::Row,
            children: vec![
                LayoutBranch {
                    weight: 1.0,
                    child: LayoutSpec::Leaf { command: None },
                },
                LayoutBranch {
                    weight: 1.0,
                    child: LayoutSpec::Leaf {
                        command: Some("nvim".into()),
                    },
                },
            ],
        };
        // Fake spawner hands out incrementing ids and records the commands.
        let mut next = 10u32;
        let mut launched: Vec<Option<String>> = Vec::new();
        let mut spawn = |cmd: Option<&str>| {
            launched.push(cmd.map(|s| s.to_string()));
            let id = next;
            next += 1;
            Some(id)
        };
        let (tree, focus) = spec.apply(&mut spawn).expect("layout applied");
        assert_eq!(focus, 10, "focus is the first (top-left) leaf");
        assert_eq!(tree.pane_ids(), vec![10, 11]);
        assert_eq!(launched, vec![None, Some("nvim".to_string())]);
    }

    #[test]
    fn json_round_trip() {
        let spec = LayoutSpec::Split {
            dir: Dir::Col,
            children: vec![
                LayoutBranch {
                    weight: 1.0,
                    child: LayoutSpec::Leaf {
                        command: Some("cargo watch -x test".into()),
                    },
                },
                LayoutBranch {
                    weight: 3.0,
                    child: LayoutSpec::Leaf { command: None },
                },
            ],
        };
        let json = spec.to_json().unwrap();
        assert_eq!(LayoutSpec::from_json(&json).unwrap(), spec);
    }

    #[test]
    fn even_split_maps_commands_and_blanks() {
        let spec = LayoutSpec::even_split(&["nvim".into(), "".into(), "cargo watch".into()]);
        match spec {
            LayoutSpec::Split { dir, children } => {
                assert_eq!(dir, Dir::Row);
                assert_eq!(children.len(), 3);
                assert_eq!(
                    children[0].child,
                    LayoutSpec::Leaf {
                        command: Some("nvim".into())
                    }
                );
                assert_eq!(children[1].child, LayoutSpec::Leaf { command: None });
            }
            other => panic!("expected split, got {other:?}"),
        }
    }

    #[test]
    fn apply_drops_failed_spawns_and_collapses_singletons() {
        let spec = LayoutSpec::Split {
            dir: Dir::Row,
            children: vec![
                LayoutBranch {
                    weight: 1.0,
                    child: LayoutSpec::Leaf { command: None },
                },
                LayoutBranch {
                    weight: 1.0,
                    child: LayoutSpec::Leaf {
                        command: Some("boom".into()),
                    },
                },
            ],
        };
        // Spawner fails for "boom" → that leaf is dropped → split collapses to
        // the single survivor (a bare Leaf).
        let mut spawn = |cmd: Option<&str>| {
            if cmd == Some("boom") {
                None
            } else {
                Some(5u32)
            }
        };
        let (tree, focus) = spec.apply(&mut spawn).unwrap();
        assert_eq!(focus, 5);
        assert_eq!(tree, CenterTree::Leaf(5));
    }

    #[test]
    fn stack_flattens_nested_split_without_orphan_spawns() {
        // An imported layout may nest a split inside a stack. The stack keeps
        // one pane for that member, so only one pane may be spawned for it:
        // every pane spawned must end up in the built tree.
        let spec = LayoutSpec::Stack {
            panes: vec![
                LayoutSpec::Leaf { command: None },
                LayoutSpec::Split {
                    dir: Dir::Row,
                    children: vec![
                        LayoutBranch {
                            weight: 1.0,
                            child: LayoutSpec::Leaf {
                                command: Some("boom".into()),
                            },
                        },
                        LayoutBranch {
                            weight: 1.0,
                            child: LayoutSpec::Leaf {
                                command: Some("nvim".into()),
                            },
                        },
                        LayoutBranch {
                            weight: 1.0,
                            child: LayoutSpec::Leaf {
                                command: Some("htop".into()),
                            },
                        },
                    ],
                },
            ],
            active: 1,
        };
        let mut next = 1u32;
        let mut spawned: Vec<PaneId> = Vec::new();
        let mut spawn = |cmd: Option<&str>| {
            if cmd == Some("boom") {
                return None;
            }
            let id = next;
            next += 1;
            spawned.push(id);
            Some(id)
        };
        let (tree, focus) = spec.apply(&mut spawn).expect("layout applied");
        assert_eq!(focus, 1);
        // The failed first leaf falls through to the next spawnable one.
        assert_eq!(
            tree,
            CenterTree::Stack {
                panes: vec![1, 2],
                active: 1
            }
        );
        assert_eq!(spawned, tree.pane_ids(), "no pane spawned outside the tree");
    }

    #[test]
    fn stack_keeps_its_active_member_when_an_earlier_one_fails() {
        // [boom, nvim, htop] with nvim active: boom fails to spawn, which
        // shifts nvim to index 0. The saved index (1) would now pick htop.
        let leaf = |c: &str| LayoutSpec::Leaf {
            command: Some(c.into()),
        };
        let spec = LayoutSpec::Stack {
            panes: vec![leaf("boom"), leaf("nvim"), leaf("htop")],
            active: 1,
        };
        let mut next = 1u32;
        let mut by_cmd: Vec<(String, PaneId)> = Vec::new();
        let mut spawn = |cmd: Option<&str>| {
            let cmd = cmd?;
            if cmd == "boom" {
                return None;
            }
            let id = next;
            next += 1;
            by_cmd.push((cmd.to_string(), id));
            Some(id)
        };
        let (tree, _focus) = spec.apply(&mut spawn).expect("layout applied");
        let nvim = by_cmd.iter().find(|(c, _)| c == "nvim").unwrap().1;
        match tree {
            CenterTree::Stack { panes, active } => {
                assert_eq!(panes[active], nvim, "the saved active member stays visible");
            }
            other => panic!("expected stack, got {other:?}"),
        }

        // A failed active member falls back to the survivor before it.
        let spec = LayoutSpec::Stack {
            panes: vec![leaf("a"), leaf("b"), leaf("boom"), leaf("c")],
            active: 2,
        };
        let mut next = 1u32;
        let mut spawn = |cmd: Option<&str>| {
            if cmd == Some("boom") {
                return None;
            }
            let id = next;
            next += 1;
            Some(id)
        };
        let (tree, _) = spec.apply(&mut spawn).expect("layout applied");
        assert_eq!(
            tree,
            CenterTree::Stack {
                panes: vec![1, 2, 3],
                active: 1
            }
        );
    }

    #[test]
    fn apply_replaces_non_finite_imported_weights() {
        // `1e39` is a valid JSON number but overflows f32 to infinity. An
        // infinite weight gives every sibling a zero-width pane.
        let json = r#"{"Split":{"dir":"Row","children":[
            {"weight":1e39,"child":{"Leaf":{"command":null}}},
            {"weight":1.0,"child":{"Leaf":{"command":null}}}
        ]}}"#;
        let spec = LayoutSpec::from_json(json).expect("valid layout JSON");
        let mut next = 1u32;
        let mut spawn = |_: Option<&str>| {
            let id = next;
            next += 1;
            Some(id)
        };
        let (tree, _) = spec.apply(&mut spawn).expect("layout applied");
        match tree {
            CenterTree::Split { children, .. } => {
                assert!(
                    children
                        .iter()
                        .all(|b| b.weight.is_finite() && b.weight > 0.0),
                    "weights must be finite and positive: {children:?}"
                );
            }
            other => panic!("expected split, got {other:?}"),
        }
    }

    #[test]
    fn import_config_home_ignores_relative_values() {
        use std::ffi::OsString;
        let home = std::env::current_dir()
            .expect("current directory is absolute")
            .join("home-u");
        let xdg = home.join("xdg");
        let abs = |s: &str| Some(OsString::from(s));
        assert_eq!(
            import_config_home(
                Some(xdg.clone().into_os_string()),
                Some(home.clone().into_os_string()),
            ),
            Some(xdg)
        );
        assert_eq!(
            import_config_home(abs("rel"), Some(home.clone().into_os_string())),
            Some(home.join(".config"))
        );
        // An empty or relative HOME must not resolve against the cwd.
        assert_eq!(import_config_home(None, abs("")), None);
        assert_eq!(import_config_home(abs(""), abs("home")), None);
        assert_eq!(import_config_home(None, None), None);
    }

    #[test]
    fn merged_templates_add_imports_without_clobbering_config() {
        let home = std::env::temp_dir().join(format!("tg-tmplmerge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
        std::fs::create_dir_all(home.join("tmuxinator")).unwrap();
        std::fs::write(
            home.join("tmuxinator/widget.yml"),
            "name: widget\nwindows:\n  - editor: nvim\n",
        )
        .unwrap();
        std::fs::write(
            home.join("tmuxinator/rust-feature.yml"),
            "name: rust-feature\nwindows:\n  - shell: htop\n",
        )
        .unwrap();
        std::fs::write(home.join("tmuxinator/empty.yml"), "name: empty\n").unwrap();

        let mut cfg = thegn_core::config::Config::default();
        cfg.worktree_templates
            .push(thegn_core::config::WorktreeTemplate {
                name: "rust-feature".into(),
                commands: vec!["cargo watch".into()],
                ..Default::default()
            });

        let merged = merged_worktree_templates(&cfg, Some(&home));
        let names: Vec<&str> = merged.iter().map(|t| t.name.as_str()).collect();
        // Config template wins the name collision; the window-less import is
        // skipped; the new import lands with its window command.
        assert_eq!(names, vec!["rust-feature", "widget"]);
        assert_eq!(merged[0].commands, vec!["cargo watch"]);
        assert_eq!(merged[1].commands, vec!["nvim"]);
        // No config home: just the config templates.
        assert_eq!(merged_worktree_templates(&cfg, None).len(), 1);
        let _ = std::fs::remove_dir_all(&home); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }
}
