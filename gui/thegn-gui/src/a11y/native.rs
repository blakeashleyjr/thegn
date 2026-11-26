//! Native AccessKit conversion: the neutral [`Tree`] becomes an
//! [`accesskit::TreeUpdate`] for `accesskit_winit` (AT-SPI on Linux, UIA on
//! Windows, NSAccessibility on macOS).
//!
//! Nothing here runs unless an assistive technology has asked for the tree
//! ([`NativeA11y::activate`]), and nothing here arms a timer: updates are
//! pushed from frames that were drawn anyway, and only when the neutral
//! model's [`Tree::diff`] is non-empty.

use accesskit::{
    Action as AccessAction, Live, Node as AccessNode, NodeId as AccessNodeId, Role as AccessRole,
    Toggled, TreeId, TreeInfo, TreeUpdate,
};

use super::{Action, NodeId, Role, Tree};
use crate::hit::Hit;
use crate::ui::id::ElementId;

/// Zone tag for the per-line children of a terminal log.
const LINE_ZONE: u32 = 0xA16;
/// UIA marker consumed by the Windows package launch fixture to distinguish
/// the AccessKit tree from native non-client window controls.
pub const WINDOWS_UIA_APP_MARKER: &str = "thegn application";

/// The adapter plus the model it last published.
pub struct NativeA11y {
    adapter: accesskit_winit::Adapter,
    /// An assistive technology has asked for the tree and not left.
    active: bool,
    /// The last tree handed to the adapter, for [`Tree::diff`].
    published: Tree,
}

impl NativeA11y {
    /// Wrap an adapter created for a window that is not yet visible.
    pub fn new(adapter: accesskit_winit::Adapter) -> Self {
        Self {
            adapter,
            active: false,
            published: Tree::default(),
        }
    }

    /// Whether anyone is listening. Building the neutral tree is skipped
    /// while this is false, so a machine with no screen reader pays nothing.
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// A technology connected: the next [`Self::publish`] sends everything.
    pub fn activate(&mut self) {
        self.active = true;
        self.published = Tree::default();
    }

    /// The technology went away.
    pub fn deactivate(&mut self) {
        self.active = false;
        self.published = Tree::default();
    }

    /// Let the adapter see a window event (before the app handles it).
    pub fn process_event(
        &mut self,
        window: &winit::window::Window,
        event: &winit::event::WindowEvent,
    ) {
        self.adapter.process_event(window, event);
    }

    /// Send `next` when it differs from what was last sent. Returns whether
    /// an update went out.
    pub fn publish(&mut self, next: Tree) -> bool {
        if !self.active || next.diff(&self.published).is_empty {
            return false;
        }
        self.adapter.update_if_active(|| tree_update(&next));
        self.published = next;
        true
    }
}

/// The whole tree as one update. AccessKit diffs it against its own copy and
/// raises events only for what changed, so a full list is correct for any
/// non-empty model diff (a parent's child list changes when a child comes or
/// goes, which a per-node diff does not carry).
pub fn tree_update(tree: &Tree) -> TreeUpdate {
    let root = tree.root();
    let mut nodes = Vec::with_capacity(tree.nodes().count());
    // Build the ordered adjacency list once. Calling `children_of` for each
    // node scans the entire tree, making publication quadratic in row count.
    let mut children: std::collections::BTreeMap<NodeId, Vec<&super::Node>> =
        std::collections::BTreeMap::new();
    for node in tree.nodes() {
        if let Some(parent) = node.parent {
            children.entry(parent).or_default().push(node);
        }
    }
    for siblings in children.values_mut() {
        siblings.sort_by_key(|node| (node.order, node.id));
    }
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        let Some(node) = tree.get(id) else { continue };
        let mut access = AccessNode::new(role(node));
        let pane_id = match node.hit {
            Some(Hit::Pane(pane_id)) => Some(pane_id),
            _ => None,
        };
        let label = match pane_id {
            Some(pane_id) => format!(
                "Terminal pane {pane_id}: {}",
                node.name.strip_prefix("Terminal: ").unwrap_or(&node.name)
            ),
            _ => node.name.clone(),
        };
        access.set_label(label);
        if id == root {
            access.set_description(WINDOWS_UIA_APP_MARKER.to_owned());
        }
        if let Some(description) = &node.description {
            access.set_description(description.clone());
        }
        if node.role == Role::Log
            && let Some(parent) = node.parent.and_then(|parent| tree.get(parent))
            && let Some(Hit::Pane(pane_id)) = parent.hit
        {
            access.set_label(format!("Terminal pane {pane_id} output"));
        }
        if node.role != Role::Log
            && let Some(value) = &node.value
        {
            access.set_value(value.clone());
        }
        if let Some(expanded) = node.states.expanded {
            access.set_expanded(expanded);
        }
        if let Some(checked) = node.states.checked {
            access.set_toggled(Toggled::from(checked));
        }
        if node.states.selected {
            access.set_selected(true);
        }
        if node.states.disabled {
            access.set_disabled();
        }
        if node.states.live {
            access.set_live(Live::Polite);
        }
        if node.states.modal {
            access.set_modal();
        }
        if node.action.is_some() {
            access.add_action(AccessAction::Click);
            access.add_action(AccessAction::Focus);
        }
        let mut kids: Vec<AccessNodeId> = Vec::new();
        for child in children.get(&id).into_iter().flatten() {
            kids.push(access_id(child.id));
            stack.push(child.id);
        }
        if node.role == Role::Log
            && let Some(value) = &node.value
        {
            // One label per line: that is the unit a screen reader reads.
            for (i, line) in value.lines().enumerate().filter(|(_, l)| !l.is_empty()) {
                let line_id = NodeId::from_element(ElementId::new(LINE_ZONE, &(id.0, i)));
                let mut label = AccessNode::new(AccessRole::Label);
                label.set_value(line.to_string());
                nodes.push((access_id(line_id), label));
                kids.push(access_id(line_id));
            }
        }
        access.set_children(kids);
        nodes.push((access_id(id), access));
    }
    let focus = tree
        .nodes()
        .find(|node| node.states.focused && node.role == Role::TextField)
        .or_else(|| {
            tree.nodes()
                .find(|node| node.states.focused && node.role == Role::Log)
        })
        .or_else(|| tree.nodes().find(|node| node.states.focused))
        .map_or(root, |node| node.id);
    let mut info = TreeInfo::new(access_id(root));
    info.toolkit_name = Some("thegn-gui".into());
    info.toolkit_version = Some(env!("CARGO_PKG_VERSION").into());
    TreeUpdate {
        nodes,
        tree: Some(info),
        tree_id: TreeId::ROOT,
        focus: access_id(focus),
    }
}

fn access_id(id: NodeId) -> AccessNodeId {
    AccessNodeId(id.0)
}

fn role(node: &super::Node) -> AccessRole {
    match node.role {
        Role::Window => AccessRole::Window,
        Role::Group => AccessRole::Group,
        Role::Tree => AccessRole::Tree,
        Role::Button if node.states.default => AccessRole::DefaultButton,
        Role::Button => AccessRole::Button,
        Role::TreeItem => AccessRole::TreeItem,
        Role::TabList => AccessRole::TabList,
        Role::Tab => AccessRole::Tab,
        Role::Text => AccessRole::Label,
        Role::ComboBox => AccessRole::ComboBox,
        Role::ListBox => AccessRole::ListBox,
        Role::ListBoxOption => AccessRole::ListBoxOption,
        Role::Menu => AccessRole::Menu,
        Role::Dialog => AccessRole::Dialog,
        Role::MenuItem => AccessRole::MenuItem,
        Role::TextField => AccessRole::TextInput,
        Role::Status => AccessRole::Status,
        Role::Log => AccessRole::Log,
        Role::Splitter => AccessRole::Splitter,
        Role::Switch => AccessRole::Switch,
        Role::Link => AccessRole::Link,
    }
}

/// What an `accesskit` request means to the app: the node's own action, if
/// it has one and the request is one we honour.
pub fn action_for_request(
    tree: &Tree,
    request: &accesskit::ActionRequest,
) -> Option<(NodeId, AccessAction)> {
    let id = NodeId(request.target_node.0);
    let node = tree.get(id)?;
    match (request.action, node.action?) {
        (AccessAction::Click, _) => Some((id, AccessAction::Click)),
        (
            AccessAction::Focus,
            Action::Focus(_) | Action::Activate(crate::hit::Hit::SidebarRow(_)),
        ) => Some((id, AccessAction::Focus)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hit::Hit;
    use crate::ui::hit_map::{HitMap, Region, ZoneHits};
    use crate::{a11y::FocusTarget, ui::id::ElementId};
    use thegn_gfx::Rect;

    fn tree_with(hits: &[Hit]) -> Tree {
        let mut map = HitMap::new();
        map.set_zone(
            13,
            ZoneHits {
                regions: hits
                    .iter()
                    .enumerate()
                    .map(|(i, hit)| Region {
                        id: ElementId::new(13, &i),
                        rect: Rect::new(0.0, 0.0, 10.0, 10.0),
                        hit: *hit,
                        enabled: true,
                        focusable: true,
                    })
                    .collect(),
                ..ZoneHits::default()
            },
        );
        Tree::from_hit_map(
            &map,
            FocusTarget {
                hit: hits.first().copied(),
                selected: None,
            },
        )
    }

    #[test]
    fn every_neutral_node_is_reachable_from_one_root_with_a_name() {
        let tree = tree_with(&[Hit::Tab(0), Hit::NewTab, Hit::MastPalette]);
        let update = tree_update(&tree);
        let root = update
            .tree
            .as_ref()
            .expect("a full tree names its root")
            .root;
        let ids: std::collections::BTreeSet<_> = update.nodes.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids.len(), update.nodes.len(), "no node listed twice");
        assert!(ids.contains(&root));
        let app_root = update.nodes.iter().find(|(id, _)| *id == root).unwrap();
        assert_eq!(app_root.1.description(), Some(WINDOWS_UIA_APP_MARKER));
        for (_, node) in &update.nodes {
            for child in node.children() {
                assert!(ids.contains(child), "a child is part of the update");
            }
        }
        assert!(
            update
                .nodes
                .iter()
                .any(|(_, n)| n.label() == Some("New tab")),
            "controls keep their names"
        );
        assert!(ids.contains(&update.focus), "focus names a listed node");
    }

    #[test]
    fn a_terminal_log_becomes_one_label_per_nonblank_line() {
        let mut tree = tree_with(&[Hit::Tab(0)]);
        let parent = tree
            .nodes()
            .find(|n| n.action.is_some())
            .map(|n| n.id)
            .unwrap();
        let mut log = super::super::Node::new(
            NodeId(7),
            Some(parent),
            1,
            Role::Log,
            "shell terminal output",
        );
        log.value = Some("$ ls\n\nfile.txt\n".into());
        tree.insert(log);
        let update = tree_update(&tree);
        let log = update
            .nodes
            .iter()
            .find(|(id, _)| id.0 == 7)
            .map(|(_, n)| n)
            .unwrap();
        assert_eq!(log.role(), AccessRole::Log);
        assert_eq!(log.children().len(), 2, "the blank line is skipped");
    }

    #[test]
    fn visible_panes_keep_distinct_names_output_mode_and_focused_log() {
        let mut tree = tree_with(&[Hit::Tab(0)]);
        let panes_group = tree.ensure_group(14);
        for (pane_id, title, description, log_id, focused) in [
            (
                21,
                "build-7f3a",
                "Observer terminal: output is readable; keyboard input is not sent to this program.",
                201,
                false,
            ),
            (
                22,
                "shell-0000",
                "Interactive terminal: keyboard input is sent to this program.",
                202,
                true,
            ),
        ] {
            let mut pane = super::super::Node::new(
                NodeId(100 + pane_id as u64),
                Some(panes_group),
                pane_id as u64,
                Role::Group,
                &format!("Terminal: {title}"),
            );
            pane.hit = Some(Hit::Pane(pane_id));
            pane.action = Some(Action::Activate(Hit::Pane(pane_id)));
            pane.description = Some(description.into());
            tree.insert(pane);

            let mut log = super::super::Node::new(
                NodeId(log_id),
                Some(NodeId(100 + pane_id as u64)),
                1,
                Role::Log,
                &format!("{title} output"),
            );
            log.value = Some(format!("output from {title}"));
            log.states.focused = focused;
            tree.insert(log);
        }

        let update = tree_update(&tree);
        let pane = |id| {
            update
                .nodes
                .iter()
                .find(|(node_id, _)| node_id.0 == id)
                .map(|(_, node)| node)
                .unwrap()
        };
        assert_eq!(pane(121).label(), Some("Terminal pane 21: build-7f3a"));
        assert_eq!(
            pane(121).description(),
            Some(
                "Observer terminal: output is readable; keyboard input is not sent to this program."
            )
        );
        assert_eq!(pane(122).label(), Some("Terminal pane 22: shell-0000"));
        assert_eq!(
            pane(122).description(),
            Some("Interactive terminal: keyboard input is sent to this program.")
        );
        assert_eq!(pane(201).label(), Some("Terminal pane 21 output"));
        let observer_lines = pane(201).children();
        assert_eq!(observer_lines.len(), 1);
        assert_eq!(
            pane(observer_lines[0].0).value(),
            Some("output from build-7f3a")
        );
        assert_eq!(pane(202).label(), Some("Terminal pane 22 output"));
        assert_eq!(update.focus, AccessNodeId(202));
    }

    #[test]
    fn only_a_node_s_own_action_is_honoured() {
        let tree = tree_with(&[Hit::Tab(0)]);
        let id = tree
            .nodes()
            .find(|n| n.action == Some(Action::Activate(Hit::Tab(0))))
            .map(|n| n.id)
            .unwrap();
        let click = accesskit::ActionRequest {
            action: AccessAction::Click,
            target_tree: TreeId::ROOT,
            target_node: AccessNodeId(id.0),
            data: None,
        };
        assert_eq!(
            action_for_request(&tree, &click),
            Some((id, AccessAction::Click))
        );
        let focus = accesskit::ActionRequest {
            action: AccessAction::Focus,
            ..click.clone()
        };
        assert_eq!(
            action_for_request(&tree, &focus),
            None,
            "moving a screen reader's cursor onto a tab does not switch to it"
        );
        let gone = accesskit::ActionRequest {
            target_node: AccessNodeId(1),
            ..click
        };
        assert_eq!(action_for_request(&tree, &gone), None);
    }

    #[test]
    fn virtual_sidebar_rows_support_focus_and_activation_independently() {
        let mut tree = tree_with(&[Hit::Tab(0)]);
        let root = tree.root();
        let id = NodeId(0x1234);
        let mut row = super::super::Node::new(id, Some(root), 5, Role::TreeItem, "Worktree tail");
        row.action = Some(Action::Activate(Hit::SidebarRow(99)));
        tree.insert(row);
        let focus = accesskit::ActionRequest {
            action: AccessAction::Focus,
            target_tree: TreeId::ROOT,
            target_node: AccessNodeId(id.0),
            data: None,
        };
        let click = accesskit::ActionRequest {
            action: AccessAction::Click,
            ..focus.clone()
        };
        assert_eq!(
            action_for_request(&tree, &focus),
            Some((id, AccessAction::Focus))
        );
        assert_eq!(
            action_for_request(&tree, &click),
            Some((id, AccessAction::Click))
        );
    }
}
