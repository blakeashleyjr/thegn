# Tasks — plugin UI extension decisions (THE-107)

- [x] Inventory enum vocabulary, loader support, render/input paths, config,
      docs, schemas, and tests for SidebarTab, Theme, and key zones.
- [x] Evaluate each surface against the common identity, negotiation, permission,
      ownership, placement, budget, degradation, help, and compatibility gate.
- [x] Decide adopt/defer/reject for SidebarTab; if adopted, define its bounded
      row/view model rather than arbitrary UI.
- [x] Decide adopt/defer/reject for Theme; compare a plugin provider with existing
      safe user-theme files and define token/contrast/persistence constraints.
- [x] Decide adopt/defer/reject for plugin key zones; default to focused-surface
      actions and host-owned conflict/dispatch/help behavior.
- [x] Publish the decisions in the plugin support matrix and ensure reserved/
      absent surfaces remain rejected by negotiation.
- [ ] Create and link three independently estimable Linear implementation issues
      and their OpenSpec deltas: `add-plugin-sidebar-tab`,
      `add-plugin-theme-contributions`, and `add-plugin-key-zones`; this decision
      change implements none of them. Delivery ownership is recorded in each
      issue and its delivery index entry.
- [x] Verify no task/spec duplicates THE-108 PanelSection runtime or THE-106
      general contract-alignment scope.
- [ ] Run strict OpenSpec and documentation/schema consistency gates and record
      their results before closing THE-107. Build and test commands are
      prohibited by this lane's environment instructions.
