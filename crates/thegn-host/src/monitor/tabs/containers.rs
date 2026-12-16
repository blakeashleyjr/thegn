//! Containers tab renderer and tab-specific monitor actions.

#[path = "containers/view.rs"]
pub(in crate::monitor) mod view;

#[cfg(test)]
#[path = "containers/containers_wire_tests.rs"]
mod wire_tests;

use super::super::build::{Ctx, TabBuild, heading, plain, row_ys, trunc};
use super::super::{
    ContainerReqKind, ContainerRequest, ContainerRowMeta, MonitorAction, MonitorOutcome,
    MonitorOverlay,
};
use crate::chrome::S;
use crate::sections::{Cell, Section, TableSection};
use crate::seg::Tok;
use thegn_core::theme::Hue;

pub(in crate::monitor) fn containers(cx: &Ctx, sel: usize) -> TabBuild {
    use thegn_core::sandbox_manage::{Health, container_health};
    let list = &cx.model.containers;

    // Aggregate footprint header. Owned counts are precise (ownership-filtered
    // listings); the byte total is the engine-wide `df` total, marked partial
    // when a detected engine has no `df` op.
    let note = ownership_note(list, cx.model.container_footprint, "·", "≥");
    let mut out = vec![heading("containers", Some(note))];

    if list.is_empty() {
        out.push(heading("no containers", None));
        return plain(out);
    }

    let rows: Vec<Vec<Cell>> = list
        .iter()
        .map(|c| {
            // Ownership is the SOLE foreground rule. The cursor used to
            // overwrite it, which destroyed the ours/foreign signal the whole
            // tab is built on for exactly the row the user was acting upon; the
            // cursor is now the table's `sel` background instead.
            let name_tone = if c.ours {
                Tok::Hue(Hue::Green)
            } else {
                Tok::Slot(S::Ghost)
            };
            let (health_txt, health_tone) = match container_health(&c.status) {
                Health::Healthy => ("healthy", Tok::Hue(Hue::Green)),
                Health::Unhealthy => ("unhealthy", Tok::Hue(Hue::Red)),
                Health::Starting => ("starting", Tok::Hue(Hue::Amber)),
                Health::Paused => ("paused", Tok::Hue(Hue::Amber)),
                Health::None => ("up", Tok::Slot(S::Text)),
                Health::Stopped => ("stopped", Tok::Slot(S::Dim)),
            };
            // Foreign containers are visibly read-only.
            let owned_mark = if c.ours { "" } else { " (foreign)" };
            vec![
                Cell::Text(format!("{}{owned_mark}", trunc(&c.name, 26)), name_tone),
                Cell::Text(trunc(&c.backend, 14), Tok::Slot(S::Ghost)),
                Cell::Text(health_txt.into(), health_tone),
                Cell::Text(
                    if c.cpu.is_empty() {
                        "—".into()
                    } else {
                        c.cpu.clone()
                    },
                    Tok::Hue(Hue::Teal),
                ),
                Cell::Text(
                    if c.mem.is_empty() {
                        "—".into()
                    } else {
                        c.mem.clone()
                    },
                    Tok::Hue(Hue::Purple),
                ),
                Cell::Text(
                    if c.net.is_empty() {
                        "—".into()
                    } else {
                        c.net.clone()
                    },
                    Tok::Slot(S::Dim),
                ),
            ]
        })
        .collect();
    let row_y = row_ys(&out, rows.len(), true);
    out.push(Section::Table(TableSection {
        header: vec![
            "container".into(),
            "backend".into(),
            "health".into(),
            "cpu".into(),
            "mem".into(),
            "net".into(),
        ],
        rows,
        sel: Some(sel),
    }));
    TabBuild {
        sections: out,
        row_y,
    }
}

pub(in crate::monitor) fn ownership_note(
    list: &[thegn_core::sandbox::ContainerInfo],
    footprint: Option<thegn_core::sandbox_manage::ContainerFootprint>,
    sep: &str,
    ge: &str,
) -> String {
    use thegn_core::sandbox_manage::human_bytes;
    let owned = list.iter().filter(|c| c.ours).count();
    // The list deliberately includes containers thegn does not own (each row is
    // marked "(foreign)"), so the heading must show the ownership split.
    let foreign = list.iter().filter(|c| !c.ours).count();
    let running = list
        .iter()
        .filter(|c| c.ours && thegn_core::sandbox_manage::container_running(&c.status))
        .count();
    let split = format!("{owned} owned {sep} {foreign} foreign");
    match footprint {
        Some(fp) => format!(
            "{split} {sep} {} img {sep} {} vol {sep} {}{} engine disk",
            fp.images,
            fp.volumes,
            if fp.partial { ge } else { "" },
            human_bytes(fp.total_bytes()),
        ),
        None => format!("{split} {sep} {running} running"),
    }
}

pub(in crate::monitor) fn row_meta(model: &crate::chrome::FrameModel) -> Vec<ContainerRowMeta> {
    model
        .containers
        .iter()
        .map(|c| ContainerRowMeta {
            name: c.name.clone(),
            backend: c.backend.clone(),
            ours: c.ours,
            // Paused containers still use force-removal semantics. Keep them
            // out of the running count, but retain the destructive-action warning.
            running: thegn_core::sandbox_manage::container_running(&c.status)
                || thegn_core::sandbox_manage::container_health(&c.status)
                    == thegn_core::sandbox_manage::Health::Paused,
        })
        .collect()
}

impl MonitorOverlay {
    /// Containers-tab row actions. Reached only after every global key; offered
    /// only on an OWNED row (foreign containers are read-only, so their keys are
    /// no-ops). Records the request and hands the loop [`MonitorOutcome::Action`]
    /// — the overlay can't spawn a subprocess or open a pane itself.
    ///
    /// Keys: `t` stop, `r` restart, `x` remove, `o` logs, `Enter` shell-in.
    /// (`s`/`g`/`l` are global — scale/graph/switch — so stop is `t`, not `s`.)
    pub(in crate::monitor) fn container_key(&mut self, c: char) -> MonitorOutcome {
        let kind = match c {
            't' => ContainerReqKind::Stop,
            'r' => ContainerReqKind::Restart,
            'x' => ContainerReqKind::Remove,
            'o' => ContainerReqKind::Logs,
            '\r' | '\n' => ContainerReqKind::Shell,
            _ => return MonitorOutcome::Pending,
        };
        let Some(row) = self.container_rows.get(self.sel).cloned() else {
            self.remove_armed = None;
            return MonitorOutcome::Pending;
        };
        // Actions are offered only on OWNED rows — foreign containers are
        // read-only on every surface.
        if !row.ours {
            self.remove_armed = None;
            return MonitorOutcome::Pending;
        }
        // Consume the previous arm on this event. Only this branch can retain a
        // new arm by issuing a fresh prompt.
        let previously_armed = self.remove_armed.take();
        if kind == ContainerReqKind::Remove && previously_armed.as_ref() != Some(&row) {
            self.remove_armed = Some(row.clone());
            self.notice = Some(if row.running {
                format!("remove {}? press x again to force-remove", row.name)
            } else {
                format!("remove {}? press x again to confirm", row.name)
            });
            return MonitorOutcome::Pending;
        }
        self.remove_armed = None;
        self.pending_action = Some(MonitorAction::Container(ContainerRequest {
            kind,
            name: row.name,
            backend: row.backend,
            running: row.running,
        }));
        MonitorOutcome::Action
    }
}

pub(super) fn hints(
    input: &super::super::footer::FooterInput<'_>,
    out: &mut Vec<Vec<crate::seg::Seg>>,
) {
    use super::super::footer::{ghost, hint};
    if input.container_ours {
        out.push(hint("↵", " shell"));
        out.push(hint("o", " logs"));
        out.push(hint("t", " stop"));
        out.push(hint("r", " restart"));
        out.push(hint("x", " remove"));
    } else {
        out.push(vec![ghost("foreign container — read-only")]);
    }
}
