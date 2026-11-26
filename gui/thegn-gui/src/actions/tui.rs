//! Parity with the TUI's action registry.
//!
//! The GUI reuses the TUI's `ACTION_SPECS` ids wherever the action is the same
//! (see `UiAction::id`), so a `[keybinds]` line means one thing in both
//! frontends. [`implemented`] lists the ones the GUI runs today; the test
//! below prints, from `test/action-routes.tsv` (the audit of all 158 ids), the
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

/// TUI actions whose audited route is host-only or catalog-missing but that
/// have a distinct native desktop equivalent: the recorder records the GUI's
/// composed view, and the first-run walkthrough writes this seat's own
/// `gui.toml` (no daemon verb). They retain their audited route while the GUI
/// performs the same user intent through its own platform lifecycle.
pub const NATIVE_EQUIVALENTS: &[&str] = &["toggle-recorder", "setup-wizard"];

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
    const NATIVE_HOST_ONLY: &[&str] = &["redraw", "switch-profile"];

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
        assert_eq!(rows.len(), 158, "the audit lists every ACTION_SPECS id");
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

    /// The audited count: 120 of the 158 ids, i.e. the 69-action baseline plus
    /// the following 21 actions verified end to end, the nine seat-local media
    /// transport rows, `switch-font`, `toggle-recorder`, `setup-wizard`, the
    /// panel, sidebar and surface actions of later rounds, and the five tab and
    /// pane rearranging actions (`move-tab-left`, `move-tab-right`,
    /// `move-pane-to-prev-tab`, `move-pane-to-next-tab`, `break-pane-to-tab`);
    /// the 21 were (see `tests/` and the gate notes): `switch-account`,
    /// `switch-bundle`, `switch-identity`, `quit-kill`, `fork-session`,
    /// `mark-all-read`, `open-in-ide`, `paste-register`, `warm-pool-increment`,
    /// `warm-pool-decrement`, `open-usage`, `open-monitor`, `open-calendar`,
    /// `sync-panes` and `focus-panel`, the palette-only `detach` alias, and
    /// `search-replace-open` (daemon-backed by `search.v1`; file search is the
    /// GUI's own `gui-search-files`, NOT the TUI's `search-global`, which
    /// searches every pane's scrollback), `open-pipeline-board` (`pipeline.v1`) and `open-shares`
    /// (`shares.v1`), and `launch-menu` (`launch.v1`).
    #[test]
    fn the_implemented_count_never_shrinks() {
        assert!(
            implemented().len() >= 120,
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
        // number only goes down as local/session actions land. The audited
        // route table has 7 outstanding Local/Session ids: `enter-replay`,
        // `export-cast`, `search-global` and the four drawer actions
        // (`drawer-cycle`, `drawer-pick`, `files-drawer`, `yazi`).
        let local_session_left: usize = ["Local", "Session"]
            .iter()
            .map(|r| by_route.get(r).map_or(0, |e| e.1.len()))
            .sum();
        assert!(
            local_session_left <= 7,
            "implementing an action must shrink the gap, never grow it"
        );
    }
}
