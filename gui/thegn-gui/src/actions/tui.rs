//! Parity with the TUI's action registry.
//!
//! The GUI reuses the TUI's `ACTION_SPECS` ids wherever the action is the same
//! (see `UiAction::id`), so a `[keybinds]` line means one thing in both
//! frontends. [`implemented`] lists the ones the GUI runs today; the test
//! below prints, from `test/action-routes.tsv` (the audit of all 150 ids), the
//! ones it does not, grouped by route.

use super::id_table;

/// TUI actions whose daemon verb is not in the catalog yet: the GUI implements
/// them against the **proposed** verb (advertised as `sidebar.v1`) and refuses
/// them, naming it, on a daemon that does not list it. `(action id, verb)`.
/// Shrink-only in spirit: a verb that lands is no longer proposed.
pub const PROPOSED: &[(&str, &str)] = &[
    ("new-project", "workspaces.add"),
    ("delete-project", "workspaces.remove"),
    ("close-worktree", "worktrees.remove"),
    ("move-item-up", "sidebar.reorder"),
    ("move-item-down", "sidebar.reorder"),
];

/// The TUI action ids the GUI implements, in table order.
pub fn implemented() -> Vec<&'static str> {
    id_table()
        .into_iter()
        .map(|(id, _)| id)
        .filter(|id| !id.starts_with("gui-") && *id != "switch-font")
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// HostOnly TUI actions with a native GUI equivalent. They remain host-local
    /// and must not be sent to the daemon.
    const NATIVE_HOST_ONLY: &[&str] = &["redraw"];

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
            !implemented().contains(&"switch-font"),
            "the GUI reports the single bundled monospace face but cannot switch it"
        );
        let rows = rows();
        assert_eq!(rows.len(), 150, "the audit lists every ACTION_SPECS id");
        for id in implemented() {
            let route = rows
                .iter()
                .find(|(i, _)| *i == id)
                .unwrap_or_else(|| panic!("{id} is not a TUI action id"))
                .1;
            let proposed = route == "CatalogMissing" && PROPOSED.iter().any(|(p, _)| *p == id);
            let native_host_only = route == "HostOnly" && NATIVE_HOST_ONLY.contains(&id);
            assert!(
                matches!(route, "Local" | "Session" | "Catalog") || proposed || native_host_only,
                "{id} routes {route}: the GUI cannot run it without a daemon verb (list it in PROPOSED to build against a proposed one)"
            );
        }
    }

    /// The audited count: the 69-action baseline plus the following 21 actions
    /// now verified end to end (see `tests/` and the gate notes): `switch-account`,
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
            implemented().len() >= 90,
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
        // route table has 20 outstanding Local/Session ids, including
        // `switch-font` because only one usable bundled monospace family exists.
        let local_session_left: usize = ["Local", "Session"]
            .iter()
            .map(|r| by_route.get(r).map_or(0, |e| e.1.len()))
            .sum();
        assert!(
            local_session_left <= 20,
            "implementing an action must shrink the gap, never grow it"
        );
    }
}
