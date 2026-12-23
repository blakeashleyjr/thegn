//! The app-backed accessibility tree: the hit-map tree
//! ([`Tree::from_hit_map`]) plus what only the model knows: row, tab and
//! dialog names, selected and expanded state, disabled reasons, the focused
//! terminal's text, the fields that have no hit region of their own, and the
//! modal rule (while a layer is open only it is reachable).

use thegn_ui_core::PaneId;

use super::{
    Action, FocusTarget, Node, NodeId, Role, States, Tree, canon_zone, focus_target,
    pane_button_name, zone_order,
};
use crate::app::{App, Focus};
use crate::hit::Hit;
use crate::surfaces::stale;
use crate::surfaces::{Overlay, SurfaceHit};
use crate::ui::hit_map::HitMap;
use crate::ui::id::ElementId;

/// Sorts a synthetic child after the painted siblings of its parent.
const AFTER: u64 = 1 << 60;

impl Tree {
    /// The full app-backed model: pane titles, the focused terminal's visible
    /// text and cursor, the selected tab and sidebar row, a named overlay,
    /// and the modal rule.
    pub fn from_app(app: &App, map: &HitMap) -> Self {
        let mut tree = Self::from_hit_map(map, focus_for(app));
        tree.name_controls(app);
        tree.add_panes(app);
        tree.add_fields(app);
        tree.add_sidebar_tree(app);
        tree.add_layers(app);
        if let Some(banner) = app.tui_banner() {
            tree.add_banner(&banner);
        }
        let input_mode = match app.input_mode() {
            crate::actions::InputMode::Normal => "Normal",
            crate::actions::InputMode::VimNormal => "Vim normal",
            crate::actions::InputMode::VimInsert => "Vim insert",
            crate::actions::InputMode::Emacs => "Emacs",
        };
        tree.add_status_note(27, "Keyboard mode", input_mode);
        tree.add_stale_notes(app);
        if app.sync_panes {
            tree.add_status_note(
                26,
                "Synchronized panes",
                "On. Typed input is sent to interactive panes in the active tab; observer panes are excluded.",
            );
        }
        if let Some(zone) = modal_zone(app) {
            tree.keep_only_modal(zone);
        }
        tree.prune_empty_groups();
        tree
    }

    /// Names, state and reasons that come from the model, for every painted
    /// control that has one.
    fn name_controls(&mut self, app: &App) {
        for node in self.nodes.values_mut() {
            let Some(hit) = node.hit else {
                continue;
            };
            match hit {
                Hit::Tab(i) => {
                    node.states.selected = i == app.active;
                    node.name = tab_title(app, i);
                }
                Hit::TabClose(i) => node.name = format!("Close tab {}", tab_title(app, i)),
                // What is on screen, not the stored preference: a narrow window
                // shows one zone at a time.
                Hit::MastSidebar => node.states.expanded = Some(app.sidebar_shown()),
                Hit::MastPanel => node.states.expanded = Some(app.panel_shown()),
                Hit::SidebarRow(i) => name_row(app, i, node),
                Hit::Pane(id) => {
                    node.name = if id == crate::app::drawer_ops::DRAWER_PANE {
                        format!("Drawer terminal: {}", app.drawer_title())
                    } else {
                        format!("Terminal: {}", pane_title(app, id))
                    };
                    node.states.focused =
                        app.focus == Focus::Center && focused_pane(app) == Some(id);
                    node.description = app.panes.get(&id).map(|pane| {
                        if pane.interactive {
                            "Interactive terminal: keyboard input is sent to this program."
                        } else {
                            "Observer terminal: output is readable; keyboard input is not sent to this program."
                        }
                        .to_string()
                    });
                }
                Hit::PinPane(id) => {
                    node.name = format!("Pinned terminal: {}", pane_title(app, id));
                    node.states.selected = app.session_pin_strip().selected == Some(id);
                    node.states.focused =
                        app.focus == Focus::Center && focused_pane(app) == Some(id);
                }
                Hit::PaneMode(id) => {
                    let mode = if app.panes.get(&id).is_some_and(|p| p.interactive) {
                        "interactive, keys go to the program"
                    } else {
                        "observer, keys do not reach the program"
                    };
                    node.name = format!("Pane interaction mode: {mode}");
                }
                Hit::PaneButton(id, button) => {
                    node.name = format!("{}, {}", pane_button_name(button), pane_title(app, id));
                }
                Hit::PaletteItem(i) => name_palette_item(app, i, node),
                Hit::DialogField(i) => name_dialog_field(app, i, node),
                Hit::DialogItem(i) => name_dialog_item(app, i, node),
                Hit::DialogButton(i) => name_dialog_button(app, i, node),
                Hit::MenuItem(i) => name_menu_item(app, i, node),
                Hit::PaletteBox => {
                    node.value = app.palette.as_ref().map(|p| p.query.clone());
                    node.states.expanded = Some(true);
                }
                Hit::Surface(surface) => name_surface(app, surface, node),
                _ => {}
            }
        }
        if matches!(app.surfaces.overlay.as_ref(), Some(Overlay::Diff(_))) {
            // The message editor is one text field (`add_fields`); its hit
            // region, which only takes the click that focuses it, adds nothing.
            let regions: Vec<NodeId> = self
                .nodes
                .values()
                .filter(|n| n.hit == Some(Hit::Surface(SurfaceHit::Search)))
                .map(|n| n.id)
                .collect();
            for id in regions {
                self.nodes.remove(&id);
            }
        }
        if let Some(Overlay::Settings(state)) = app.surfaces.overlay.as_ref()
            && state.tab != crate::surfaces::settings::Tab::Theme
        {
            // A value tab's controls are the rows: the row band behind them
            // would be announced a second time.
            let bands: Vec<NodeId> = self
                .nodes
                .values()
                .filter(|n| matches!(n.hit, Some(Hit::Surface(SurfaceHit::Row(_)))))
                .map(|n| n.id)
                .collect();
            for id in bands {
                self.nodes.remove(&id);
            }
        }
    }

    /// One group per pane, its toolbar inside it, and each visible pane's
    /// screen as a log plus its cursor and search field.
    fn add_panes(&mut self, app: &App) {
        let pane_nodes: Vec<(NodeId, PaneId)> = self
            .nodes
            .values()
            .filter_map(|n| match n.hit {
                Some(Hit::Pane(id)) => Some((n.id, id)),
                _ => None,
            })
            .collect();
        // The pane's own toolbar belongs inside it.
        for (pane_node, id) in &pane_nodes {
            for node in self.nodes.values_mut() {
                if let Some(Hit::PaneMode(p) | Hit::PaneButton(p, _)) = node.hit
                    && p == *id
                {
                    node.parent = Some(*pane_node);
                }
            }
        }
        let focused = focused_pane(app);
        for (parent, id) in pane_nodes {
            let Some(pane) = app.panes.get(&id) else {
                continue;
            };
            let mut snapshot = thegn_term::rich::RichSnapshot::default();
            pane.term.snapshot_full(&mut snapshot);
            let lines = (0..snapshot.rows)
                .map(|row| {
                    let mut line = String::new();
                    for col in 0..snapshot.cols {
                        if let Some(cell) = snapshot.get(row, col) {
                            line.push(cell.ch);
                            line.extend(snapshot.marks(row, col));
                        }
                    }
                    line.trim_end().to_string()
                })
                .collect::<Vec<_>>();
            let log = NodeId::from_element(ElementId::new(0xA12, &(id, "terminal-log")));
            let mut node = Node::new(
                log,
                Some(parent),
                AFTER,
                Role::Log,
                &format!("{} output", pane.display_title()),
            );
            node.value = Some(lines.join("\n"));
            node.states.focused = app.focus == Focus::Center && Some(id) == focused;
            self.insert(node);
            if snapshot.cursor_visible && snapshot.display_offset == 0 {
                let cursor = NodeId::from_element(ElementId::new(0xA12, &(id, "cursor")));
                let mut node = Node::new(
                    cursor,
                    Some(parent),
                    AFTER + 1,
                    Role::Text,
                    &format!(
                        "Cursor at row {}, column {}",
                        snapshot.cursor.0 + 1,
                        snapshot.cursor.1 + 1
                    ),
                );
                node.states = States::default();
                self.insert(node);
            }
        }
        if let Some(search) = app.search()
            && let Some(parent) = self.nodes.values().find_map(|n| match n.hit {
                Some(Hit::Pane(id)) if id == search.pane => Some(n.id),
                _ => None,
            })
        {
            let id = NodeId::from_element(ElementId::new(0xA14, &search.pane));
            let mut node = Node::new(
                id,
                Some(parent),
                AFTER + 2,
                Role::TextField,
                "Search terminal output",
            );
            node.value = Some(search.input.text().to_string());
            node.description = search.error.clone();
            node.states.focused = true;
            node.action = Some(Action::Focus(Hit::Pane(search.pane)));
            self.insert(node);
        }
    }

    /// Text fields drawn without a hit region of their own.
    fn add_fields(&mut self, app: &App) {
        if app.filter_active() {
            let group = self.ensure_group(canon_zone(11));
            let id = NodeId::from_element(ElementId::new(0xA18, "sidebar-filter"));
            let mut node = Node::new(id, Some(group), 1, Role::TextField, "Filter worktrees");
            node.value = Some(app.sb.filter.text().to_string());
            node.states.focused = app.sb.filter_editing;
            self.insert(node);
        }
        if let Some(Overlay::Diff(state)) = app.surfaces.overlay.as_ref() {
            let group = self.ensure_group(60);
            let id = NodeId::from_element(ElementId::new(0xA18, "commit-message"));
            let mut node = Node::new(
                id,
                Some(group),
                AFTER,
                Role::TextField,
                "Commit message, subject up to 72 characters",
            );
            node.value = Some(state.message.text().to_string());
            let editing = app.diff_editor_focused();
            node.states.focused = editing;
            node.description = Some(if editing {
                "Keyboard focus: commit editor. Ctrl+G switches focus to the diff.".into()
            } else {
                "Keyboard focus: diff navigation. Ctrl+G switches focus to the commit editor."
                    .into()
            });
            self.insert(node);
        }
    }

    /// Nest the sidebar rows by depth (project, worktree, session) and hang
    /// each row's "+" button inside its row.
    fn add_sidebar_tree(&mut self, app: &App) {
        // The hit map can survive a sidebar visibility/layout change until
        // the next paint. Drop its index-backed row controls before any early
        // return so delayed native requests cannot target hidden rows.
        self.nodes
            .retain(|_, node| !matches!(node.hit, Some(Hit::SidebarRow(_) | Hit::SidebarPlus(_))));
        // Do not materialize the daemon-owned list while the sidebar is
        // hidden, squeezed out of the layout, or excluded by a modal layer.
        // A visible empty sidebar still needs a tree node so the projection
        // remains rooted when there are no painted row hits.
        if app.layout().sidebar.is_none() || modal_zone(app).is_some() {
            return;
        }
        let tree_group = Self::group_id(12);
        self.ensure_group(12);
        let mut rows: Vec<(usize, NodeId)> = Vec::with_capacity(app.rows.len());
        // Painted rows are virtualised. Keep the whole daemon-projected tree
        // available to assistive technology, using the same stable identity
        // as the row will have when it enters the painted window.
        for (index, row) in app.rows.iter().enumerate() {
            let hit = Hit::SidebarRow(index);
            let id = NodeId::from_element(ElementId::new(12, &row.key));
            let mut node = Node::new(
                id,
                Some(tree_group),
                zone_order(12) | ((index as u64 + 1) << 8),
                Role::TreeItem,
                "",
            );
            name_row(app, index, &mut node);
            // Both native Focus and Click are dispatched against this stable
            // row identity. The request kind selects focus versus activation.
            node.action = Some(Action::Activate(hit));
            node.hit = Some(hit);
            node.sidebar_key = Some(row.key.clone());
            node.states.focused = app.focus == Focus::Sidebar
                && app.menu.is_none()
                && app.pair.is_none()
                && app.selected.as_ref() == Some(&row.key);
            self.insert(node);
            rows.push((index, id));
            if matches!(&row.kind, crate::model::RowKind::Worktree { .. }) {
                let plus_id = NodeId::from_element(ElementId::new(12, &row.key).child("plus"));
                let mut plus = Node::new(
                    plus_id,
                    Some(id),
                    1,
                    Role::Button,
                    &format!("New session in {}", short_row_name(row)),
                );
                plus.action = Some(Action::Activate(Hit::SidebarPlus(index)));
                plus.hit = Some(Hit::SidebarPlus(index));
                plus.sidebar_key = Some(row.key.clone());
                self.insert(plus);
            }
        }
        for (index, id) in &rows {
            if let Some(node) = self.nodes.get_mut(id) {
                node.order = zone_order(12) | ((*index as u64 + 1) << 8);
            }
        }
        let mut by_order: Vec<_> = rows.clone();
        by_order.sort_by_key(|(i, _)| *i);
        let mut ancestors: Vec<(u8, NodeId)> = Vec::new();
        for (index, id) in by_order {
            let Some(row) = app.rows.get(index) else {
                continue;
            };
            while ancestors
                .last()
                .is_some_and(|(depth, _)| *depth >= row.depth)
            {
                ancestors.pop();
            }
            let parent = ancestors.last().map_or(tree_group, |(_, p)| *p);
            if let Some(node) = self.nodes.get_mut(&id) {
                node.parent = Some(parent);
            }
            ancestors.push((row.depth, id));
        }
    }

    /// Name the layer groups from the model and give their lists a parent.
    fn add_layers(&mut self, app: &App) {
        if let Some(pair) = &app.pair {
            let group = self.ensure_group(21);
            if let Some(node) = self.nodes.get_mut(&group) {
                node.name = "Pair with this daemon?".into();
                node.description = Some(format!(
                    "{}. {} Your keystrokes will go to this server. Only continue if you started this pairing.",
                    pair.origin,
                    pair.warnings.join(". ")
                ));
                node.states.modal = true;
            }
            for (i, (choice, label)) in [
                (crate::app::pair::Choice::Cancel, "Cancel, default answer"),
                (crate::app::pair::Choice::Pair, "Pair with this daemon"),
            ]
            .into_iter()
            .enumerate()
            {
                let id = NodeId::from_element(ElementId::new(0xA19, &i));
                let mut node = Node::new(
                    id,
                    Some(group),
                    zone_order(21) | ((i as u64 + 1) << 8),
                    Role::Button,
                    label,
                );
                node.states.default = choice == crate::app::pair::Choice::Cancel;
                node.states.focused = pair.choice == choice;
                node.action = Some(Action::Pair(choice));
                self.insert(node);
            }
        } else if app.palette.is_some() {
            let group = self.ensure_group(21);
            let list_name = if app
                .palette
                .as_ref()
                .is_some_and(|p| p.pane_search.is_some())
            {
                "Pane search results"
            } else {
                "Commands"
            };
            self.group_listbox(group, "palette-listbox", list_name, |hit| {
                matches!(hit, Some(Hit::PaletteItem(_)))
            });
            if let Some(node) = self.nodes.get_mut(&group) {
                node.states.modal = true;
            }
        }
        if let Some(dialog) = &app.dialog {
            let group = self.ensure_group(41);
            if let Some(node) = self.nodes.get_mut(&group) {
                node.name = dialog.title.clone();
                if !dialog.lines.is_empty() {
                    node.description = Some(dialog.lines.join(" "));
                }
                node.states.modal = true;
            }
            self.group_listbox(group, "dialog-listbox", "Choices", |hit| {
                matches!(hit, Some(Hit::DialogItem(_)))
            });
            // What the dialog says about what it is doing or why it failed.
            for (k, (kind, text)) in [("Error", &dialog.error), ("Working", &dialog.busy)]
                .into_iter()
                .filter_map(|(kind, text)| text.as_ref().map(|t| (kind, t)))
                .enumerate()
            {
                let id = NodeId::from_element(ElementId::new(0xA1D, &k));
                let mut node = Node::new(
                    id,
                    Some(group),
                    AFTER + k as u64,
                    Role::Status,
                    &format!("{kind}: {text}"),
                );
                node.states.live = true;
                self.insert(node);
            }
        }
        if app.menu.is_some() {
            let group = self.ensure_group(42);
            if let Some(node) = self.nodes.get_mut(&group) {
                node.states.modal = true;
            }
        }
        if let Some(overlay) = app.surfaces.overlay.as_ref() {
            let group = self.ensure_group(60);
            if let Some(node) = self.nodes.get_mut(&group) {
                node.name = overlay_label(overlay).into();
                node.states.modal = true;
            }
            self.add_overlay_content(group, overlay, app);
        }
    }

    /// The overlay's lists in containers, and the content it shows that has
    /// no control of its own (a help page, a PR, a log).
    fn add_overlay_content(&mut self, group: NodeId, overlay: &Overlay, app: &App) {
        let rows = |hit: Option<Hit>| matches!(hit, Some(Hit::Surface(SurfaceHit::Row(_))));
        let list_name = match overlay {
            Overlay::Help(state) if state.results.is_some() => Some("Search results"),
            Overlay::Help(_) => Some("Help pages"),
            Overlay::Settings(_) => Some("Themes"),
            Overlay::Keymap(_) => Some("Key bindings"),
            Overlay::Inbox(_) => Some("Notifications"),
            Overlay::Calendar(_) => Some("Calendar days"),
            Overlay::Diff(_) => Some("Changed files"),
            Overlay::Checks(_) => Some("Checks"),
            Overlay::Bindings(_) => Some("Binding choices"),
            Overlay::Search(_) => Some("Global search results"),
            Overlay::Launch(_) => Some("Launch catalog"),
            Overlay::ThemeBuilder(_) => Some("Theme colour roles"),
            Overlay::SetupWizard(_) => None,
            Overlay::Media(_) => None,
            Overlay::Replay(_) => None,
            Overlay::Gallery(_) => None,
            Overlay::PullRequest(_)
            | Overlay::Queues(_)
            | Overlay::Usage(_)
            | Overlay::Monitor(_) => None,
            Overlay::Pipeline(_) => Some("Pipeline runs"),
            Overlay::Shares(_) => Some("Shares and forwards"),
        };
        if let Some(name) = list_name {
            self.group_listbox(group, "overlay-list", name, rows);
        }
        if matches!(overlay, Overlay::Diff(_)) {
            // The selected hunk's lines, which a range can be selected from.
            self.group_listbox(group, "diff-lines", "Diff lines", |hit| {
                matches!(hit, Some(Hit::Surface(SurfaceHit::Link(_))))
            });
        }
        if matches!(overlay, Overlay::Settings(_)) {
            self.group_container(
                group,
                "overlay-tabs",
                Role::TabList,
                "Settings sections",
                |hit| matches!(hit, Some(Hit::Surface(SurfaceHit::Tab(_)))),
            );
        }
        let mut lines: Vec<String> = Vec::new();
        match overlay {
            Overlay::Help(state) => {
                lines = state.blocks.iter().flat_map(block_lines).collect();
                if let Some(page) = self
                    .nodes
                    .values_mut()
                    .find(|n| n.hit == Some(Hit::Surface(SurfaceHit::Page)))
                {
                    page.role = Role::Group;
                    let parent = page.id;
                    self.add_lines(parent, &lines);
                    return;
                }
            }
            Overlay::PullRequest(state) => {
                lines = pr_lines(state);
            }
            Overlay::Checks(state) => {
                let log = state.lines();
                let id = NodeId::from_element(ElementId::new(0xA1B, "check-log"));
                let name = state
                    .checks
                    .get(state.selected)
                    .map_or("Log".to_string(), |c| format!("Log of {}", c.name));
                let mut node = Node::new(id, Some(group), AFTER, Role::Log, &name);
                node.value = Some(log.join("\n"));
                self.insert(node);
            }
            Overlay::Diff(state) => {
                if let Some(err) = &state.error {
                    lines.push(format!("Error: {err}"));
                }
                if let Some(busy) = &state.busy {
                    lines.push(format!("{busy}…"));
                }
            }
            Overlay::Bindings(state) => {
                if let Some(confirmation) = state.confirmation_detail() {
                    lines.push(format!("Confirmation: {confirmation}"));
                }
                if let Some(error) = &state.error {
                    lines.push(format!("Error: {error}"));
                }
                if state.busy {
                    lines.push("Applying binding…".into());
                }
            }
            Overlay::Calendar(state) => {
                if let Some(refusal) = &state.refusal {
                    lines.push(refusal.clone());
                } else if !state.available {
                    lines.push("not available on this daemon (calendar.v1)".into());
                } else if let Some(view) = app.calendar_view(state.year, state.month) {
                    if app
                        .calendar_stale(state.year, state.month)
                        .is_some_and(|(stale, _)| stale == Some(true))
                    {
                        lines
                            .push("Calendar data is stale; showing the last saved snapshot".into());
                    }
                    if let Some(error) = &view.error {
                        lines.push(format!("Calendar: {error}"));
                    }
                    if view.truncated {
                        lines.push("Calendar data was truncated".into());
                    }
                } else {
                    lines.push("Waiting for this month's calendar topic".into());
                }
            }
            // The status line is a named region of its own (message, problem or
            // count), so nothing is repeated here.
            Overlay::Search(_) => {}
            Overlay::ThemeBuilder(state) => {
                if state.dirty() {
                    lines.push(
                        "The theme is edited and not saved; Escape puts the old one back".into(),
                    );
                }
            }
            Overlay::SetupWizard(state) => {
                lines.push(format!(
                    "Step {} of 8: {}",
                    state.current + 1,
                    state.step().title()
                ));
                lines.push(state.step().body().into());
                lines.push(format!(
                    "Step {} of 8; checkpoint is kept if you cancel.",
                    state.current + 1
                ));
            }
            Overlay::Launch(state) => {
                if let Some(error) = &state.error {
                    lines.push(error.clone());
                }
                if state.loading {
                    lines.push("Loading launch catalog".into());
                }
                if state.launching {
                    lines.push("Launching selected entry".into());
                }
            }
            Overlay::Replay(state) => {
                lines.push(format!("Replay of {}", state.cast.name));
                lines.push(state.status());
                if let Some(note) = &state.note {
                    lines.push(note.clone());
                }
            }
            Overlay::Gallery(state) => {
                lines.push("Plugin app widgets: Tab moves focus, Space selects".into());
                if let Some(last) = state.last_event() {
                    lines.push(format!("Last event: {last}"));
                }
            }
            Overlay::Media(state) => {
                if state.loading {
                    lines.push("Checking the local media adapter".into());
                }
                if let Some(error) = &state.error {
                    lines.push(format!("Media adapter: {error}"));
                }
                if let Some(snapshot) = &state.snapshot {
                    lines.push(format!("Player: {}", snapshot.player));
                    lines.push(format!("Now playing: {}", snapshot.now_playing));
                }
            }
            _ => {}
        }
        self.add_lines(group, &lines);
    }

    /// Plain text lines as read-only children of `parent`, after its controls.
    fn add_lines(&mut self, parent: NodeId, lines: &[String]) {
        for (k, line) in lines
            .iter()
            .enumerate()
            .filter(|(_, l)| !l.trim().is_empty())
        {
            let id = NodeId::from_element(ElementId::new(0xA1C, &(parent.0, k)));
            self.insert(Node::new(
                id,
                Some(parent),
                AFTER + k as u64,
                Role::Text,
                line.trim(),
            ));
        }
    }

    /// A listbox inside `group` that takes over the nodes `pick` selects,
    /// ordered where its first option was.
    fn group_listbox(
        &mut self,
        group: NodeId,
        key: &str,
        name: &str,
        pick: impl Fn(Option<Hit>) -> bool,
    ) -> Option<NodeId> {
        self.group_container(group, key, Role::ListBox, name, pick)
    }

    /// A container of `role` inside `group` that takes over the nodes `pick`
    /// selects, ordered where the first of them was.
    fn group_container(
        &mut self,
        group: NodeId,
        key: &str,
        role: Role,
        name: &str,
        pick: impl Fn(Option<Hit>) -> bool,
    ) -> Option<NodeId> {
        let members: Vec<(NodeId, u64)> = self
            .nodes
            .values()
            .filter(|n| pick(n.hit))
            .map(|n| (n.id, n.order))
            .collect();
        let order = members.iter().map(|(_, o)| *o).min()?;
        let id = NodeId::from_element(ElementId::new(0xA15, key));
        self.insert(Node::new(id, Some(group), order, role, name));
        for (member, _) in members {
            if let Some(node) = self.nodes.get_mut(&member) {
                node.parent = Some(id);
            }
        }
        Some(id)
    }

    fn add_banner(&mut self, banner: &str) {
        self.add_status_note(23, "TUI mode", banner);
    }

    /// A polite status line outside the content (`key` keeps its id stable).
    fn add_status_note(&mut self, key: u32, title: &str, text: &str) {
        let group = NodeId::from_element(ElementId::new(0xA11, &key));
        let mut node = Node::new(group, Some(self.root()), zone_order(9), Role::Status, title);
        node.value = Some(text.to_string());
        node.states.live = true;
        self.insert(node);
    }

    /// Data that is the last one known, not live, says so (and says what is
    /// off because of it), the way the screen does.
    fn add_stale_notes(&mut self, app: &App) {
        let now = app.wall_now_ms();
        if let Some(st) = app.sidebar_stale() {
            let text = format!(
                "Worktree list details are stale, {}",
                stale::as_of(st.since_ms, now)
            );
            self.add_status_note(24, "Stale sidebar", &text);
        }
        if let Some(wt) = app.panel_worktree()
            && let Some(st) = app.panel_stale(&wt)
        {
            let mut text = format!("Panel is stale, {}", stale::as_of(st.since_ms, now));
            if app.git_stale(&wt).is_some() {
                text.push_str(&format!(
                    ". Commit, stage, pull and push are disabled: {}",
                    stale::MUTATION_REASON
                ));
            }
            self.add_status_note(25, "Stale panel", &text);
        }
    }

    /// Everything outside the modal layer (and the notifications, which are
    /// announcements, not content) becomes unreachable.
    fn keep_only_modal(&mut self, zone: u32) {
        let keep = [
            Self::group_id(canon_zone(zone)),
            Self::group_id(61),
            NodeId::from_element(ElementId::new(0xA11, &23_u32)),
        ];
        let doomed: Vec<NodeId> = self
            .nodes
            .values()
            .filter(|n| n.parent == Some(self.root()) && !keep.contains(&n.id))
            .map(|n| n.id)
            .collect();
        for id in doomed {
            self.remove_subtree(id);
        }
    }
}

/// A help page block as readable lines.
fn block_lines(block: &crate::surfaces::markdown::Block) -> Vec<String> {
    use crate::surfaces::markdown::{Block, plain};
    match block {
        Block::Heading { spans, .. } | Block::Para(spans) | Block::Quote(spans) => {
            vec![plain(spans)]
        }
        Block::Code(code) => code.lines().map(str::to_string).collect(),
        Block::List(items) => items
            .iter()
            .map(|item| match item.number {
                Some(n) => format!("{n}. {}", plain(&item.spans)),
                None => plain(&item.spans),
            })
            .collect(),
        Block::Rule => Vec::new(),
        Block::Table { header, rows } => std::iter::once(header.join(", "))
            .chain(rows.iter().map(|row| row.join(", ")))
            .collect(),
    }
}

/// A pull request page as readable lines.
fn pr_lines(state: &crate::surfaces::pr::PrState) -> Vec<String> {
    let Some(pr) = &state.pull_request else {
        return vec![
            state
                .unavailable
                .clone()
                .unwrap_or_else(|| "No pull request for this worktree".into()),
        ];
    };
    let mut lines = vec![
        format!("#{} {}", pr.number, pr.title),
        format!(
            "{}{}, {} into {}",
            pr.state,
            if pr.draft { " (draft)" } else { "" },
            pr.head,
            pr.base
        ),
    ];
    if let Some(m) = &pr.mergeability {
        lines.push(format!("Mergeability: {m}"));
    }
    if !pr.labels.is_empty() {
        lines.push(format!("Labels: {}", pr.labels.join(", ")));
    }
    for reviewer in &pr.reviewers {
        lines.push(format!("Reviewer {}: {}", reviewer.name, reviewer.state));
    }
    lines.extend(pr.description.lines().map(str::to_string));
    for comment in &pr.comments {
        lines.push(format!("Comment by {}: {}", comment.author, comment.body));
    }
    lines
}

/// The zone of the layer that has the modal focus, highest first.
fn modal_zone(app: &App) -> Option<u32> {
    // A dialog asked from inside a surface is above it.
    if app.dialog.is_some() {
        Some(41)
    } else if app.surfaces.overlay.is_some() {
        Some(60)
    } else if app.menu.is_some() {
        Some(42)
    } else if app.pair.is_some() || app.palette.is_some() {
        Some(21)
    } else {
        None
    }
}

fn overlay_label(overlay: &Overlay) -> &'static str {
    match overlay {
        Overlay::Help(_) => "Help",
        Overlay::Settings(_) => "Settings",
        Overlay::Keymap(_) => "Key bindings",
        Overlay::Inbox(_) => "Notifications inbox",
        Overlay::Diff(_) => "Git diff",
        Overlay::PullRequest(_) => "Pull request",
        Overlay::Checks(_) => "Checks and CI logs",
        Overlay::Queues(_) => "Queues and issues",
        Overlay::Usage(_) => "Account usage",
        Overlay::Monitor(_) => "Metrics and client monitor",
        Overlay::Calendar(_) => "Calendar and world clocks",
        Overlay::Pipeline(_) => "Pipeline board",
        Overlay::Shares(_) => "Shares",
        Overlay::Bindings(state) => match state.mode {
            Some(crate::surfaces::bindings::PickerMode::Account) => "Switch account",
            Some(crate::surfaces::bindings::PickerMode::Bundle) => "Switch environment bundle",
            Some(crate::surfaces::bindings::PickerMode::Identity) => "Switch identity",
            Some(crate::surfaces::bindings::PickerMode::Connections) => "Account access",
            None => "Binding picker",
        },
        Overlay::Search(state) => {
            if state.mode != crate::surfaces::search::Mode::Search {
                "Search and replace"
            } else {
                "Global search"
            }
        }
        Overlay::Launch(_) => "Launch menu",
        Overlay::ThemeBuilder(_) => "Theme builder",
        Overlay::SetupWizard(_) => "Setup wizard",
        Overlay::Media(_) => "Now Playing",
        Overlay::Replay(_) => "Replay of a GUI recording",
        Overlay::Gallery(_) => "Plugin app gallery",
    }
}

fn focused_pane(app: &App) -> Option<PaneId> {
    app.input_target_id()
}

fn pane_title(app: &App, id: PaneId) -> String {
    app.panes
        .get(&id)
        .map_or_else(|| format!("pane {id}"), |p| p.display_title().to_string())
}

fn tab_title(app: &App, index: usize) -> String {
    app.tabs.get(index).map_or_else(
        || format!("Tab {}", index + 1),
        |tab| {
            let more = tab.tree.pane_ids().len().saturating_sub(1);
            let title = pane_title(app, tab.focus);
            if more > 0 {
                format!("{title}, and {more} more panes")
            } else {
                title
            }
        },
    )
}

/// "1 live session", "2 live sessions".
fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn name_row(app: &App, index: usize, node: &mut Node) {
    use crate::model::RowKind;
    let Some(row) = app.rows.get(index) else {
        return;
    };
    node.states.selected = Some(&row.key) == app.selected.as_ref();
    node.name = match &row.kind {
        RowKind::Repo {
            name,
            worktrees,
            collapsed,
        } => {
            node.states.expanded = Some(!collapsed);
            format!(
                "Project {name}, {}",
                plural(*worktrees, "worktree", "worktrees")
            )
        }
        RowKind::Folder {
            name,
            count,
            collapsed,
            ..
        } => {
            node.states.expanded = Some(!collapsed);
            format!("Folder {name}, {}", plural(*count, "worktree", "worktrees"))
        }
        RowKind::Worktree {
            branch,
            live,
            badges,
            ..
        } => {
            let mut detail = vec![plural(*live, "live session", "live sessions")];
            if badges.dirty > 0 {
                detail.push(plural(
                    badges.dirty as usize,
                    "changed file",
                    "changed files",
                ));
            }
            if badges.ahead > 0 {
                detail.push(plural(
                    badges.ahead as usize,
                    "commit ahead",
                    "commits ahead",
                ));
            }
            if badges.behind > 0 {
                detail.push(plural(
                    badges.behind as usize,
                    "commit behind",
                    "commits behind",
                ));
            }
            if badges.pinned {
                detail.push("pinned".into());
            }
            if let Some(pr) = &badges.pr {
                detail.push(format!("pull request {pr:?}"));
            }
            if let Some(ci) = &badges.ci {
                detail.push(format!("checks {ci:?}"));
            }
            format!("Worktree {branch}, {}", detail.join(", "))
        }
        RowKind::Session { label, state, .. } => format!("Session {label}, {state:?}"),
        RowKind::Other { count } => format!("Other sessions, {count}"),
    };
}

/// A row without its detail: what its "+" button names.
fn short_row_name(row: &crate::model::SidebarRow) -> String {
    use crate::model::RowKind;
    match &row.kind {
        RowKind::Repo { name, .. } => format!("project {name}"),
        RowKind::Folder { name, .. } => format!("folder {name}"),
        RowKind::Worktree { branch, .. } => format!("worktree {branch}"),
        RowKind::Session { label, .. } => format!("session {label}"),
        RowKind::Other { .. } => "other sessions".into(),
    }
}

fn name_palette_item(app: &App, index: usize, node: &mut Node) {
    let Some(palette) = &app.palette else { return };
    let abs = palette.top + index;
    if let Some(item) = palette.items.get(abs) {
        node.name = item.label.clone();
        node.description = item.hint.as_ref().map(|hint| format!("shortcut {hint}"));
        node.states.selected = abs == palette.selected;
        node.states.focused = false;
    }
}

fn name_dialog_field(app: &App, index: usize, node: &mut Node) {
    use crate::app::dialog::Field;
    let Some(field) = app.dialog.as_ref().and_then(|d| d.fields.get(index)) else {
        return;
    };
    match field {
        Field::Text { label, input, .. } => {
            node.name = label.clone();
            node.value = Some(input.text().to_string());
            node.role = Role::TextField;
        }
        Field::Choice {
            label,
            options,
            index,
        } => {
            node.name = label.clone();
            node.value = options.get(*index).cloned();
            node.role = Role::ComboBox;
        }
        Field::Toggle { label, on } => {
            node.name = label.clone();
            node.states.checked = Some(*on);
            node.role = Role::Switch;
        }
    }
}

fn name_dialog_item(app: &App, index: usize, node: &mut Node) {
    let Some(dialog) = &app.dialog else { return };
    let Some(pick) = &dialog.pick else { return };
    let first = dialog
        .geom(app.layout().window, app.scale)
        .list
        .as_ref()
        .map_or(0, |list| list.first);
    let abs = first + index;
    if let Some(item) = pick.items.get(abs) {
        node.name = item.label.clone();
        node.description = (!item.hint.is_empty()).then(|| item.hint.clone());
        node.states.selected = abs == pick.selected;
    }
}

fn name_dialog_button(app: &App, index: usize, node: &mut Node) {
    let Some(dialog) = &app.dialog else { return };
    if let Some(button) = dialog.buttons.get(index) {
        node.name = button.label.clone();
        node.states.default = dialog.fields.is_empty() && index == 0;
        node.states.disabled = !button.enabled;
        if !button.enabled {
            node.description = Some(
                dialog
                    .busy
                    .as_deref()
                    .map_or_else(|| "unavailable".into(), |busy| busy.to_string()),
            );
        }
    }
}

fn name_menu_item(app: &App, index: usize, node: &mut Node) {
    let Some(menu) = &app.menu else { return };
    if let Some(item) = menu.items.get(index) {
        node.name = item.label.clone();
        node.states.selected = menu.selected == Some(index);
        node.description = if item.enabled {
            item.hint.as_ref().map(|hint| format!("shortcut {hint}"))
        } else {
            item.reason
                .as_ref()
                .map(|reason| format!("unavailable: {reason}"))
        };
    }
}

fn name_surface(app: &App, surface: SurfaceHit, node: &mut Node) {
    match surface {
        SurfaceHit::Toast(i) => {
            if let Some(toast) = app.surfaces.toasts.items().get(usize::from(i)) {
                let repeat = if toast.count > 1 {
                    format!(", repeated {} times", toast.count)
                } else {
                    String::new()
                };
                node.name = format!(
                    "{} notification: {}{repeat}",
                    toast.level.word(),
                    toast.text
                );
            }
            node.states.live = true;
        }
        SurfaceHit::ToastClose(i) => {
            if let Some(toast) = app.surfaces.toasts.items().get(usize::from(i)) {
                node.name = format!("Dismiss notification: {}", toast.text);
            }
        }
        SurfaceHit::Search => {
            node.name = match app.surfaces.overlay.as_ref() {
                Some(Overlay::Help(_)) => "Search the help",
                Some(Overlay::Checks(_)) => "Search the log",
                Some(Overlay::Keymap(_)) => "Filter key bindings",
                Some(Overlay::Bindings(_)) => "Filter binding choices",
                Some(Overlay::Search(_)) => "Search file contents",
                Some(Overlay::Launch(_)) => "Filter launch catalog",
                Some(Overlay::ThemeBuilder(_)) => "Hex value",
                None if app.search().is_some() => "Search this pane",
                _ => "Search",
            }
            .into();
            node.value = match app.surfaces.overlay.as_ref() {
                Some(Overlay::Help(state)) => Some(state.input.text().to_string()),
                Some(Overlay::Checks(state)) => Some(state.search.text().to_string()),
                Some(Overlay::Bindings(state)) => Some(state.filter.text().to_string()),
                Some(Overlay::Search(state)) => Some(state.query.text().to_string()),
                Some(Overlay::Launch(state)) => Some(state.filter.text().to_string()),
                Some(Overlay::ThemeBuilder(state)) => Some(state.hex.text().to_string()),
                None => app.search().map(|state| state.input.text().to_string()),
                _ => None,
            };
            if let Some(Overlay::ThemeBuilder(state)) = app.surfaces.overlay.as_ref() {
                node.states.focused = state.focus == crate::surfaces::theme_builder::Field::Hex;
                // A refused value says why; a good one says how the role reads.
                node.description = if state.hex_valid() {
                    Some(state.readout().sentence(state.role()))
                } else {
                    Some(crate::surfaces::theme_builder::hex_problem(
                        state.hex.text(),
                    ))
                };
            }
            if let Some(Overlay::Search(state)) = app.surfaces.overlay.as_ref() {
                node.states.disabled = !app.daemon_features.search_v1 || state.stale;
                node.description = if !app.daemon_features.search_v1 {
                    Some("not available on this daemon".into())
                } else if state.stale {
                    Some("worktree data is stale; wait for a live update".into())
                } else {
                    Some(format!(
                        "Regex {}; case-sensitive {}; whole-word {}; scope {}; include {}; exclude {}",
                        if state.regex { "on" } else { "off" },
                        if state.case_sensitive { "on" } else { "off" },
                        if state.whole_word { "on" } else { "off" },
                        if state.scope == crate::surfaces::search::Scope::All {
                            "all worktrees"
                        } else {
                            "selected worktree"
                        },
                        if state.include.text().is_empty() {
                            "all files"
                        } else {
                            state.include.text()
                        },
                        if state.exclude.text().is_empty() {
                            "none"
                        } else {
                            state.exclude.text()
                        },
                    ))
                };
            }
        }
        SurfaceHit::Tab(i) => {
            if let Some(Overlay::Settings(state)) = app.surfaces.overlay.as_ref() {
                node.states.selected =
                    crate::surfaces::settings::Tab::ALL.get(usize::from(i)) == Some(&state.tab);
            }
        }
        SurfaceHit::Row(i) => {
            node.states.selected = overlay_selected_row(app) == Some(usize::from(i));
            if matches!(app.surfaces.overlay, Some(Overlay::Inbox(_)))
                && app
                    .surfaces
                    .inbox
                    .get(usize::from(i))
                    .is_some_and(|entry| entry.remote.is_some())
                && let Some(reason) = app.notification_reason()
            {
                node.states.disabled = true;
                node.description = Some(format!("unavailable: {reason}"));
            } else if let Some(Overlay::Bindings(state)) = app.surfaces.overlay.as_ref()
                && let Some(choice) = state.choices().get(usize::from(i))
            {
                node.states.checked = Some(choice.active);
                if let Some(reason) = &choice.disabled_reason {
                    node.states.disabled = true;
                    node.description = Some(format!("unavailable: {reason}"));
                } else if state.busy {
                    node.states.disabled = true;
                    node.description = Some("unavailable: a binding update is in progress".into());
                }
            } else if let Some(Overlay::Launch(state)) = app.surfaces.overlay.as_ref()
                && let Some(entry) = state.filtered().get(usize::from(i))
            {
                if !entry.launchable {
                    node.states.disabled = true;
                    node.description = Some(format!("disabled: {}", entry.description));
                } else if !app.launch_v1 {
                    node.states.disabled = true;
                    node.description = Some("not available on this daemon".into());
                } else if app.worktrees_stale() || state.worktree.is_none() || state.launching {
                    node.states.disabled = true;
                    node.description = Some(if app.worktrees_stale() {
                        "worktree data is stale".into()
                    } else if state.worktree.is_none() {
                        "select a worktree first".into()
                    } else {
                        "launch in progress".into()
                    });
                }
            }
        }
        SurfaceHit::Link(i) => match app.surfaces.overlay.as_ref() {
            // A diff line: selected when it is inside the selected range.
            Some(Overlay::Diff(state)) => {
                // A row of the hunk, selectable: an option, not a link.
                node.role = Role::ListBoxOption;
                node.states.selected = state
                    .selection()
                    .is_some_and(|(from, to)| (from..=to).contains(&(usize::from(i) + 1)));
            }
            // A link of a pull request page: selected when the keyboard is on it.
            Some(Overlay::PullRequest(state)) => {
                node.states.selected = state.link == Some(usize::from(i));
            }
            _ => {}
        },
        SurfaceHit::Action(i) => {
            // The view buttons are a set of which one is current.
            if matches!(app.surfaces.overlay, Some(Overlay::Diff(_)))
                && app
                    .with_diff(|s, env| crate::surfaces::diff_bar::item(s, env, i))
                    .flatten()
                    .is_some_and(|item| item.selected)
            {
                node.states.selected = true;
            }
            if let Some(Overlay::Search(state)) = app.surfaces.overlay.as_ref() {
                node.states.selected |=
                    (i == 4 && !state.confirm_apply) || (i == 5 && state.confirm_apply);
                // The replacement and glob fields are text fields.
                let field = match i {
                    6 => Some(("Replacement", state.replacement.text(), 1)),
                    7 => Some(("Include globs", state.include.text(), 2)),
                    8 => Some(("Exclude globs", state.exclude.text(), 3)),
                    _ => None,
                };
                if let Some((name, value, which)) = field {
                    node.role = Role::TextField;
                    node.name = name.into();
                    node.value = Some(value.to_string());
                    node.states.focused = state.focused_field == which;
                    node.description = state.problem().filter(|p| p.field == which).map(|p| p.text);
                }
                // The option buttons say whether they are on.
                use crate::surfaces::search::option;
                let on = match i {
                    option::REGEX => Some(state.regex),
                    option::CASE => Some(state.case_sensitive),
                    option::WORD => Some(state.whole_word),
                    option::SCOPE => Some(state.scope == crate::surfaces::search::Scope::All),
                    _ => None,
                };
                if let Some(on) = on {
                    node.states.checked = Some(on);
                }
            }
            if let Some(Overlay::ThemeBuilder(state)) = app.surfaces.overlay.as_ref()
                && i == crate::app::theme_builder_ops::code::NAME
            {
                node.role = Role::TextField;
                node.name = "Theme name".into();
                node.value = Some(state.name.text().to_string());
                node.states.focused = state.focus == crate::surfaces::theme_builder::Field::Name;
                node.description = (!state.name.text().is_empty())
                    .then(|| state.name_problem())
                    .flatten();
            }
            if let Some(Overlay::Launch(state)) = app.surfaces.overlay.as_ref()
                && (10..=14).contains(&i)
            {
                node.states.selected =
                    crate::surfaces::launch::KindFilter::ALL[usize::from(i - 10)] == state.kind;
            }
            name_action_reason(app, i, node)
        }
        _ => {}
    }
}

/// Why a disabled header action is off.
fn name_action_reason(app: &App, index: u8, node: &mut Node) {
    if !node.states.disabled {
        return;
    }
    node.description = match app.surfaces.overlay.as_ref() {
        Some(Overlay::Checks(state)) => crate::surfaces::checks::CiButton::from_code(index)
            .and_then(|button| {
                crate::surfaces::checks::availability(
                    state.checks.get(state.selected),
                    button,
                    crate::surfaces::checks::CiEnv {
                        control_v1: app.daemon_features.ci_control_v1,
                        busy: state.busy,
                    },
                )
                .err()
            }),
        Some(Overlay::Inbox(_)) if index == 0 => Some(
            app.notification_reason()
                .or_else(|| {
                    app.surfaces
                        .inbox
                        .busy()
                        .then(|| "A notification update is in progress".into())
                })
                .unwrap_or_else(|| "There are no notifications".into()),
        ),
        Some(Overlay::Inbox(_)) => Some("There are no client notifications to clear".into()),
        Some(Overlay::Diff(_)) => diff_action_reason(app, index),
        Some(Overlay::ThemeBuilder(state))
            if index == crate::app::theme_builder_ops::code::SAVE =>
        {
            state.name_problem()
        }
        Some(Overlay::Search(state)) if index == 5 => Some(if !app.daemon_features.search_v1 {
            "not available on this daemon".into()
        } else if state.stale || app.worktrees_stale() {
            "worktree data is stale; wait for a live update".into()
        } else if state.in_flight {
            "a search or replacement request is in progress".into()
        } else if state
            .preview
            .as_ref()
            .is_some_and(|p| p.replacements.is_empty())
        {
            "there are no replacements to apply".into()
        } else {
            "move focus to Apply to confirm the destructive replacement".into()
        }),
        None if (10..=12).contains(&index) => {
            let stale = app
                .panel_worktree()
                .is_some_and(|wt| app.git_stale(&wt).is_some())
                && index > 10;
            if stale {
                Some(format!("unavailable: {}", stale::MUTATION_REASON))
            } else {
                app.surfaces
                    .git_busy
                    .as_ref()
                    .map(|op| format!("{op} is in progress"))
            }
        }
        // The panel's "Unstage all": the same sentence the panel's own check gives.
        None if index == 14 => app.panel_files().and_then(|(wt, files)| {
            let (index_v1, stale, busy) = app.panel_git_env(&wt);
            crate::app::panel_git::unstage_all(
                &files,
                &crate::app::panel_git::Env {
                    index_v1,
                    reviewed_discard: app.daemon_features.git_discard_v1,
                    stale,
                    git_busy: busy.as_deref(),
                },
            )
            .err()
            .map(|why| format!("unavailable: {why}"))
        }),
        _ => None,
    };
}

/// Why one of the diff surface's buttons is off, in the words the screen
/// uses: the same sentence [`crate::surfaces::diff_bar`] gives the caption.
fn diff_action_reason(app: &App, index: u8) -> Option<String> {
    let item = app
        .with_diff(|s, env| crate::surfaces::diff_bar::item(s, env, index))
        .flatten()?;
    item.reason.map(|why| format!("unavailable: {why}"))
}

/// The grid cell the calendar's cursor is in: the row id of its day.
fn calendar_slot(app: &App, state: &crate::surfaces::calendar::CalendarState) -> usize {
    let sunday =
        crate::surfaces::calendar::sunday_first(app.calendar_view(state.year, state.month));
    crate::surfaces::calendar::selected_slot(state, sunday)
}

/// The selected row of the open list overlay.
fn overlay_selected_row(app: &App) -> Option<usize> {
    match app.surfaces.overlay.as_ref()? {
        Overlay::Help(state) => Some(state.sel),
        Overlay::Settings(state) => Some(state.theme_sel),
        Overlay::Keymap(state) => Some(state.sel),
        Overlay::Inbox(state) => Some(state.sel),
        Overlay::Diff(state) => Some(state.selected),
        Overlay::Checks(state) => Some(state.selected),
        Overlay::Bindings(state) => Some(state.selected),
        Overlay::Search(state) => Some(state.selected),
        Overlay::Launch(state) => Some(state.selected),
        Overlay::ThemeBuilder(state) => Some(state.selected),
        Overlay::Pipeline(state) => Some(state.selected),
        Overlay::Shares(state) => Some(state.selected),
        Overlay::Calendar(state) => Some(calendar_slot(app, state)),
        Overlay::SetupWizard(_)
        | Overlay::Media(_)
        | Overlay::Replay(_)
        | Overlay::Gallery(_) => None,
        Overlay::PullRequest(_) | Overlay::Queues(_) | Overlay::Usage(_) | Overlay::Monitor(_) => {
            None
        }
    }
}

/// Where keyboard focus is, in terms of hits.
fn focus_for(app: &App) -> FocusTarget {
    let mut focus = focus_target(app.focus, focused_pane(app));
    if let Some(item) = app.panel_focus_hit() {
        focus.hit = Some(Hit::Surface(item));
    }
    if let Some(hit) = app.overlay_focus() {
        focus.hit = Some(hit);
    } else if app.palette.is_some() {
        focus.hit = Some(Hit::PaletteBox);
    } else if let Some(overlay) = app.surfaces.overlay.as_ref() {
        focus.hit = match overlay {
            Overlay::Help(state) => Some(match state.focus {
                crate::surfaces::help::Focus::List => {
                    Hit::Surface(SurfaceHit::Row(state.sel as u16))
                }
                crate::surfaces::help::Focus::Page => Hit::Surface(SurfaceHit::Page),
            }),
            Overlay::Settings(state) => Some(Hit::Surface(
                if state.tab == crate::surfaces::settings::Tab::Theme {
                    SurfaceHit::Row(state.theme_sel as u16)
                } else {
                    SurfaceHit::Control(state.row as u16)
                },
            )),
            Overlay::Keymap(state) => Some(Hit::Surface(SurfaceHit::Row(state.sel as u16))),
            Overlay::Inbox(state) => Some(Hit::Surface(SurfaceHit::Row(state.sel as u16))),
            // The message editor is its own text-field node (`add_fields`);
            // the file list has the keyboard only when the editor does not.
            Overlay::Diff(state) => (!app.diff_editor_focused())
                .then_some(Hit::Surface(SurfaceHit::Row(state.selected as u16))),
            Overlay::Checks(state) => Some(Hit::Surface(SurfaceHit::Row(state.selected as u16))),
            Overlay::Bindings(_) => Some(Hit::Surface(SurfaceHit::Search)),
            Overlay::Calendar(state) => Some(Hit::Surface(SurfaceHit::Row(
                calendar_slot(app, state) as u16,
            ))),
            Overlay::PullRequest(_)
            | Overlay::Queues(_)
            | Overlay::Usage(_)
            | Overlay::Monitor(_) => None,
            Overlay::Pipeline(state) => Some(Hit::Surface(SurfaceHit::Row(state.selected as u16))),
            Overlay::Shares(state) => Some(Hit::Surface(SurfaceHit::Row(state.selected as u16))),
            Overlay::Search(state) => Some(Hit::Surface(SurfaceHit::Row(state.selected as u16))),
            Overlay::Launch(state) => Some(Hit::Surface(SurfaceHit::Row(state.selected as u16))),
            // The hex field and the name field are the text targets.
            Overlay::ThemeBuilder(state) => Some(Hit::Surface(match state.focus {
                crate::surfaces::theme_builder::Field::Hex => SurfaceHit::Search,
                crate::surfaces::theme_builder::Field::Name => {
                    SurfaceHit::Action(crate::app::theme_builder_ops::code::NAME)
                }
            })),
            Overlay::SetupWizard(state) => {
                Some(Hit::Surface(SurfaceHit::Action(state.focused_action())))
            }
            Overlay::Media(_) | Overlay::Replay(_) | Overlay::Gallery(_) => None,
        };
    } else if app.focus == Focus::Sidebar && app.menu.is_none() && app.pair.is_none() {
        focus.hit = app
            .selected
            .as_ref()
            .and_then(|selected| app.rows.iter().position(|row| &row.key == selected))
            .map(Hit::SidebarRow);
    }
    focus
}
