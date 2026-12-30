//! Parity with the TUI's action registry.
//!
//! The GUI reuses the TUI's `ACTION_SPECS` ids wherever the action is the same
//! (see `UiAction::id`), so a `[keybinds]` line means one thing in both
//! frontends. [`implemented`] lists the ones the GUI runs today; the test
//! below prints, from `test/action-routes.tsv` (the audit of all 171 ids), the
//! ones it does not, grouped by route.

use super::id_table;

/// TUI actions whose daemon verb is not in the catalog yet: the GUI implements
/// them against the **proposed** verb and refuses them, naming it, on a daemon
/// that does not list it. `(action id, verb)`. Shrink-only: a verb that lands
/// is no longer proposed. Empty since `workspaces.add`, `workspaces.remove`,
/// `worktrees.remove` and `sidebar.reorder` landed (the audit now files
/// `new-project`, `delete-project`, `close-worktree`, `move-item-up` and
/// `move-item-down` as `Catalog`); a `CatalogMissing` action is listed here
/// only if the GUI is built ahead of its verb.
pub const PROPOSED: &[(&str, &str)] = &[];

/// TUI actions main added after the GUI's route audit (the native-client
/// rebase onto alpha.180-182) that the GUI does not implement yet: TUI-side
/// surfaces (key list, log viewer, repo map, content and file palettes,
/// placement explain/plan, mark-unread, Lead approvals review) and split rotation, which has no
/// `SessionOp` in `thegn-ui-core`. Shrink-only: remove an id when the GUI
/// implements it. These are the only Local and Session ids allowed unmapped.
pub const MAIN_PENDING: &[&str] = &[
    "lead-approvals",
    "mark-unread",
    "open-keys",
    "open-logs",
    "open-repo-map",
    "palette-content",
    "palette-files",
    "placement-explain",
    "placement-plan",
    "rotate-split-ccw",
    "rotate-split-cw",
];

/// TUI actions the GUI implements as a different feature under the same id: the
/// recorder records the GUI's composed view, the first-run walkthrough writes
/// this seat's own `gui.toml` (no daemon verb), and replay and cast export act
/// on the GUI's own recordings, where the TUI replays a pane's retained PTY
/// output. The layout actions apply the GUI's built-in presets and copy the
/// focused tab's split tree as JSON through the clipboard, where the TUI
/// applies saved layouts (DB) and reads and writes `LayoutSpec` files with pane
/// commands. They retain their audited route. Counted as implemented, and said
/// to be native equivalents, never full parity.
pub const NATIVE_EQUIVALENTS: &[&str] = &[
    "toggle-recorder",
    "setup-wizard",
    "enter-replay",
    "export-cast",
    "apply-layout",
    "import-layout",
    "export-layout",
];

/// TUI actions the GUI implements as the same feature with stated limits, each
/// with its exact limit. Counted as implemented, and said to be partial.
pub const PARTIAL: &[(&str, &str)] = &[
    (
        "search-global",
        "only panes this window has shown (no daemon scrollback search); worktree, tab and pane scopes only; smart-case literal match only",
    ),
    (
        "files-drawer",
        "fixed occupants (file manager, lazygit), no configured `[[tools]]` catalog, no shared daemon pane identity or cross-client launch guard, GUI-local isolation-profile read only, no memory containment, hidden drawer keeps its program running",
    ),
    (
        "open-info",
        "a read-only dialog of the first 24 report lines, no scrolling and no sections of its own; the effective settings, backend candidates, overrides and notes are shown only to an admin-scoped connection and are named as withheld otherwise; the rest is `thegn info`",
    ),
    ("yazi", "as `files-drawer`"),
    ("drawer-cycle", "as `files-drawer`"),
    ("drawer-pick", "as `files-drawer`"),
    (
        "new-worktree-from-template",
        "the daemon takes only the template's `base`; its branch prefix, sandbox, agent, layout, commands, preset and pins are not applied",
    ),
    (
        "toggle-sidebar",
        "shows or hides the sidebar only: no rail mode, and the state is this window's, not persisted as `sidebar_mode`",
    ),
];

/// The TUI's default chords as `(chord, action id)` rows, in the TUI's chord
/// grammar (see [`super::chord::parse`]). The table is generated from the
/// host's action registry, whose tests fail when it is stale. The help pages
/// name these chords; the help rewrites them to this client's bindings.
pub fn default_chords() -> impl Iterator<Item = (&'static str, &'static str)> {
    include_str!("../../../../test/tui-default-chords.tsv")
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_once('\t'))
}

/// The implemented ids that are native equivalents, in table order.
pub fn native_equivalent() -> Vec<&'static str> {
    implemented()
        .into_iter()
        .filter(|id| NATIVE_EQUIVALENTS.contains(id))
        .collect()
}

/// The implemented ids that are partial, in table order.
pub fn partial() -> Vec<&'static str> {
    implemented()
        .into_iter()
        .filter(|id| PARTIAL.iter().any(|(p, _)| p == id))
        .collect()
}

/// The TUI action ids the GUI implements, in table order.
pub fn implemented() -> Vec<&'static str> {
    id_table()
        .into_iter()
        .map(|(id, _)| id)
        // `toggle-corner` stays a notice-only registration (its surface is a
        // later slice); `switch-font` and `toggle-recorder` are implemented.
        .filter(|id| !id.starts_with("gui-") && *id != "toggle-corner")
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// HostOnly TUI actions with a native GUI registration. They remain
    /// host-local and must not be sent to the daemon. Corner and recorder are
    /// feedback-only registrations and are excluded from behavioral coverage.
    const NATIVE_HOST_ONLY: &[&str] = &[
        "redraw",
        "switch-profile",
        "media-chapter-next",
        "media-chapter-prev",
        "media-fullscreen",
        "media-select-player",
        "media-select-playlist",
    ];

    /// The route audit, one `id<TAB>route<TAB>target` row per `ACTION_SPECS` id.
    const ROUTES: &str = include_str!("../../../../test/action-routes.tsv");

    fn rows() -> Vec<(&'static str, &'static str)> {
        ROUTES
            .lines()
            .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
            .map(|l| {
                let mut f = l.split('\t');
                (f.next().unwrap_or(""), f.next().unwrap_or(""))
            })
            .collect()
    }

    #[test]
    fn every_mapped_id_is_a_real_tui_action_the_gui_can_run() {
        assert!(
            implemented().contains(&"switch-font"),
            "the GUI has a native monospace font picker"
        );
        let rows = rows();
        assert_eq!(rows.len(), 171, "the audit lists every ACTION_SPECS id");
        for id in implemented() {
            let route = rows
                .iter()
                .find(|(i, _)| *i == id)
                .unwrap_or_else(|| panic!("{id} is not a TUI action id"))
                .1;
            let proposed = route == "CatalogMissing" && PROPOSED.iter().any(|(p, _)| *p == id);
            let native_host_only = route == "HostOnly" && NATIVE_HOST_ONLY.contains(&id);
            let native_equivalent =
                matches!(route, "HostOnly" | "CatalogMissing") && NATIVE_EQUIVALENTS.contains(&id);
            assert!(
                matches!(route, "Local" | "Session" | "Catalog")
                    || proposed
                    || native_host_only
                    || native_equivalent,
                "{id} routes {route}: the GUI cannot run it without a daemon verb (list it in PROPOSED to build against a proposed one)"
            );
        }
        assert_eq!(
            rows.iter()
                .find(|(id, _)| *id == "toggle-recorder")
                .map(|(_, route)| *route),
            Some("HostOnly"),
            "the TUI recorder remains a host action in the published route audit"
        );
        assert!(implemented().contains(&"toggle-recorder"));
    }

    /// The audited count: 136 of the 171 ids (the three of the first daemon
    /// verbs lane: `open-info`, `pr-queue-add`, `pr-queue-refresh`), i.e. the
    /// 133 below, which are the 69-action baseline plus
    /// the following 21 actions verified end to end, fourteen seat-local media
    /// controls and the panel, `switch-font`, `toggle-recorder`, `setup-wizard`,
    /// sidebar and surface actions of later rounds, the five tab and
    /// pane rearranging actions (`move-tab-left`, `move-tab-right`,
    /// `move-pane-to-prev-tab`, `move-pane-to-next-tab`, `break-pane-to-tab`),
    /// and the eight of the second parity lane (`sandbox-profile`,
    /// `search-global`, `enter-replay`, `export-cast`, `files-drawer`, `yazi`,
    /// `drawer-cycle`, `drawer-pick`); the 21 were (see `tests/` and the gate notes): `switch-account`,
    /// `switch-bundle`, `switch-identity`, `quit-kill`, `fork-session`,
    /// `mark-all-read`, `open-in-ide`, `paste-register`, `warm-pool-increment`,
    /// `warm-pool-decrement`, `open-usage`, `open-monitor`, `open-calendar`,
    /// `sync-panes` and `focus-panel`, the palette-only `detach` alias, and
    /// `search-replace-open` (daemon-backed by `search.v1`; file search is the
    /// GUI's own `gui-search-files`, NOT the TUI's `search-global`, which
    /// searches every pane's scrollback and is its own native action now),
    /// `open-pipeline-board` (`pipeline.v1`) and `open-shares`
    /// (`shares.v1`), and `launch-menu` (`launch.v1`).
    #[test]
    fn the_implemented_count_never_shrinks() {
        assert!(
            implemented().len() >= 136,
            "{} implemented",
            implemented().len()
        );
        for (id, verb) in PROPOSED {
            assert!(
                implemented().contains(id),
                "{id} is proposed ({verb}) but not implemented"
            );
        }
    }

    /// The count is stated in three parts: implemented, of which native
    /// equivalents (a different feature under the same id) and partial (the
    /// same feature with limits). The three lists never overlap, and every
    /// member is implemented.
    #[test]
    fn implemented_native_equivalent_and_partial_are_counted_apart() {
        let all = implemented();
        assert_eq!(all.len(), 136);
        assert_eq!(native_equivalent().len(), NATIVE_EQUIVALENTS.len());
        assert_eq!(partial().len(), PARTIAL.len());
        for id in NATIVE_EQUIVALENTS {
            assert!(all.contains(id), "{id}");
            assert!(!PARTIAL.iter().any(|(p, _)| p == id), "{id} is in both");
        }
        for (id, limit) in PARTIAL {
            assert!(all.contains(id), "{id}");
            assert!(!limit.is_empty(), "{id} names its limit");
        }
        // 136 implemented: 7 native equivalents, 8 partial, 121 the TUI's own.
        assert_eq!(native_equivalent().len(), 7);
        assert_eq!(partial().len(), 8);
        assert_eq!(all.len() - native_equivalent().len() - partial().len(), 121);
    }

    /// Prints the coverage table (`cargo test -p thegn-gui tui_coverage -- --nocapture`).
    #[test]
    #[allow(
        clippy::disallowed_macros,
        reason = "the table is the output of this test"
    )]
    fn tui_coverage() {
        let done = implemented();
        let mut by_route: BTreeMap<&str, (Vec<&str>, Vec<&str>)> = BTreeMap::new();
        for (id, route) in rows() {
            let e = by_route.entry(route).or_default();
            if done.contains(&id) {
                e.0.push(id)
            } else {
                e.1.push(id)
            }
        }
        println!(
            "\nTUI action coverage (GUI implements {} of {}):",
            done.len(),
            rows().len()
        );
        for (route, (have, missing)) in &by_route {
            println!(
                "  {route:<15} {:>3} implemented, {:>3} not",
                have.len(),
                missing.len()
            );
            println!("      implemented: {}", have.join(" "));
            println!("      NOT:         {}", missing.join(" "));
        }
        // Local and Session actions are what the GUI can do client-side; the
        // rest are waiting on daemon verbs or are host-only. A ratchet: the
        // number only goes down as local/session actions land. Every Local and
        // Session id of the route table is implemented now except for the
        // explicitly listed main additions in [`MAIN_PENDING`] (including
        // `lead-approvals`). The final seven actions in the second parity lane
        // (`enter-replay`, `export-cast`, `search-global` and the four drawer
        // actions) landed there; the gap may not reopen.
        // Main's later actions in [`MAIN_PENDING`] are the stated exception.
        let local_session_left: Vec<&str> = ["Local", "Session"]
            .iter()
            .flat_map(|r| by_route.get(r).map(|e| e.1.clone()).unwrap_or_default())
            .collect();
        for id in &local_session_left {
            assert!(
                MAIN_PENDING.contains(id),
                "{id}: a Local or Session action lost its native implementation"
            );
        }
        for id in MAIN_PENDING {
            assert!(
                local_session_left.contains(id),
                "{id} is implemented now; remove it from MAIN_PENDING"
            );
        }
    }
}
