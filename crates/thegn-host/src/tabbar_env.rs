//! The center tab bar's right-aligned **env cluster** — the sandbox backend
//! `(backend)` or host-warning `(host!)` chip and remote-placement `[kind]` chip.
//!
//! These sit just left of the pin chips and mirror the sidebar's
//! `(backend) [placement]` reading order. Kept in a sibling module (rather than
//! in the pinned god-file `chrome.rs`) so the tab bar can surface them without
//! growing `chrome.rs`. The chips reuse `chrome`'s draw primitives; the width
//! math matches `pin_chips_start`/`strip_chip_spans` (display width of the
//! sanitized text), so the tab boundary the three share can never drift.

use crate::chrome::{FrameModel, S, col, draw_text};
use crate::compositor::Rect;
use finl_unicode::grapheme_clusters::Graphemes;
use termwiz::surface::Surface;
use unicode_width::UnicodeWidthStr;

/// Terminal columns one chip paints: the display width of the text `draw_text`
/// actually writes (after render-boundary sanitization), not its char count —
/// wide (CJK/emoji) and zero-width characters would otherwise skew the cluster
/// boundary the tab chips stop at.
fn chip_cols(chip: &str) -> usize {
    Graphemes::new(crate::chrome_text::chrome_safe_text(chip).as_ref())
        .map(UnicodeWidthStr::width)
        .sum()
}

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
    let inner: usize = chips.iter().map(|c| chip_cols(c)).sum();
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
        x += chip_cols(chip);
    }
    start
}

#[cfg(test)]
mod tests {
    use super::{chip_cols, draw_env_chips, env_chips, env_cluster_width, runtime_sandbox_chips};
    use crate::chrome::FrameModel;
    use crate::compositor::Rect;
    use termwiz::surface::Surface;

    /// THE-3376: a wide (CJK) profile pin and a combining-mark placement kind
    /// must be measured in display columns, so the cluster's reserved width
    /// equals what is painted and it ends flush against the pin boundary.
    #[test]
    fn env_cluster_width_uses_display_width_for_wide_and_zero_width_chars() {
        let model = FrameModel {
            active_sandbox_backend: "bwrap".into(),
            active_sandbox_profile_pin: Some("沙箱".into()),
            // `e` + COMBINING ACUTE ACCENT: two chars, one column.
            active_placement_kind: Some("e\u{301}c2".into()),
            ..FrameModel::default()
        };
        // `(bwrap:沙箱)` = 7 + 4 + 1 = 12 cols; `[éc2]` = 5 cols; gap + space.
        assert_eq!(env_cluster_width(&model), 1 + 12 + 1 + 5);

        let strip = Rect {
            x: 0,
            y: 0,
            cols: 40,
            rows: 1,
        };
        let mut surface = Surface::new(40, 1);
        let start = draw_env_chips(&mut surface, strip, 40, &model);
        assert_eq!(start, 40 - env_cluster_width(&model));
        let cells = &surface.screen_cells()[0];
        // The leading gap stays blank and the first chip starts right after it.
        assert_eq!(cells[start + 1].str(), "(");
        // The cluster ends exactly at the pin boundary: no overlap, no dead cell.
        assert_eq!(cells[39].str(), "]");
        assert_eq!(cells[34].str(), " ");
        assert_eq!(cells[35].str(), "[");
    }

    /// THE-3376: lam-alef is one column under whole-string width calculation,
    /// while `draw_text` and the terminal surface paint its letters separately.
    #[test]
    fn devcontainer_chip_reservation_matches_painted_lam_alef_width() {
        let status = "dc:.devcontainer/لا/devcontainer.json [ready]";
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
        let strip = Rect {
            x: 0,
            y: 0,
            cols: 80,
            rows: 1,
        };
        let mut surface = Surface::new(80, 1);
        let start = draw_env_chips(&mut surface, strip, 80, &model);
        assert_eq!(start, 80 - env_cluster_width(&model));
        assert_eq!(surface.screen_cells()[0][79].str(), "]");
    }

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
        let ssh_start = cluster_start + 1 + chip_cols(status) + 1;
        let cells = surface.screen_cells();
        assert!(cells[0][ssh_start - 1].str().trim().is_empty());
        assert_eq!(cells[0][ssh_start].str(), "[");
        assert_eq!(cells[0][ssh_start + 1].str(), "s");
    }
}
