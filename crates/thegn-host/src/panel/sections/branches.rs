//! The branches section: local, remote-tracking, and tag refs.

use thegn_core::pipeline_report::display_cell;
use thegn_core::theme::Hue;
use thegn_core::util::age;

use crate::panel::gitui::DocLoad;
use crate::panel::gitui::GitView;
use crate::seg::{Line, Seg, seg, sp};

use super::{PanelHit, PanelRow, Section, SectionCtx, d, filter_row, g, g2, hue, t};

fn pr_state_hue(state: &str, draft: bool) -> Hue {
    if draft {
        return Hue::Amber;
    }
    match state {
        "OPEN" => Hue::Green,
        "MERGED" | "CLOSED" => Hue::Purple,
        _ => Hue::Amber,
    }
}

pub(super) fn content(ctx: &SectionCtx) -> Vec<PanelRow> {
    let (data, ui) = (&ctx.model.panel, ctx.ui);
    let mut rows: Vec<PanelRow> = Vec::new();
    if let Some(fr) = filter_row(ui, GitView::Branches, data.branches.len()) {
        rows.push(fr);
    }
    if data.branches.is_empty() {
        let message = match &data.branches_load {
            DocLoad::Pending => "loading branches…".to_string(),
            DocLoad::Ready => "no branches".to_string(),
            DocLoad::Failed(error) => format!("branches unavailable: {}", display_cell(error)),
        };
        rows.push(PanelRow::plain(Line::segs(vec![seg(g(), message)])));
        return rows;
    }
    if let DocLoad::Failed(error) = &data.branches_load {
        rows.push(PanelRow::plain(Line::segs(vec![seg(
            hue(Hue::Amber),
            format!("branch refs partially unavailable: {}", display_cell(error)),
        )])));
    }
    let indices = super::filtered_indices(ui, GitView::Branches, data.branches.len(), |i| {
        format!(
            "{} {}",
            data.branches[i].kind.label(),
            data.branches[i].name
        )
    });
    for (display, &i) in indices.iter().enumerate() {
        let b = &data.branches[i];
        let mut l: Vec<Seg> = Vec::new();
        l.push(if b.is_head {
            seg(hue(Hue::Green), "*").bold()
        } else {
            sp(1)
        });
        l.push(sp(1));
        l.push(seg(hue(Hue::Teal), b.kind.label()));
        l.push(sp(1));
        l.push(if b.is_head {
            seg(t(), display_cell(&b.name)).bold()
        } else {
            seg(d(), display_cell(&b.name))
        });
        if b.ahead > 0 || b.behind > 0 {
            l.push(sp(1));
            if b.ahead > 0 {
                l.push(seg(hue(Hue::Green), format!("↑{}", b.ahead)));
            }
            if b.behind > 0 {
                l.push(seg(hue(Hue::Red), format!("↓{}", b.behind)));
            }
        } else if b.upstream_gone {
            l.push(sp(1));
            l.push(seg(hue(Hue::Red), "✗gone"));
        }
        let mut r: Vec<Seg> = Vec::new();
        if let Some(pr) = &b.pr {
            // `dot_filled` (● / *), not `hex` (⬡) — hex's ASCII fallback is `#`,
            // which would collide with the `#7` number prefix.
            let dot = crate::caps::active_glyphs().dot_filled;
            r.push(seg(
                hue(pr_state_hue(&pr.state, pr.is_draft)),
                format!("{dot} #{}", pr.number),
            ));
            r.push(sp(1));
        }
        if b.date > 0 {
            r.push(seg(g2(), age(b.date)));
        }
        rows.push(
            PanelRow::plain(Line::split(l, r)).with_hit(PanelHit::Row(Section::Branches, display)),
        );
    }
    if ctx.full() {
        rows.push(super::rule());
        rows.push(super::context_hint_row(GitView::Branches));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::content;
    use crate::chrome::FrameModel;
    use crate::layout::PanelWidth;
    use crate::panel::gitui::DocLoad;
    use crate::panel::sections::{Section, SectionCtx};

    #[test]
    fn branches_render_local_remote_and_tag_type_labels() {
        let row = |kind, full_ref: &str, name: &str| crate::panel::BranchRow {
            kind,
            full_ref: full_ref.into(),
            name: name.into(),
            is_head: false,
            held_by: Vec::new(),
            upstream: None,
            ahead: 0,
            behind: 0,
            upstream_gone: false,
            sha: "a".repeat(40),
            date: 0,
            subject: String::new(),
            pr: None,
        };
        let model = FrameModel {
            panel: crate::panel::PanelData {
                branches: vec![
                    row(
                        thegn_svc::git::BranchRefKind::Local,
                        "refs/heads/release",
                        "release",
                    ),
                    row(
                        thegn_svc::git::BranchRefKind::RemoteTracking,
                        "refs/remotes/origin/release",
                        "origin/release",
                    ),
                    row(
                        thegn_svc::git::BranchRefKind::Tag,
                        "refs/tags/release",
                        "release",
                    ),
                ],
                branches_load: DocLoad::Ready,
                ..Default::default()
            },
            ..Default::default()
        };
        let ui = crate::panel::PanelUi {
            open: Section::Branches,
            width: PanelWidth::Normal,
            ..Default::default()
        };
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 60,
            rows: 10,
        };
        let rendered: Vec<String> = content(&ctx)
            .iter()
            .filter_map(|row| match &row.line {
                crate::seg::Line::Split { l, .. } => Some(
                    l.iter()
                        .map(|segment| segment.text.as_str())
                        .collect::<String>(),
                ),
                _ => None,
            })
            .collect();
        assert_eq!(rendered.len(), 3);
        for (row, (label, name)) in rendered.iter().zip([
            ("local", "release"),
            ("remote", "origin/release"),
            ("tag", "release"),
        ]) {
            assert!(row.contains(label), "{row}");
            assert!(row.contains(name), "{row}");
        }
    }

    #[test]
    fn branches_pending_ready_failed_render_distinctly() {
        let render = |load| {
            let model = FrameModel {
                panel: crate::panel::PanelData {
                    branches_load: load,
                    ..Default::default()
                },
                ..Default::default()
            };
            let ui = crate::panel::PanelUi {
                open: Section::Branches,
                width: PanelWidth::Normal,
                ..Default::default()
            };
            let ctx = SectionCtx {
                pipeline_lane: None,
                model: &model,
                ui: &ui,
                cols: 39,
                rows: 10,
            };
            content(&ctx)
                .iter()
                .flat_map(|row| match &row.line {
                    crate::seg::Line::Segs(segs) => {
                        segs.iter().map(|s| s.text.as_str()).collect::<Vec<_>>()
                    }
                    _ => Vec::new(),
                })
                .collect::<String>()
        };
        let pending = render(DocLoad::Pending);
        let ready = render(DocLoad::Ready);
        let failed = render(DocLoad::Failed("git unavailable".into()));
        assert_ne!(pending, ready);
        assert_ne!(pending, failed);
        assert_ne!(ready, failed);
        assert!(pending.contains("loading branches"), "{pending}");
        assert!(ready.contains("no branches"), "{ready}");
        assert!(failed.contains("git unavailable"), "{failed}");
    }
}
