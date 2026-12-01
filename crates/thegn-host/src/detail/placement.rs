//! Read-only placement evidence for one selected worktree.

use termwiz::terminal::TerminalWaker;
use tokio::sync::mpsc::UnboundedSender;

use super::{DetailOverlay, Placement, Section, TableSection};
use crate::chrome::S;
use crate::compositor::Rect;
use crate::hydrate::RefreshKind;
use crate::seg::Tok;
use thegn_core::config::Config;
use thegn_core::store::{PlacementEventRow, PlacementStore};
use thegn_core::theme::Hue;

type Sections = Vec<(String, bool, Vec<(String, String)>)>;

#[derive(Debug, Clone)]
pub(crate) struct PlacementPayload {
    title: String,
    sections: Sections,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlacementView {
    Plan,
    LastDecision,
}

pub(crate) fn view_for_hosts_shortcut(key: char) -> Option<PlacementView> {
    match key {
        'P' => Some(PlacementView::Plan),
        'D' => Some(PlacementView::LastDecision),
        _ => None,
    }
}

pub(crate) fn selected_or_active_worktree(
    selected: Option<String>,
    active: Option<String>,
) -> Option<String> {
    selected
        .filter(|path| !path.is_empty())
        .or_else(|| active.filter(|path| !path.is_empty()))
}

pub(crate) fn loading(view: PlacementView, worktree: &str, screen: Rect) -> DetailOverlay {
    let label = match view {
        PlacementView::Plan => "Placement plan",
        PlacementView::LastDecision => "Last placement decision",
    };
    super::sections(
        &format!("{label}: {worktree}"),
        100,
        vec![Section::Heading {
            label: "Reading placement data…".into(),
            note: None,
        }],
        Placement::Center,
        screen,
    )
}

pub(crate) fn spawn(
    tx: UnboundedSender<RefreshKind>,
    waker: TerminalWaker,
    cfg: Config,
    worktree: String,
    view: PlacementView,
) {
    tokio::task::spawn_blocking(move || {
        let payload = read(&cfg, &worktree, view);
        if let Err(error) = tx.send(RefreshKind::Placement(Box::new(payload))) {
            tracing::debug!(target: "thegn::placement", %error, "placement result receiver is gone");
        }
        if let Err(error) = waker.wake() {
            tracing::debug!(target: "thegn::placement", %error, "placement result wake failed");
        }
    });
}

fn read(cfg: &Config, worktree: &str, view: PlacementView) -> PlacementPayload {
    let (label, sections) = match view {
        PlacementView::Plan => (
            "Placement plan",
            crate::placement_flow::plan(cfg, worktree)
                .map(|plan| plan_sections(worktree, plan))
                .unwrap_or_else(|error| {
                    unavailable(
                        worktree,
                        format!("Could not read placement data: {error:#}"),
                    )
                }),
        ),
        PlacementView::LastDecision => (
            "Last placement decision",
            read_decision(worktree)
                .map(|event| decision_sections(worktree, event.as_ref()))
                .unwrap_or_else(|error| {
                    unavailable(
                        worktree,
                        format!("Could not read recorded decision: {error:#}"),
                    )
                }),
        ),
    };
    PlacementPayload {
        title: format!("{label}: {worktree}"),
        sections,
    }
}

fn read_decision(worktree: &str) -> anyhow::Result<Option<PlacementEventRow>> {
    let db = thegn_core::db::Db::open()?;
    Ok(db.placement_events(Some(worktree), 1)?.into_iter().next())
}

fn plan_sections(worktree: &str, plan: Option<crate::placement_flow::PlanOutput>) -> Sections {
    let Some(plan) = plan else {
        return unavailable(
            worktree,
            "Placement engine is disabled or this worktree is not applicable".into(),
        );
    };
    let mut candidates = plan
        .candidates
        .into_iter()
        .map(|candidate| (candidate.host, compact_reason(&candidate.outcome)))
        .collect::<Vec<_>>();
    if candidates.is_empty() {
        candidates.push((
            "Candidates".into(),
            "No candidate eligibility reasons recorded".into(),
        ));
    }
    vec![
        (
            "Plan (read-only)".into(),
            false,
            vec![
                ("Worktree".into(), worktree.into()),
                ("Decision".into(), plan.decision),
                (
                    "Chosen".into(),
                    if plan.chosen.is_empty() {
                        "—".into()
                    } else {
                        plan.chosen
                    },
                ),
            ],
        ),
        ("Candidate eligibility".into(), false, candidates),
    ]
}

fn decision_sections(worktree: &str, event: Option<&PlacementEventRow>) -> Sections {
    let Some(event) = event else {
        return vec![(
            "No recorded decision".into(),
            true,
            vec![
                ("Worktree".into(), worktree.into()),
                (
                    "Status".into(),
                    "No placement decision recorded for this worktree".into(),
                ),
            ],
        )];
    };
    let reasons = serde_json::from_str::<Vec<serde_json::Value>>(&event.trace_json)
        .ok()
        .filter(|values| !values.is_empty())
        .map(|values| {
            values
                .into_iter()
                .map(|value| {
                    (
                        value["host"].as_str().unwrap_or("?").into(),
                        compact_reason(value["outcome"].as_str().unwrap_or("?")),
                    )
                })
                .collect()
        })
        .unwrap_or_else(|| vec![("Reasons".into(), "No candidate reasons recorded".into())]);
    vec![
        (
            "Recorded decision (read-only)".into(),
            false,
            vec![
                ("Worktree".into(), event.worktree.clone()),
                ("Decision".into(), event.decision.clone()),
                (
                    "Chosen".into(),
                    if event.chosen.is_empty() {
                        "—".into()
                    } else {
                        event.chosen.clone()
                    },
                ),
                ("When".into(), thegn_core::util::age(event.ts)),
            ],
        ),
        ("Candidate reasons".into(), false, reasons),
    ]
}

fn unavailable(worktree: &str, status: String) -> Sections {
    vec![(
        "Unavailable data".into(),
        true,
        vec![
            ("Worktree".into(), worktree.into()),
            ("Status".into(), status),
        ],
    )]
}

fn compact_reason(reason: &str) -> String {
    let compact = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = compact.chars();
    let prefix = chars.by_ref().take(95).collect::<String>();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

pub(crate) fn apply(
    slot: &mut Option<DetailOverlay>,
    payload: PlacementPayload,
    screen: Rect,
) -> bool {
    let Some(open) = slot.as_ref() else {
        return false;
    };
    if open.title() != payload.title {
        return false;
    }
    let sections = payload
        .sections
        .into_iter()
        .flat_map(|(label, unavailable, rows)| {
            let heading = if unavailable {
                Section::HeadingToned {
                    label,
                    label_tone: Tok::Hue(Hue::Amber),
                    note: "not available".into(),
                    tone: Tok::Hue(Hue::Amber),
                }
            } else {
                Section::Heading { label, note: None }
            };
            [
                heading,
                Section::Table(TableSection {
                    header: vec![],
                    rows: rows
                        .into_iter()
                        .map(|(key, value)| {
                            vec![
                                super::Cell::Text(key, Tok::Slot(S::Dim)),
                                super::Cell::Text(value, Tok::Slot(S::Text)),
                            ]
                        })
                        .collect(),
                    sel: None,
                }),
            ]
        })
        .collect();
    *slot = Some(super::sections(
        &payload.title,
        100,
        sections,
        Placement::Center,
        screen,
    ));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placement_engine_disabled_is_unavailable() {
        let _state = crate::testenv::IsolatedState::new();
        let cfg = Config::default();
        assert!(!cfg.placement.enabled);
        let plan = crate::placement_flow::plan(&cfg, "/worktrees/disabled")
            .expect("disabled placement plan should be readable");
        assert!(plan.is_none());
        let sections = plan_sections("/worktrees/disabled", plan);
        assert_eq!(sections[0].0, "Unavailable data");
        assert!(sections[0].1);
        assert!(sections[0].2[1].1.contains("disabled"));

        let planned = plan_sections(
            "/worktrees/selected",
            Some(crate::placement_flow::PlanOutput {
                decision: "packed".into(),
                chosen: "host-a".into(),
                candidates: vec![
                    crate::placement_flow::PlanCandidate {
                        host: "host-a".into(),
                        outcome: "eligible".into(),
                    },
                    crate::placement_flow::PlanCandidate {
                        host: "host-b".into(),
                        outcome: "insufficient memory".into(),
                    },
                ],
            }),
        );
        assert_eq!(planned[0].2[2], ("Chosen".into(), "host-a".into()));
        assert_eq!(planned[1].2[0], ("host-a".into(), "eligible".into()));
        assert_eq!(
            planned[1].2[1],
            ("host-b".into(), "insufficient memory".into())
        );
    }

    #[test]
    fn empty_history_is_unavailable_not_a_plan() {
        let _state = crate::testenv::IsolatedState::new();
        let event = read_decision("/worktrees/empty").expect("isolated history should open");
        assert!(event.is_none());
        let sections = decision_sections("/worktrees/empty", event.as_ref());
        assert_eq!(sections[0].0, "No recorded decision");
        assert!(sections[0].1);
        assert_eq!(sections[0].2[1].0, "Status");
    }

    #[test]
    fn stale_result_is_ignored_and_trace_reasons_are_compact() {
        let screen = Rect::full(100, 30);
        let mut slot = Some(loading(PlacementView::Plan, "/worktrees/current", screen));
        let stale = PlacementPayload {
            title: "Placement plan: /worktrees/previous".into(),
            sections: vec![],
        };
        assert!(!apply(&mut slot, stale, screen));
        assert_eq!(
            slot.as_ref().map(DetailOverlay::title),
            Some("Placement plan: /worktrees/current")
        );
        let event = PlacementEventRow {
            ts: 0,
            worktree: "/worktrees/current".into(),
            decision: "queued".into(),
            chosen: String::new(),
            trace_json: r#"[{"host":"host-a","outcome":"insufficient\n  memory"}]"#.into(),
        };
        let sections = decision_sections("/worktrees/current", Some(&event));
        assert_eq!(
            sections[1].2[0],
            ("host-a".into(), "insufficient memory".into())
        );
    }

    #[test]
    fn hosts_shortcuts_prefer_a_nonempty_selected_worktree() {
        assert_eq!(view_for_hosts_shortcut('P'), Some(PlacementView::Plan));
        assert_eq!(
            view_for_hosts_shortcut('D'),
            Some(PlacementView::LastDecision)
        );
        let selected = "/worktrees/selected".to_string();
        assert_eq!(
            selected_or_active_worktree(Some(selected.clone()), Some("/active".into())),
            Some(selected)
        );
        assert_eq!(
            selected_or_active_worktree(Some(String::new()), Some("/active".into())),
            Some("/active".into())
        );
    }
}
