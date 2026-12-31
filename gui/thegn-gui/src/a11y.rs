//! Platform-neutral accessibility tree built from the same hit regions as
//! pointer input. Adapters consume [`Tree::diff`] and never need to infer
//! controls from pixels.
//!
//! The tree is what a screen-reader user navigates, so it follows the rules a
//! reader of the screen would: every control has a name that is the text it
//! shows (recorded by the painter beside the pixels, see
//! [`crate::ui::painter::Painter::name`]), roles say what a thing is (a tree,
//! a tab, a dialog), state is exposed (selected, expanded, checked,
//! disabled with its reason), siblings are in reading order, and while a modal
//! layer is open only it (and the notifications) is reachable.

use std::collections::BTreeMap;

use crate::app::pair::Choice;
use crate::hit::{Hit, PaneButton};
use crate::ui::hit_map::HitMap;
use crate::ui::id::ElementId;

mod from_app;
#[cfg(all(
    feature = "a11y",
    not(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))
))]
pub mod native;
#[cfg(target_arch = "wasm32")]
pub mod web;

/// A node's identity: stable across frames (derived from the painter's
/// [`ElementId`]), so a diff sees what really changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct NodeId(pub u64);

/// What a node is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// The application window (the root).
    Window,
    /// A labelled region.
    Group,
    /// The sidebar's hierarchy.
    Tree,
    /// Something that is pressed.
    Button,
    /// A row of a tree.
    TreeItem,
    /// The tab strip.
    TabList,
    /// One tab.
    Tab,
    /// Read-only text.
    Text,
    /// A text field with a popup list (the command palette's query).
    ComboBox,
    /// A list of options.
    ListBox,
    /// One option of a list.
    ListBoxOption,
    /// A context menu.
    Menu,
    /// A modal dialog or overlay.
    Dialog,
    /// One entry of a menu.
    MenuItem,
    /// An editable text field.
    TextField,
    /// A live status region.
    Status,
    /// A scrolling log (a terminal's output).
    Log,
    /// A draggable separator.
    Splitter,
    /// An on/off switch.
    Switch,
    /// A link.
    Link,
}

/// State a reader announces.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct States {
    /// Keyboard focus is here.
    pub focused: bool,
    /// Selected within its list or strip.
    pub selected: bool,
    /// The dialog's default button.
    pub default: bool,
    /// Expanded or collapsed (`None`: not expandable).
    pub expanded: Option<bool>,
    /// Present but cannot be used (see the description for why).
    pub disabled: bool,
    /// Changes are announced.
    pub live: bool,
    /// A switch's position.
    pub checked: Option<bool>,
    /// A modal layer: everything outside it is unreachable.
    pub modal: bool,
}

/// What an assistive technology asking to act on a node means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Press it: the pointer path, so confirmation semantics are kept.
    Activate(Hit),
    /// Move keyboard focus to it.
    Focus(Hit),
    /// Answer the pairing question.
    Pair(Choice),
}

/// One node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    /// Identity.
    pub id: NodeId,
    /// The container (`None`: the root).
    pub parent: Option<NodeId>,
    /// Position among siblings: reading order.
    pub order: u64,
    /// What it is.
    pub role: Role,
    /// What it is called.
    pub name: String,
    /// Extra spoken detail: a shortcut, why it is disabled, a dialog's text.
    pub description: Option<String>,
    /// Its content (a field's text, a terminal's screen).
    pub value: Option<String>,
    /// Its state.
    pub states: States,
    /// What acting on it does (`None`: nothing to press).
    pub action: Option<Action>,
    /// The painted region this node stands for, if any (a disabled control
    /// keeps its hit though it has no action).
    pub hit: Option<Hit>,
    /// Current daemon row identity for virtual sidebar controls. The hit map
    /// is retained until redraw, so its row index may already name another row.
    pub sidebar_key: Option<crate::model::RowKey>,
}

impl Node {
    fn new(id: NodeId, parent: Option<NodeId>, order: u64, role: Role, name: &str) -> Self {
        Self {
            id,
            parent,
            order,
            role,
            name: name.into(),
            description: None,
            value: None,
            states: States::default(),
            action: None,
            hit: None,
            sidebar_key: None,
        }
    }
}

/// The whole tree.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tree {
    nodes: BTreeMap<NodeId, Node>,
}

/// What changed between two trees.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TreeDiff {
    /// New or altered nodes.
    pub changed: Vec<Node>,
    /// Nodes that went away.
    pub removed: Vec<NodeId>,
    /// Nothing changed: adapters do no work.
    pub is_empty: bool,
}

impl NodeId {
    /// The node for a painter element.
    pub fn from_element(id: ElementId) -> Self {
        Self(id.raw())
    }
}

/// Text lines per container shown by [`Tree::dump`].
const DUMP_TEXT_LINES: usize = 8;

/// The zone number whose group a region of `zone` belongs to: scrims and
/// scrollbars share their box's group.
fn canon_zone(zone: u32) -> u32 {
    match zone {
        15 => 14,
        19 => 11,
        20 => 21,
        40 => 41,
        z => z,
    }
}

/// A zone's group: its container zone, role and name.
fn group_spec(zone: u32) -> (Option<u32>, Role, &'static str) {
    match zone {
        10 => (None, Role::Group, "Masthead"),
        11 => (None, Role::Group, "Sidebar"),
        12 => (Some(11), Role::Tree, "Projects, worktrees and sessions"),
        13 => (None, Role::TabList, "Tabs"),
        14 => (None, Role::Group, "Terminal panes"),
        16 => (None, Role::Group, "Details panel"),
        17 => (None, Role::Group, "Status bar"),
        18 => (None, Role::Group, "Resize handles"),
        21 => (None, Role::Dialog, "Command palette"),
        22 => (None, Role::Group, "Tooltip"),
        41 => (None, Role::Dialog, "Dialog"),
        42 => (None, Role::Menu, "Context menu"),
        60 => (None, Role::Dialog, "Overlay"),
        61 => (None, Role::Status, "Notifications"),
        62 => (None, Role::Group, "Touch keyboard"),
        _ => (None, Role::Group, "Application controls"),
    }
}

/// Where a zone's group sits among its siblings.
fn zone_order(zone: u32) -> u64 {
    u64::from(zone) << 40
}

/// The app's keyboard focus mapped onto its corresponding hit. `selected`
/// is separate because a selected tab/row need not own keyboard focus.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FocusTarget {
    /// Where typing goes.
    pub hit: Option<Hit>,
    /// What is chosen.
    pub selected: Option<Hit>,
}

/// Backgrounds, drag handles' frames and hit-test plumbing: regions that
/// exist so a click lands somewhere, not controls. They are left out of the
/// tree unless the painter gave them a name (a queue item is a `Panel` hit
/// with text, and must be readable).
pub fn is_backdrop(hit: Hit) -> bool {
    use crate::surfaces::SurfaceHit as S;
    matches!(
        hit,
        Hit::None
            | Hit::Masthead
            | Hit::SidebarHeader
            | Hit::SidebarEmpty
            | Hit::Panel
            | Hit::TabBar
            | Hit::PaneHeader(_)
            | Hit::Center
            | Hit::Status
            | Hit::PaletteOutside
            | Hit::DialogBox
            | Hit::MenuBox
            | Hit::Surface(S::Panel | S::Page)
    )
}

impl Tree {
    fn root_id() -> NodeId {
        NodeId::from_element(ElementId::new(0, "a11y-window"))
    }

    fn group_id(zone: u32) -> NodeId {
        NodeId::from_element(ElementId::new(0xA11, &zone))
    }

    /// Construct the tree from the current painted hit map. Call only after
    /// view damage; hit regions, `ElementId`s and the painter's names are
    /// registered while painting.
    pub fn from_hit_map(map: &HitMap, focus: FocusTarget) -> Self {
        let mut out = Self::default();
        out.insert(Node::new(Self::root_id(), None, 0, Role::Window, "thegn"));
        let mut position: BTreeMap<u32, u64> = BTreeMap::new();
        for (zone, region, _) in map.iter() {
            let spoken = map.spoken(zone, region.id);
            let painted = spoken
                .map(|s| &*s.name)
                .filter(|name| !name.trim().is_empty());
            if is_backdrop(region.hit) && painted.is_none() {
                continue;
            }
            let group = out.ensure_group(canon_zone(zone));
            let n = position.entry(zone).or_insert(0);
            *n += 1;
            let checked = spoken.and_then(|s| s.checked);
            let mut node = Node::new(
                NodeId::from_element(region.id),
                Some(group),
                zone_order(canon_zone(zone)) | (*n << 8),
                hit_role(region.hit, painted.is_some(), checked.is_some()),
                &hit_name(region.hit, painted),
            );
            node.states.focused = focus.hit == Some(region.hit);
            node.states.selected = focus.selected == Some(region.hit);
            node.states.disabled = !region.enabled;
            node.states.checked = checked;
            node.states.live = matches!(
                region.hit,
                Hit::Surface(crate::surfaces::SurfaceHit::Toast(_))
            );
            // A named backdrop is content (a queue item), not a control.
            let control = !is_backdrop(region.hit);
            if !control {
                node.role = Role::Text;
            }
            node.action = (region.enabled && control).then_some(Action::Activate(region.hit));
            node.hit = Some(region.hit);
            out.insert(node);
        }
        out.add_zone_text(map);
        out
    }

    /// The text of the read-only zones (the panel, the status bar) as lines
    /// of text after their controls: runs on one line are joined, and a run
    /// that is just a control's own label is not said twice.
    fn add_zone_text(&mut self, map: &HitMap) {
        for zone in crate::ui::zone::READ_ONLY_ZONES {
            let runs = map.zone_text(zone);
            if runs.is_empty() {
                continue;
            }
            let group = Self::group_id(canon_zone(zone));
            let own: std::collections::BTreeSet<String> = self
                .nodes
                .values()
                .filter(|n| n.parent == Some(group))
                .map(|n| n.name.clone())
                .collect();
            let mut sorted: Vec<_> = runs
                .iter()
                .filter(|run| !run.text.trim().is_empty() && !own.contains(run.text.as_str()))
                .collect();
            sorted.sort_by(|a, b| {
                (a.y, a.x)
                    .partial_cmp(&(b.y, b.x))
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            let mut lines: Vec<(f32, Vec<&str>)> = Vec::new();
            for run in sorted {
                match lines.last_mut() {
                    Some((y, parts)) if *y == run.y => parts.push(run.text.trim()),
                    _ => lines.push((run.y, vec![run.text.trim()])),
                }
            }
            if lines.is_empty() {
                continue;
            }
            let group = self.ensure_group(canon_zone(zone));
            for (k, (_, parts)) in lines.iter().enumerate() {
                let id = NodeId::from_element(ElementId::new(0xA1A, &(zone, k)));
                self.insert(Node::new(
                    id,
                    Some(group),
                    zone_order(canon_zone(zone)) | (1 << 39) | k as u64,
                    Role::Text,
                    &parts.join(" "),
                ));
            }
        }
    }

    /// The group node of `zone`, created (with its container) on first use.
    fn ensure_group(&mut self, zone: u32) -> NodeId {
        let id = Self::group_id(zone);
        if self.nodes.contains_key(&id) {
            return id;
        }
        let (container, role, name) = group_spec(zone);
        let parent = container.map_or_else(Self::root_id, |c| self.ensure_group(c));
        let order = if container.is_some() {
            u64::MAX / 2
        } else {
            zone_order(zone)
        };
        self.insert(Node::new(id, Some(parent), order, role, name));
        id
    }

    /// The node, if present.
    pub fn get(&self, id: NodeId) -> Option<&Node> {
        self.nodes.get(&id)
    }

    /// Every node, by identity (not reading order: see [`Self::children_of`]).
    pub fn nodes(&self) -> impl Iterator<Item = &Node> {
        self.nodes.values()
    }

    /// The root's identity.
    pub fn root(&self) -> NodeId {
        Self::root_id()
    }

    /// The children of `id`, in reading order.
    pub fn children_of(&self, id: NodeId) -> Vec<&Node> {
        let mut kids: Vec<&Node> = self
            .nodes
            .values()
            .filter(|node| node.parent == Some(id))
            .collect();
        kids.sort_by_key(|node| (node.order, node.id));
        kids
    }

    /// What differs from `previous`.
    pub fn diff(&self, previous: &Self) -> TreeDiff {
        let changed = self
            .nodes
            .iter()
            .filter_map(|(id, node)| (previous.nodes.get(id) != Some(node)).then_some(node.clone()))
            .collect::<Vec<_>>();
        let removed = previous
            .nodes
            .keys()
            .filter(|id| !self.nodes.contains_key(id))
            .copied()
            .collect::<Vec<_>>();
        let is_empty = changed.is_empty() && removed.is_empty();
        TreeDiff {
            changed,
            removed,
            is_empty,
        }
    }

    /// The tree as a screen reader walks it: one indented line per node, in
    /// reading order, without the (hash-derived) identities. This is what the
    /// accessibility goldens record.
    pub fn dump(&self) -> String {
        let mut out = String::new();
        self.dump_node(self.root(), 0, &mut out);
        out
    }

    fn dump_node(&self, id: NodeId, depth: usize, out: &mut String) {
        let Some(node) = self.get(id) else { return };
        let indent = "  ".repeat(depth);
        let mut states = Vec::new();
        let s = node.states;
        if s.focused {
            states.push("focused".to_string());
        }
        if s.selected {
            states.push("selected".to_string());
        }
        if s.default {
            states.push("default".to_string());
        }
        if let Some(expanded) = s.expanded {
            states.push(if expanded { "expanded" } else { "collapsed" }.to_string());
        }
        if let Some(checked) = s.checked {
            states.push(if checked { "checked" } else { "unchecked" }.to_string());
        }
        if s.disabled {
            states.push("disabled".to_string());
        }
        if s.live {
            states.push("live".to_string());
        }
        if s.modal {
            states.push("modal".to_string());
        }
        let role = format!("{:?}", node.role).to_ascii_lowercase();
        out.push_str(&format!("{indent}{role} {:?}", node.name));
        if !states.is_empty() {
            out.push_str(&format!(" [{}]", states.join(", ")));
        }
        if node.action.is_some() {
            out.push_str(" (actionable)");
        }
        if let Some(description) = &node.description {
            out.push_str(&format!(" -- {description:?}"));
        }
        match (&node.value, node.role) {
            (Some(value), Role::Log) => {
                let lines: Vec<_> = value.lines().collect();
                out.push_str(&format!(" ({} lines)\n", lines.len()));
                for line in lines.iter().filter(|l| !l.is_empty()).take(4) {
                    out.push_str(&format!("{indent}  | {line}\n"));
                }
            }
            (Some(value), _) => out.push_str(&format!(" = {value:?}\n")),
            (None, _) => out.push('\n'),
        }
        // A page of prose is not worth a golden line each: show its start.
        let mut text_shown = 0;
        let mut text_hidden = 0;
        for child in self.children_of(id) {
            if child.role == Role::Text && child.action.is_none() {
                if text_shown >= DUMP_TEXT_LINES {
                    text_hidden += 1;
                    continue;
                }
                text_shown += 1;
            }
            self.dump_node(child.id, depth + 1, out);
        }
        if text_hidden > 0 {
            out.push_str(&format!("{indent}  ... {text_hidden} more text lines\n"));
        }
    }

    /// Activate an exposed control through the app's ordinary pointer path.
    /// This preserves confirmation semantics and keeps adapters out of the
    /// application's action dispatch details.
    pub fn focus(&self, id: NodeId, app: &mut crate::app::App) -> Vec<crate::app::Effect> {
        match self.nodes.get(&id) {
            Some(node) if node.role == Role::TreeItem && node.sidebar_key.is_some() => {
                app.focus_sidebar_key(node.sidebar_key.as_ref().unwrap())
            }
            Some(node) => match node.action {
                Some(Action::Focus(Hit::SidebarRow(index)))
                | Some(Action::Activate(Hit::SidebarRow(index))) => app.focus_sidebar_row(index),
                Some(Action::Focus(Hit::Pane(_))) => app.update(crate::app::UiEvent::Action(
                    crate::actions::UiAction::FocusCenter,
                )),
                _ => Vec::new(),
            },
            None => Vec::new(),
        }
    }

    pub fn activate(&self, id: NodeId, app: &mut crate::app::App) -> Vec<crate::app::Effect> {
        let Some(node) = self.nodes.get(&id) else {
            return Vec::new();
        };
        if matches!(node.hit, Some(Hit::SidebarRow(_) | Hit::SidebarPlus(_))) {
            if !app.sidebar_a11y_actions_available() {
                return Vec::new();
            }
            let Some(key) = &node.sidebar_key else {
                // Sidebar controls must carry stable identity. An index from
                // a retained tree may refer to a different daemon row now.
                return Vec::new();
            };
            return match node.hit {
                Some(Hit::SidebarPlus(_)) => app.activate_sidebar_plus(key),
                _ => app.activate_sidebar_key(key),
            };
        }
        if node.role == Role::TreeItem
            && let Some(key) = &node.sidebar_key
        {
            return app.activate_sidebar_key(key);
        }
        if node.role == Role::Button
            && let Some(key) = &node.sidebar_key
        {
            return app.activate_sidebar_plus(key);
        }
        let target = match node.action {
            Some(Action::Focus(Hit::SidebarRow(index))) => {
                return app.focus_sidebar_row(index);
            }
            Some(Action::Focus(Hit::Pane(_))) => {
                return app.update(crate::app::UiEvent::Action(
                    crate::actions::UiAction::FocusCenter,
                ));
            }
            Some(Action::Activate(Hit::SidebarRow(index))) => {
                return app.activate_sidebar_row(index);
            }
            Some(Action::Activate(_)) => {
                let hit_map = app.hit_map();
                let map = hit_map.lock();
                map.iter()
                    .find(|(_, region, _)| NodeId::from_element(region.id) == id)
                    .filter(|(_, region, _)| region.enabled)
                    .map(|(_, _, rect)| (rect.x + rect.w / 2.0, rect.y + rect.h / 2.0))
            }
            Some(Action::Pair(choice)) => app.pair.as_ref().map(|prompt| {
                let g = prompt.geom(app.layout().window, app.scale);
                let r = match choice {
                    Choice::Pair => g.accept,
                    Choice::Cancel => g.cancel,
                };
                (r.x + r.w / 2.0, r.y + r.h / 2.0)
            }),
            _ => None,
        };
        let Some((x, y)) = target else {
            return Vec::new();
        };
        let mut effects = app.update(crate::app::UiEvent::PointerMoved { x, y });
        effects.extend(app.update(crate::app::UiEvent::Button {
            button: crate::app::PointerButton::Left,
            pressed: true,
        }));
        effects.extend(app.update(crate::app::UiEvent::Button {
            button: crate::app::PointerButton::Left,
            pressed: false,
        }));
        effects
    }

    fn insert(&mut self, node: Node) {
        self.nodes.insert(node.id, node);
    }

    /// Whether a modal layer is open (the background is not in the tree).
    pub fn has_modal(&self) -> bool {
        self.nodes.values().any(|node| node.states.modal)
    }

    /// Nodes no walk from the root reaches (a bug if any exist).
    pub fn orphans(&self) -> Vec<NodeId> {
        let mut seen = std::collections::BTreeSet::new();
        let mut stack = vec![self.root()];
        while let Some(id) = stack.pop() {
            if seen.insert(id) {
                stack.extend(self.children_of(id).into_iter().map(|c| c.id));
            }
        }
        self.nodes
            .keys()
            .filter(|id| !seen.contains(id))
            .copied()
            .collect()
    }

    /// Drop `id` and everything under it.
    fn remove_subtree(&mut self, id: NodeId) {
        let mut stack = vec![id];
        while let Some(next) = stack.pop() {
            stack.extend(
                self.nodes
                    .values()
                    .filter(|node| node.parent == Some(next))
                    .map(|node| node.id),
            );
            self.nodes.remove(&next);
        }
    }

    /// Drop groups that ended up with nothing in them.
    fn prune_empty_groups(&mut self) {
        loop {
            let empty: Vec<NodeId> = self
                .nodes
                .values()
                .filter(|node| {
                    node.role == Role::Group
                        && node.action.is_none()
                        && node.parent.is_some()
                        && node.value.is_none()
                        && !self.nodes.values().any(|c| c.parent == Some(node.id))
                })
                .map(|node| node.id)
                .collect();
            if empty.is_empty() {
                return;
            }
            for id in empty {
                self.nodes.remove(&id);
            }
        }
    }
}

/// The role of a painted region.
fn hit_role(hit: Hit, painted: bool, switch: bool) -> Role {
    use crate::surfaces::SurfaceHit as S;
    if switch {
        return Role::Switch;
    }
    match hit {
        Hit::SidebarRow(_) => Role::TreeItem,
        Hit::Tab(_) | Hit::Surface(S::Tab(_)) => Role::Tab,
        Hit::Pane(_) => Role::Group,
        Hit::PinPane(_) => Role::ListBoxOption,
        Hit::PaletteItem(_) | Hit::DialogItem(_) | Hit::Surface(S::Row(_)) => Role::ListBoxOption,
        Hit::MenuItem(_) => Role::MenuItem,
        Hit::DialogField(_) | Hit::Surface(S::Search) => Role::TextField,
        Hit::PaletteBox => Role::ComboBox,
        Hit::SidebarEdge | Hit::PanelEdge | Hit::Splitter(_) => Role::Splitter,
        Hit::Surface(S::Toast(_)) => Role::Status,
        Hit::Surface(S::Link(_)) => Role::Link,
        Hit::Surface(S::Panel) if painted => Role::Text,
        Hit::Surface(S::Page) => Role::Group,
        _ => Role::Button,
    }
}

/// The name a region is announced by: a fixed one where the visible text is
/// not what the control means (an icon, a glyph, a chord), else the painter's
/// recorded text, else a positional fallback.
fn hit_name(hit: Hit, painted: Option<&str>) -> String {
    static_name(hit)
        .or_else(|| painted.map(str::to_string))
        .unwrap_or_else(|| generic_name(hit))
}

fn static_name(hit: Hit) -> Option<String> {
    use crate::surfaces::SurfaceHit as S;
    Some(match hit {
        Hit::MastPalette => "Open command palette".into(),
        Hit::MastSidebar => "Toggle sidebar".into(),
        Hit::MastPanel => "Toggle details panel".into(),
        Hit::MastTerminal => "Show terminal zone".into(),
        Hit::MastTui => "Enter TUI mode".into(),
        Hit::SidebarPlus(_) => "New session".into(),
        Hit::SidebarEdge => "Resize sidebar".into(),
        Hit::PanelEdge => "Resize details panel".into(),
        Hit::Tab(i) => format!("Tab {}", i + 1),
        Hit::TabClose(_) => "Close tab".into(),
        Hit::NewTab => "New tab".into(),
        Hit::Pane(_) => "Terminal".into(),
        Hit::PaneMode(_) => "Pane interaction mode".into(),
        Hit::PaneButton(_, button) => pane_button_name(button).into(),
        Hit::Splitter(i) => format!("Resize pane divider {}", i + 1),
        Hit::PaletteBox => "Search commands".into(),
        Hit::SidebarFilterClear => "Clear sidebar filter".into(),
        Hit::Surface(S::Close) => "Close".into(),
        Hit::Surface(S::ToastClose(_)) => "Dismiss notification".into(),
        Hit::Surface(S::AppKeys) => "Application keys first: on, press to turn off".into(),
        Hit::Surface(S::TouchKey(key)) => touch_key_name(key).into(),
        _ => return None,
    })
}

fn generic_name(hit: Hit) -> String {
    use crate::surfaces::SurfaceHit as S;
    match hit {
        Hit::SidebarRow(i) => format!("Sidebar item {}", i + 1),
        Hit::PaletteItem(i) => format!("Command {}", i + 1),
        Hit::DialogField(i) => format!("Dialog field {}", i + 1),
        Hit::DialogItem(i) => format!("Dialog option {}", i + 1),
        Hit::DialogButton(i) => format!("Dialog button {}", i + 1),
        Hit::MenuItem(i) => format!("Menu item {}", i + 1),
        Hit::Surface(S::Row(i)) => format!("Row {}", i + 1),
        Hit::Surface(S::Tab(i)) => format!("Tab {}", i + 1),
        Hit::Surface(S::Control(i) | S::StepDown(i) | S::StepUp(i)) => {
            format!("Setting {}", i + 1)
        }
        Hit::Surface(S::Link(i)) => format!("Link {}", i + 1),
        Hit::Surface(S::Action(i)) => format!("Action {}", i + 1),
        Hit::Surface(S::Toast(i)) => format!("Notification {}", i + 1),
        Hit::Surface(S::Search) => "Search".into(),
        Hit::Surface(S::InboxBadge) => "Notifications".into(),
        Hit::Surface(S::Panel) => "Item".into(),
        _ => "Control".into(),
    }
}

fn pane_button_name(button: PaneButton) -> &'static str {
    match button {
        PaneButton::SplitRight => "Split pane right",
        PaneButton::SplitDown => "Split pane down",
        PaneButton::Close => "Close pane",
        PaneButton::Fit => "Fit terminal to pane",
        PaneButton::Overflow => "More pane actions",
    }
}

fn touch_key_name(key: crate::surfaces::TouchKey) -> &'static str {
    use crate::surfaces::TouchKey;
    match key {
        TouchKey::Escape => "Send Escape to terminal",
        TouchKey::Control => "Toggle Ctrl modifier",
        TouchKey::Tab => "Send Tab to terminal",
        TouchKey::Left => "Send Left arrow to terminal",
        TouchKey::Down => "Send Down arrow to terminal",
        TouchKey::Up => "Send Up arrow to terminal",
        TouchKey::Right => "Send Right arrow to terminal",
        TouchKey::Paste => "Paste clipboard into terminal",
        TouchKey::More => "Open command palette",
    }
}

/// Build the app focus target. Keeping this mapping here avoids platform
/// adapters guessing from pointer hover or active visual styling.
pub fn focus_target(
    focus: crate::app::Focus,
    focused_pane: Option<thegn_ui_core::PaneId>,
) -> FocusTarget {
    let hit = match focus {
        crate::app::Focus::Center => focused_pane.map(Hit::Pane),
        crate::app::Focus::Sidebar => Some(Hit::SidebarHeader),
        // The current item's hit is the app's to say (`from_app::focus_for`).
        crate::app::Focus::Panel => Some(Hit::Panel),
    };
    FocusTarget {
        hit,
        selected: None,
    }
}

/// Whether a key pressed on the web canvas may keep its browser default.
///
/// The canvas is told not to suppress defaults wholesale so that Tab and
/// Shift+Tab can move browser focus out of it into the accessibility mirror
/// (a keyboard-only user must not be trapped). Every other key is the
/// terminal's, and its browser meaning (Ctrl+R reload, Ctrl+L, Ctrl+F, F5,
/// Space/arrow scrolling, quick-find) must not fire. Tab with Ctrl, Alt or
/// Meta held is a browser-tab or window-manager chord, not traversal, and is
/// suppressed like the rest.
#[must_use]
pub fn browser_default_allowed(key: &str, ctrl: bool, alt: bool, meta: bool) -> bool {
    key == "Tab" && !ctrl && !alt && !meta
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::hit_map::{Region, Spoken, ZoneHits};
    use thegn_gfx::Rect;

    #[test]
    fn only_plain_and_shift_tab_keep_the_browser_default() {
        // Tab and Shift+Tab (key is "Tab" either way) traverse focus.
        assert!(browser_default_allowed("Tab", false, false, false));
        // Every key that would reload, navigate, search or scroll is ours.
        for key in [
            "r",
            "R",
            "l",
            "f",
            "p",
            "s",
            "w",
            "t",
            "F5",
            "F11",
            "/",
            "'",
            " ",
            "ArrowDown",
            "ArrowUp",
            "PageDown",
            "Backspace",
            "Enter",
            "Escape",
            "Dead",
        ] {
            for ctrl in [false, true] {
                assert!(
                    !browser_default_allowed(key, ctrl, false, false),
                    "{key:?} ctrl={ctrl} must be suppressed"
                );
            }
        }
        // Ctrl+R in particular, and Tab with a command modifier is not traversal.
        assert!(!browser_default_allowed("r", true, false, false));
        assert!(!browser_default_allowed("Tab", true, false, false));
        assert!(!browser_default_allowed("Tab", false, true, false));
        assert!(!browser_default_allowed("Tab", false, false, true));
    }

    fn region(id: &str, hit: Hit) -> Region {
        Region {
            id: ElementId::new(10, id),
            rect: Rect::new(0.0, 0.0, 10.0, 10.0),
            hit,
            enabled: true,
            focusable: true,
        }
    }

    #[test]
    fn keyboard_mode_status_remains_present_across_all_mode_transitions() {
        use crate::actions::{InputMode, UiAction};
        use crate::app::{App, UiEvent};

        let expected = [
            (InputMode::Normal, "Normal"),
            (InputMode::VimNormal, "Vim normal"),
            (InputMode::VimInsert, "Vim insert"),
            (InputMode::Emacs, "Emacs"),
        ];
        let mut app = App::new(crate::theme::Theme::default(), true);
        let map = HitMap::new();
        for (mode, label) in expected {
            app.update(UiEvent::Action(UiAction::SetInputMode(mode)));
            let tree = Tree::from_app(&app, &map);
            let status = tree
                .nodes()
                .find(|node| node.name == "Keyboard mode")
                .expect("keyboard mode is always announced");
            assert_eq!(status.role, Role::Status);
            assert!(status.states.live);
            assert_eq!(status.value.as_deref(), Some(label));
        }
    }

    fn map_of(zone: u32, regions: Vec<Region>, names: Vec<Spoken>) -> HitMap {
        let mut map = HitMap::new();
        map.set_zone(
            zone,
            ZoneHits {
                regions,
                names,
                ..ZoneHits::default()
            },
        );
        map
    }

    #[test]
    fn every_interactive_hit_region_has_a_name_role_and_action() {
        let hits = [
            Hit::MastPalette,
            Hit::SidebarRow(0),
            Hit::Tab(0),
            Hit::Pane(1),
            Hit::MenuItem(0),
            Hit::Surface(crate::surfaces::SurfaceHit::Close),
        ];
        let map = map_of(
            10,
            hits.iter()
                .enumerate()
                .map(|(i, h)| region(&i.to_string(), *h))
                .collect(),
            Vec::new(),
        );
        let tree = Tree::from_hit_map(&map, FocusTarget::default());
        let controls: Vec<_> = tree.nodes().filter(|n| n.action.is_some()).collect();
        assert_eq!(controls.len(), hits.len());
        assert!(controls.iter().all(|n| !n.name.trim().is_empty()));
        assert!(
            controls
                .iter()
                .all(|n| n.role != Role::Group || n.action == Some(Action::Activate(Hit::Pane(1)))),
            "only a terminal pane is a focusable container"
        );
    }

    #[test]
    fn the_painters_text_names_a_control_and_a_backdrop_is_left_out() {
        let map = map_of(
            16,
            vec![
                region(
                    "fetch",
                    Hit::Surface(crate::surfaces::SurfaceHit::Action(10)),
                ),
                region("bg", Hit::Panel),
            ],
            vec![Spoken {
                id: ElementId::new(10, "fetch"),
                name: "Fetch".into(),
                checked: None,
            }],
        );
        let tree = Tree::from_hit_map(&map, FocusTarget::default());
        assert!(
            tree.nodes()
                .any(|n| n.name == "Fetch" && n.role == Role::Button)
        );
        assert!(
            !tree
                .nodes()
                .any(|n| n.name == "Details panel" && n.action.is_some()),
            "a background hit is not a control"
        );
    }

    #[test]
    fn a_switch_carries_its_position_and_a_splitter_its_role() {
        let map = map_of(
            12,
            vec![
                region("t", Hit::Surface(crate::surfaces::SurfaceHit::Control(0))),
                region("s", Hit::SidebarEdge),
            ],
            vec![Spoken {
                id: ElementId::new(10, "t"),
                name: "Reduced motion".into(),
                checked: Some(true),
            }],
        );
        let tree = Tree::from_hit_map(&map, FocusTarget::default());
        let switch = tree.nodes().find(|n| n.name == "Reduced motion").unwrap();
        assert_eq!(switch.role, Role::Switch);
        assert_eq!(switch.states.checked, Some(true));
        assert!(tree.nodes().any(|n| n.role == Role::Splitter));
    }

    #[test]
    fn siblings_read_in_paint_order_not_id_order() {
        let regions: Vec<_> = ["zeta", "alpha", "mid"]
            .iter()
            .map(|n| region(n, Hit::MastSidebar))
            .collect();
        let ids: Vec<_> = regions.iter().map(|r| NodeId::from_element(r.id)).collect();
        let tree = Tree::from_hit_map(&map_of(10, regions, Vec::new()), FocusTarget::default());
        let group = Tree::group_id(10);
        let kids: Vec<_> = tree.children_of(group).iter().map(|n| n.id).collect();
        assert_eq!(kids, ids);
    }

    #[test]
    fn focus_and_selection_are_reflected_and_stable_ids_diff_quietly() {
        let map = map_of(13, vec![region("tab", Hit::Tab(0))], Vec::new());
        let focus = FocusTarget {
            hit: Some(Hit::Tab(0)),
            selected: Some(Hit::Tab(0)),
        };
        let first = Tree::from_hit_map(&map, focus);
        let node = first
            .nodes()
            .find(|n| n.action == Some(Action::Activate(Hit::Tab(0))))
            .unwrap();
        assert!(node.states.focused && node.states.selected);
        let second = Tree::from_hit_map(&map, focus);
        assert!(second.diff(&first).is_empty);
    }

    #[test]
    fn empty_groups_are_pruned_and_zones_share_one_group() {
        let mut tree = Tree::default();
        tree.insert(Node::new(Tree::root_id(), None, 0, Role::Window, "thegn"));
        let empty = tree.ensure_group(22);
        let kept = tree.ensure_group(canon_zone(19));
        tree.insert(Node::new(NodeId(5), Some(kept), 1, Role::Button, "Close"));
        tree.prune_empty_groups();
        assert!(tree.get(empty).is_none());
        assert!(tree.get(kept).is_some());
        assert_eq!(canon_zone(19), canon_zone(11));
        assert_eq!(canon_zone(20), canon_zone(21));
    }

    #[test]
    fn dump_is_an_indented_reading_order_walk() {
        let map = map_of(
            13,
            vec![region("a", Hit::NewTab), region("b", Hit::MastSidebar)],
            Vec::new(),
        );
        let dump = Tree::from_hit_map(&map, FocusTarget::default()).dump();
        assert!(dump.starts_with("window \"thegn\"\n  tablist \"Tabs\"\n    button \"New tab\""));
    }

    #[test]
    fn unavailable_panel_field_is_projected_into_the_presented_frame_receipt() {
        use crate::ui::painter::TextRun;

        let mut map = HitMap::new();
        map.set_zone(
            16,
            ZoneHits {
                text: [("CI", 10.0), ("not configured", 20.0)]
                    .into_iter()
                    .map(|(text, y)| TextRun {
                        text: text.to_string(),
                        x: 0.0,
                        y,
                        color: thegn_gfx::Rgba::TRANSPARENT,
                        fit: None,
                        w: 1.0,
                        band_h: 1.0,
                        line_h: 1.0,
                    })
                    .collect(),
                ..ZoneHits::default()
            },
        );

        let dump = Tree::from_hit_map(&map, FocusTarget::default()).dump();
        assert!(dump.contains("group \"Details panel\""));
        assert!(dump.contains("text \"CI\""));
        assert!(dump.contains("text \"not configured\""));
    }

    #[test]
    fn named_zones_cover_the_current_view_modules() {
        use std::collections::BTreeSet;
        let zones = [
            10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 40, 41, 42, 60, 61, 62,
        ];
        let names: BTreeSet<_> = zones.iter().map(|z| group_spec(canon_zone(*z)).2).collect();
        for name in [
            "Masthead",
            "Sidebar",
            "Tabs",
            "Terminal panes",
            "Details panel",
            "Status bar",
            "Resize handles",
            "Command palette",
            "Tooltip",
            "Dialog",
            "Context menu",
            "Overlay",
            "Notifications",
            "Touch keyboard",
        ] {
            assert!(names.contains(name), "missing accessibility zone {name}");
        }
    }
}
