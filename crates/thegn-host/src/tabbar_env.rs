//! The center tab bar's right-aligned **env cluster** — the sandbox backend
//! `(backend)` or host-warning `(host!)` chip and remote-placement `[kind]` chip.
//!
//! These sit just left of the pin chips and mirror the sidebar's
//! `(backend) [placement]` reading order. Kept in a sibling module (rather than
//! in the pinned god-file `chrome.rs`) so the tab bar can surface them without
//! growing `chrome.rs`. The chips reuse `chrome`'s draw primitives; the width
//! math matches `pin_chips_start`/`strip_chip_spans` (display cells of the
//! sanitized text `draw_text` paints), so the tab boundary the three share can
//! never drift.

use crate::chrome::{FrameModel, S, col, draw_text};
use crate::compositor::Rect;
use termwiz::surface::Surface;

/// The env-cluster chip labels for the active worktree, in reading order:
/// `(backend)` first (or `(host!)` for observed host execution), then the terse
/// placement `[kind]` (when remote). Empty while execution is unknown.
pub(crate) fn env_chips(model: &FrameModel) -> Vec<String> {
    let backend = model.active_sandbox_backend.as_str();
    let devcontainer_status = model
        .sidebar_rows
        .iter()
        .find(|row| row.active && row.kind.is_worktree())
        .and_then(|row| row.devcontainer_status.as_deref());
    let mut chips = runtime_sandbox_chips(backend, devcontainer_status);
    if let Some(profile) = model.active_sandbox_profile_pin.as_deref()
        && let Some(chip) = chips.first_mut()
        && let Some(name) = chip.strip_prefix('(').and_then(|s| s.strip_suffix(')'))
        && name != "host!"
    {
        *chip = format!("({name}:{profile})");
    }
    // Remote placement kind (ssh/mosh/k8s/<provider>); `None` when local. The
    // full detail (ssh:host, sprite:<id>, …) lives in the System → Sandbox panel.
    if let Some(kind) = &model.active_placement_kind {
        chips.push(format!("[{kind}]"));
    }
    if let Some(toolchain) = &model.panel.toolchain {
        let token = match toolchain.state.as_str() {
            "ready" | "shims" => "(mise)",
            "pending-trust" => "(mise ~)",
            "missing-binary" | "missing-shims" | "missing-tools" | "degraded" => "(mise !)",
            _ => "",
        };
        if !token.is_empty() {
            chips.push(token.to_string());
        }
    }
    chips
}

/// Runtime-truthful sandbox chips. An empty backend means unknown (no launch
/// observation yet), not host execution. A devcontainer status is repository/config
/// metadata until the observed backend confirms this pane actually entered the
/// devcontainer provider. Pending/degraded metadata remains available in the
/// sidebar, but never masquerades as active containment in the tab bar.
fn runtime_sandbox_chips(backend: &str, devcontainer_status: Option<&str>) -> Vec<String> {
    if backend == "devcontainer" {
        return vec![devcontainer_status.unwrap_or("(devcontainer)").to_string()];
    }
    if !backend.is_empty() && backend != "none" && backend != "host" {
        return vec![format!("({backend})")];
    }
    if matches!(backend, "none" | "host") {
        return vec!["(host!)".to_string()];
    }
    Vec::new()
}

/// Total columns the env cluster occupies, including the one-column leading gap
/// that separates it from the tab chips. `0` when there are no chips — the tab
/// boundary is then just the pin-chips start.
pub(crate) fn env_cluster_width(model: &FrameModel) -> usize {
    let chips = env_chips(model);
    if chips.is_empty() {
        return 0;
    }
    // Each chip is joined by a single space, plus a leading gap before the group.
    let inner: usize = chips.iter().map(|c| chip_cells(c)).sum();
    1 + inner + chips.len().saturating_sub(1)
}

/// Draw the env cluster right-aligned so it ends just before `pins_start`, and
/// return the left-most column it occupies — the right boundary the tab chips
/// must stop before. Returns `pins_start` unchanged when the cluster is empty.
pub(crate) fn draw_env_chips(
    surface: &mut Surface,
    strip: Rect,
    pins_start: usize,
    model: &FrameModel,
) -> usize {
    let width = env_cluster_width(model);
    if width == 0 {
        return pins_start;
    }
    let start = pins_start.saturating_sub(width).max(strip.x);
    let dim = col(S::Dim);
    let bg = col(S::Bg0);
    // Leading gap, then space-separated chips.
    let mut x = start + 1;
    for (i, chip) in env_chips(model).iter().enumerate() {
        if i > 0 {
            x += 1; // space between chips
        }
        if x >= pins_start {
            break;
        }
        let avail = pins_start.saturating_sub(x);
        draw_text(surface, x, strip.y, chip, dim, bg, avail);
        x += chip_cells(chip);
    }
    start
}

/// Columns `draw_text` paints for `chip`: display cells of its sanitized text,
/// so a wide glyph (a CJK devcontainer folder or provider name) counts 2.
fn chip_cells(chip: &str) -> usize {
    crate::seg::cells(&crate::chrome_text::chrome_safe_text(chip))
}

#[cfg(test)]
mod tests {
    use super::{chip_cells, draw_env_chips, env_chips, env_cluster_width, runtime_sandbox_chips};
    use crate::chrome::FrameModel;
    use crate::compositor::Rect;
    use termwiz::surface::Surface;

    #[test]
    fn repo_devcontainer_status_never_labels_a_host_pane_as_contained() {
        let pending = "dc:.devcontainer.json [pending]";
        assert_eq!(
            runtime_sandbox_chips("host", Some(pending)),
            vec!["(host!)".to_string()]
        );
        assert_eq!(
            runtime_sandbox_chips("none", Some(pending)),
            vec!["(host!)".to_string()]
        );
        assert_eq!(
            runtime_sandbox_chips("docker", Some(pending)),
            vec!["(docker)"]
        );
        assert_eq!(
            runtime_sandbox_chips("devcontainer", Some(pending)),
            vec![pending]
        );
    }

    #[test]
    fn host_execution_has_an_explicit_warning_chip() {
        assert_eq!(
            runtime_sandbox_chips("host", None),
            vec!["(host!)".to_string()]
        );
        assert_eq!(
            runtime_sandbox_chips("none", None),
            vec!["(host!)".to_string()]
        );
    }

    #[test]
    fn sandbox_profile_pin_is_appended_to_a_real_backend_chip_only_when_set() {
        let mut model = FrameModel {
            active_sandbox_backend: "bwrap".into(),
            ..FrameModel::default()
        };
        assert_eq!(env_chips(&model), vec!["(bwrap)"]);
        model.active_sandbox_profile_pin = Some("sealed".into());
        assert_eq!(env_chips(&model), vec!["(bwrap:sealed)"]);
        model.active_sandbox_backend = "host".into();
        assert_eq!(env_chips(&model), vec!["(host!)"]);
    }

    #[test]
    fn active_pipeline_worktree_contributes_devcontainer_status() {
        let status = "dc:.devcontainer.json [ready]";
        let model = FrameModel {
            active_sandbox_backend: "devcontainer".into(),
            sidebar_rows: vec![crate::sidebar::SidebarRow {
                folder_gone: false,
                active: true,
                devcontainer_status: Some(status.into()),
                ..crate::sidebar::SidebarRow::base(
                    crate::sidebar::RowKind::PipelineWorktree,
                    3,
                    "feature",
                    "repo",
                )
            }],
            ..FrameModel::default()
        };

        assert_eq!(env_chips(&model), [status]);
    }

    #[test]
    fn cluster_width_counts_display_cells_of_wide_chips() {
        // Regression: the width was a char count while the pin strip and
        // `draw_text` use display cells, so a wide-glyph chip under-reserved
        // its columns and the last chip was clipped into the tab chips.
        let status = "dc:.devcontainer/開発/devcontainer.json [ready]";
        let model = FrameModel {
            active_sandbox_backend: "devcontainer".into(),
            active_placement_kind: Some("ssh".into()),
            sidebar_rows: vec![crate::sidebar::SidebarRow {
                folder_gone: false,
                active: true,
                devcontainer_status: Some(status.into()),
                ..crate::sidebar::SidebarRow::base(
                    crate::sidebar::RowKind::PipelineWorktree,
                    3,
                    "feature",
                    "repo",
                )
            }],
            ..FrameModel::default()
        };
        let cells = crate::seg::cells(status) + "[ssh]".len();
        assert_eq!(cells, status.chars().count() + 2 + 5);
        // Leading gap + the two chips + one joining space.
        assert_eq!(env_cluster_width(&model), 1 + cells + 1);

        let pins_start = 90;
        let mut surface = Surface::new(100, 1);
        let cluster_start = draw_env_chips(
            &mut surface,
            Rect {
                x: 0,
                y: 0,
                cols: 100,
                rows: 1,
            },
            pins_start,
            &model,
        );
        let ssh_start = cluster_start + 1 + chip_cells(status) + 1;
        let cells = surface.screen_cells();
        assert!(cells[0][ssh_start - 1].str().trim().is_empty());
        assert_eq!(cells[0][ssh_start].str(), "[");
        assert_eq!(cells[0][ssh_start + 1].str(), "s");
    }
}
