//! The session host under random operations: whatever a client does, the
//! replica and the authority agree, the model stays valid, and what the app
//! draws (the projection) is consistent with it.

mod common;

use proptest::prelude::*;
use thegn_gui::app::session::{LAYOUT_PRESETS, NextIds, SessionHost, preset_tree, worktree_group};
use thegn_ui_core::center::{Dir, Move};
use thegn_ui_core::session::{ClosePolicy, Navigate, PaneSlot, ReleaseMode, SessionOp};

#[derive(Clone, Debug)]
enum Step {
    AddGroup(u8),
    AddTab(u8),
    Split(u8, bool),
    ClosePane(u8),
    CloseTab(u8),
    CloseGroup(u8),
    Resize(u8, u8),
    Swap(u8, u8),
    Preset(u8),
    Zoom,
    GoTab(u8),
    GoPane(u8),
    Drag(u8),
    MoveTab(u8, u8),
    Break(u8),
    MovePane(u8, u8),
    Ghost,
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        3 => any::<u8>().prop_map(Step::AddGroup),
        4 => any::<u8>().prop_map(Step::AddTab),
        6 => (any::<u8>(), any::<bool>()).prop_map(|(p, d)| Step::Split(p, d)),
        3 => any::<u8>().prop_map(Step::ClosePane),
        2 => any::<u8>().prop_map(Step::CloseTab),
        1 => any::<u8>().prop_map(Step::CloseGroup),
        3 => (any::<u8>(), any::<u8>()).prop_map(|(p, m)| Step::Resize(p, m)),
        3 => (any::<u8>(), any::<u8>()).prop_map(|(a, b)| Step::Swap(a, b)),
        2 => any::<u8>().prop_map(Step::Preset),
        2 => Just(Step::Zoom),
        3 => any::<u8>().prop_map(Step::GoTab),
        3 => any::<u8>().prop_map(Step::GoPane),
        2 => any::<u8>().prop_map(Step::Drag),
        3 => (any::<u8>(), any::<u8>()).prop_map(|(t, b)| Step::MoveTab(t, b)),
        3 => any::<u8>().prop_map(Step::Break),
        3 => (any::<u8>(), any::<u8>()).prop_map(|(p, t)| Step::MovePane(p, t)),
        1 => Just(Step::Ghost),
    ]
}

fn pick<T: Copy>(v: &[T], i: u8) -> Option<T> {
    (!v.is_empty()).then(|| v[usize::from(i) % v.len()])
}

fn all_panes(h: &SessionHost) -> Vec<u32> {
    h.model()
        .groups
        .iter()
        .flat_map(|g| g.tabs.iter())
        .flat_map(|t| t.panes.keys().copied())
        .collect()
}

fn all_tabs(h: &SessionHost) -> Vec<(u32, u32)> {
    h.model()
        .groups
        .iter()
        .flat_map(|g| g.tabs.iter().map(move |t| (g.id, t.id)))
        .collect()
}

fn run(h: &mut SessionHost, s: &Step) {
    let mv = |m: u8| [Move::Left, Move::Right, Move::Up, Move::Down][usize::from(m % 4)];
    match s {
        Step::AddGroup(n) => {
            let ids = NextIds {
                group: h.mint_group().unwrap(),
                tab: h.mint_tab().unwrap(),
                pane: h.mint_pane().unwrap(),
            };
            let g = worktree_group(ids, &format!("/w/{n}"), "/r", false, PaneSlot::default());
            if let Ok(out) = h.submit(SessionOp::AddGroup {
                group: g,
                activate: true,
            }) {
                h.navigate(Navigate::Tab {
                    group: out.real(ids.group),
                    tab: out.real(ids.tab),
                });
            }
        }
        Step::AddTab(i) => {
            let Some(group) = pick(
                &h.model().groups.iter().map(|g| g.id).collect::<Vec<_>>(),
                *i,
            ) else {
                return;
            };
            let (tab, pane) = (h.mint_tab().unwrap(), h.mint_pane().unwrap());
            if let Ok(out) = h.submit(SessionOp::AddTab {
                group,
                tab,
                pane,
                title: None,
                slot: PaneSlot::default(),
            }) {
                h.navigate(Navigate::Tab {
                    group,
                    tab: out.real(tab),
                });
            }
        }
        Step::Split(i, d) => {
            let Some(pane) = pick(&all_panes(h), *i) else {
                return;
            };
            let new = h.mint_pane().unwrap();
            let dir = if *d { Dir::Row } else { Dir::Col };
            if let Ok(out) = h.submit(SessionOp::SplitPane {
                pane,
                dir,
                new,
                slot: PaneSlot::default(),
            }) {
                h.navigate(Navigate::ClickPane(out.real(new)));
            }
        }
        Step::ClosePane(i) => {
            if let Some(pane) = pick(&all_panes(h), *i) {
                let _ = h.submit(SessionOp::ClosePane { pane });
            }
        }
        Step::CloseTab(i) => {
            if let Some((_, tab)) = pick(&all_tabs(h), *i)
                && let Some(op) = h.close_tab_op(tab)
            {
                let _ = h.submit(op);
            }
        }
        Step::CloseGroup(i) => {
            if let Some((group, _)) = pick(&all_tabs(h), *i) {
                let _ = h.submit(SessionOp::CloseGroup {
                    group,
                    mode: ReleaseMode::Detach,
                });
            }
        }
        Step::Resize(i, m) => {
            if let Some(pane) = pick(&all_panes(h), *i) {
                let _ = h.submit(SessionOp::ResizePane {
                    pane,
                    dir: mv(*m),
                    drag: false,
                });
            }
        }
        Step::Swap(a, b) => {
            let panes = all_panes(h);
            if let (Some(a), Some(b)) = (pick(&panes, *a), pick(&panes, *b)) {
                let _ = h.submit(SessionOp::SwapPanes { a, b });
            }
        }
        Step::Preset(i) => {
            let Some((_, tab)) = pick(&all_tabs(h), *i) else {
                return;
            };
            let Some((_, t)) = h.model().tab(tab) else {
                return;
            };
            let name = LAYOUT_PRESETS[usize::from(*i) % LAYOUT_PRESETS.len()];
            if let Some(tree) = preset_tree(name, &t.tree.pane_ids()) {
                let op = SessionOp::ApplyLayout {
                    tab,
                    tree,
                    panes: t.panes.clone(),
                    focused: t.focused,
                };
                let _ = h.submit(op);
            }
        }
        Step::Zoom => {
            let _ = h.cycle_zoom();
        }
        Step::GoTab(i) => {
            if let Some((group, tab)) = pick(&all_tabs(h), *i) {
                h.navigate(Navigate::Tab { group, tab });
            }
        }
        Step::GoPane(i) => {
            if let Some(pane) = pick(&all_panes(h), *i) {
                h.navigate(Navigate::KeyboardPane(pane));
            }
        }
        Step::Drag(i) => {
            if let Some((_, tab)) = pick(&all_tabs(h), *i) {
                h.begin_drag(tab);
                if let Some(thegn_ui_core::center::CenterTree::Split { children, .. }) =
                    h.drag_tree()
                {
                    children[0].weight += 0.5;
                }
                let _ = h.end_drag();
            }
        }
        Step::MoveTab(i, j) => {
            let Some((group, tab)) = pick(&all_tabs(h), *i) else {
                return;
            };
            // Before one of the group's tabs (itself and neighbours included),
            // or last when the pick falls off the end.
            let mates: Vec<u32> = all_tabs(h)
                .into_iter()
                .filter(|(g, _)| *g == group)
                .map(|(_, t)| t)
                .collect();
            let before = if usize::from(*j) % (mates.len() + 1) == mates.len() {
                None
            } else {
                pick(&mates, *j)
            };
            let _ = h.submit(SessionOp::MoveTab { tab, before });
        }
        Step::Break(i) => {
            let Some(pane) = pick(&all_panes(h), *i) else {
                return;
            };
            let tab = h.mint_tab().unwrap();
            if let Ok(out) = h.submit(SessionOp::BreakPaneToTab { pane, tab }) {
                h.reset_zoom(out.real(tab));
                h.navigate(Navigate::ClickPane(pane));
            }
        }
        Step::MovePane(i, j) => {
            let Some(pane) = pick(&all_panes(h), *i) else {
                return;
            };
            let Some(tab) = pick(&all_tabs(h), *j).map(|(_, t)| t) else {
                return;
            };
            if h.submit(SessionOp::MovePaneToTab { pane, tab }).is_ok() {
                h.navigate(Navigate::ClickPane(pane));
            }
        }
        Step::Ghost => {
            let new = h.mint_pane().unwrap();
            assert!(
                h.submit(SessionOp::SplitPane {
                    pane: 999_999,
                    dir: Dir::Row,
                    new,
                    slot: PaneSlot::default()
                })
                .is_err()
            );
            assert!(
                h.submit(SessionOp::CloseTab {
                    tab: 999_999,
                    policy: ClosePolicy::Interactive
                })
                .is_err()
            );
        }
    }
}

fn check(h: &SessionHost) -> Result<(), String> {
    let m = h.model();
    m.validate()
        .map_err(|v| format!("the model is invalid: {v:?}"))?;
    let (tabs, active) = h.project();
    if tabs.is_empty() {
        if active != 0 {
            return Err(format!("no tabs but active {active}"));
        }
    } else if active >= tabs.len() {
        return Err(format!("active {active} of {}", tabs.len()));
    }
    for t in &tabs {
        let ids = t.tree.pane_ids();
        if !ids.contains(&t.focus) {
            return Err(format!("tab {} focuses {} outside {ids:?}", t.id, t.focus));
        }
        let panes = m
            .tab(t.id)
            .map(|(_, tab)| tab)
            .ok_or("a projected tab the model lacks")?;
        if !ids.iter().all(|p| panes.has_pane(*p)) {
            return Err(format!("tab {} draws a pane the model lacks", t.id));
        }
    }
    for p in h.shown_panes() {
        if !all_panes(h).contains(&p) {
            return Err(format!("shown pane {p} is not in the model"));
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(common::cfg(128))]

    #[test]
    fn random_session_operations_keep_the_replica_and_the_authority_in_agreement(steps in prop::collection::vec(step(), 1..80)) {
        let mut h = SessionHost::local();
        for (i, s) in steps.iter().enumerate() {
            run(&mut h, s);
            if let Err(e) = check(&h) {
                prop_assert!(false, "after step #{i} {s:?}: {e}");
            }
        }
        // A saved session resumes to the same model.
        let doc = h.persisted(Vec::new());
        let (back, _) = SessionHost::restore(&doc).expect("a session the reducer built always resumes");
        prop_assert_eq!(back.model(), h.model());
    }
}
