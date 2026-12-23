//! Versioned, renderer-independent app widgets. No terminal escape sequences.
#![warn(missing_docs)]

use crate::plugin_api::Span;
use serde::{Deserialize, Serialize};

mod events;
pub use events::*;

#[cfg(test)]
mod validation_tests;

/// A complete app view sent by a plugin: one widget tree plus a status line.
///
/// `revision` is a plugin-chosen counter for this view. `state_scope` names the
/// state the view belongs to; it is capped at 256 bytes and must not contain
/// control characters. Call `validate` before rendering a view from a plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AppView {
    /// Plugin-defined namespace for state attached to this view; at most 256 bytes.
    #[serde(default)]
    pub state_scope: String,
    /// Plugin-chosen view revision, used to identify the displayed snapshot.
    pub revision: u64,
    /// Root of the rendered widget tree.
    pub root: Widget,
    /// Optional status-line text displayed with the view.
    #[serde(default)]
    pub status: String,
}

/// One row of a `Widget::List`. `depth` is the indentation level (0 for top level).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Item {
    /// Stable item identity within the widget.
    pub id: String,
    /// Text displayed for the item.
    pub label: String,
    /// Indentation level, with zero at the top level.
    #[serde(default)]
    pub depth: u16,
}

/// One input of a `Widget::Form`. `value` holds the current content; `error` and
/// `helper` are display text. `choices` lists the options offered to the user.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Field {
    /// Controls the input widget used to edit this field.
    #[serde(default)]
    pub kind: FieldKind,
    /// Whether the form requires a value for this field.
    #[serde(default)]
    pub required: bool,
    /// Whether the field's current value can be edited.
    #[serde(default)]
    pub read_only: bool,
    /// Whether the field is currently unavailable for editing.
    #[serde(default)]
    pub disabled: bool,
    /// Supporting text displayed with the field.
    #[serde(default)]
    pub helper: String,
    /// Validation message displayed with the field.
    #[serde(default)]
    pub error: String,
    /// Stable field identity used in form submissions.
    pub id: String,
    /// User-facing field label.
    pub label: String,
    /// Current field contents.
    #[serde(default)]
    pub value: String,
    /// Whether a text field accepts multiple lines.
    #[serde(default)]
    pub multiline: bool,
    /// Choices offered when `kind` is `Choice`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<ChoiceOption>,
}

/// A command offered to the user, identified by `id`. `binding` gives the routing
/// target and optional precondition for the event it produces. `disabled_reason`
/// explains why `disabled` is set.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Action {
    /// Routing target and optional precondition for the resulting event.
    #[serde(default)]
    pub binding: InteractionBinding,
    /// Whether the action is unavailable for selection.
    #[serde(default)]
    pub disabled: bool,
    /// Displayed explanation when the action is disabled.
    #[serde(default)]
    pub disabled_reason: String,
    /// Stable action identity within the widget.
    pub id: String,
    /// User-facing action label.
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
/// One node of an app view's widget tree, tagged by `kind` on the wire.
///
/// Every variant carries an `id` that must be unique within the view; see
/// `AppView::validate`. `Split` and `WeightedSplit` hold child widgets; use
/// `child_widgets` to walk both kinds.
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Widget {
    /// A split of child widgets without explicit per-child size constraints.
    Split {
        /// Stable widget identity within the view.
        id: String,
        /// Child widgets, in display order.
        children: Vec<Widget>,
        /// Whether the children are arranged vertically rather than horizontally.
        #[serde(default)]
        vertical: bool,
    },
    /// A list of labeled items.
    List {
        /// Stable widget identity within the view.
        id: String,
        /// Optional title displayed above the list.
        title: String,
        /// List entries in display order.
        items: Vec<Item>,
    },
    /// Read-only text content.
    Text {
        /// Stable widget identity within the view.
        id: String,
        /// Optional title displayed above the text.
        title: String,
        /// Text displayed by the widget.
        text: String,
    },
    /// A form that submits values through its configured binding.
    Form {
        /// Stable widget identity within the view.
        id: String,
        /// Optional identity for distinguishing repeated form instances.
        #[serde(default)]
        instance: String,
        /// Routing target and optional precondition for form events.
        #[serde(default)]
        binding: InteractionBinding,
        /// Form title.
        title: String,
        /// Form inputs in display order.
        fields: Vec<Field>,
        /// Label for the form's submit action.
        submit: String,
    },
    /// A group of actions offered by the widget.
    Actions {
        /// Stable widget identity within the view.
        id: String,
        /// Available actions in display order.
        actions: Vec<Action>,
    },
    /// A confirmation prompt that emits an activation event when accepted.
    Confirm {
        /// Stable widget identity within the view.
        id: String,
        /// Routing target and optional precondition for confirmation events.
        #[serde(default)]
        binding: InteractionBinding,
        /// Confirmation message.
        message: String,
        /// Label for the accept action.
        accept: String,
    },
    /// A split whose children specify relative weights and minimum sizes.
    WeightedSplit {
        /// Stable widget identity within the view.
        id: String,
        /// Child widgets with layout constraints, in display order.
        children: Vec<SplitChild>,
        /// Whether the children are arranged vertically rather than horizontally.
        #[serde(default)]
        vertical: bool,
    },
    /// Tabular data with optional selection and row actions.
    Table {
        /// Stable widget identity within the view.
        id: String,
        /// Optional title displayed above the table.
        title: String,
        /// Columns in the order used by each row's `cells`.
        columns: Vec<TableColumn>,
        /// Table rows in display order.
        rows: Vec<TableRow>,
        /// Whether the user may select multiple rows.
        #[serde(default)]
        multiple: bool,
        /// Actions available for the table.
        #[serde(default)]
        actions: Vec<Action>,
    },
    /// Hierarchical items with optional selection and node actions.
    Tree {
        /// Stable widget identity within the view.
        id: String,
        /// Optional title displayed above the tree.
        title: String,
        /// Tree nodes; each node names its parent by identity.
        items: Vec<TreeItem>,
        /// Whether the user may select multiple nodes.
        #[serde(default)]
        multiple: bool,
        /// Actions available for the tree.
        #[serde(default)]
        actions: Vec<Action>,
    },
    /// Progress information with an optional cancellation action.
    Progress {
        /// Stable widget identity within the view.
        id: String,
        /// Text describing the operation.
        label: String,
        /// Completed work, if known.
        current: Option<u64>,
        /// Total work, if known.
        total: Option<u64>,
        /// Optional cancellation action.
        cancel: Option<Action>,
    },
    /// A status message with a semantic state and optional actions.
    Presentation {
        /// Stable widget identity within the view.
        id: String,
        /// Optional title displayed above the message.
        title: String,
        /// Message text.
        message: String,
        /// Semantic state associated with the message.
        state: PresentationState,
        /// Actions available with the message.
        #[serde(default)]
        actions: Vec<Action>,
    },
    /// A fixed-size grid of positioned cells.
    Grid {
        /// Stable widget identity within the view.
        id: String,
        /// Grid width in cells.
        width: u16,
        /// Grid height in cells.
        height: u16,
        /// Cells placed in the grid.
        cells: Vec<GridCell>,
        /// Optional cursor position as `(x, y)`.
        cursor: Option<(u16, u16)>,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
/// The input type of a form `Field`. `Text` is the default.
#[serde(rename_all = "snake_case")]
pub enum FieldKind {
    /// Single-line text input; also the default for omitted wire values.
    #[default]
    Text,
    /// Selection from the field's choice options.
    Choice,
    /// Boolean toggle.
    Toggle,
    /// Integer input.
    Integer,
    /// Date input.
    Date,
    /// Date and time input.
    DateTime,
}

/// One option of a choice field. `value` is the raw form value; `id` is the routing identity.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ChoiceOption {
    /// Stable choice identity used for routing.
    pub id: String,
    /// User-facing choice label.
    pub label: String,
    /// Raw form value; routing identity remains separate from stored content.
    #[serde(default)]
    pub value: String,
    /// The choice is shown but cannot be selected.
    #[serde(default)]
    pub disabled: bool,
}

/// A child of a `Widget::WeightedSplit`. `weight` sets its share of the space
/// and `min_size` its minimum size.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SplitChild {
    /// Child widget.
    pub widget: Box<Widget>,
    /// Relative share of available space; interpretation is renderer-defined.
    pub weight: u16,
    /// Minimum size requested for the child.
    pub min_size: u16,
}

/// A column of a `Widget::Table`. `sortable` marks whether the user may sort by it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TableColumn {
    /// Stable column identity, used by sort events.
    pub id: String,
    /// User-facing column label.
    pub label: String,
    /// Optional requested column width.
    pub width: Option<u16>,
    /// The user can sort the table by this column.
    #[serde(default)]
    pub sortable: bool,
}

/// A row of a `Widget::Table`. `cells` holds the cell text in column order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TableRow {
    /// Stable row identity used in selection and interaction events.
    pub id: String,
    /// Cell text in the same order as the table's columns.
    pub cells: Vec<String>,
    /// Routing target and optional precondition for row activation.
    #[serde(default)]
    pub binding: InteractionBinding,
    /// Whether the row is unavailable for selection or activation.
    #[serde(default)]
    pub disabled: bool,
}

/// A node of a `Widget::Tree`. `parent` is the id of the parent node, or `None` at the top level.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TreeItem {
    /// Stable node identity used in selection and interaction events.
    pub id: String,
    /// User-facing node label.
    pub label: String,
    /// Parent node identity, or `None` for a root node.
    pub parent: Option<String>,
    /// Routing target and optional precondition for node activation.
    #[serde(default)]
    pub binding: InteractionBinding,
    /// Whether the node is unavailable for selection or activation.
    #[serde(default)]
    pub disabled: bool,
    /// Whether this node's children are initially shown.
    #[serde(default)]
    pub expanded: bool,
}

/// The state reported by a `Widget::Presentation`: loading, empty, offline, stale, error or ready.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PresentationState {
    /// The operation is in progress.
    Loading,
    /// The operation completed with no content.
    Empty,
    /// The source is unavailable.
    Offline,
    /// The content may be out of date.
    Stale,
    /// The operation failed.
    Error,
    /// The content is available and current.
    Ready,
}

/// A cell of a `Widget::Grid` at position `x`, `y` with the given `span`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GridCell {
    /// Horizontal grid coordinate.
    pub x: u16,
    /// Vertical grid coordinate.
    pub y: u16,
    /// Display style for this cell.
    pub span: Span,
}

impl Widget {
    /// Returns the id of this widget. Ids must be unique within one view.
    pub fn id(&self) -> &str {
        match self {
            Self::Split { id, .. }
            | Self::List { id, .. }
            | Self::Text { id, .. }
            | Self::Form { id, .. }
            | Self::Actions { id, .. }
            | Self::Confirm { id, .. }
            | Self::Grid { id, .. }
            | Self::WeightedSplit { id, .. }
            | Self::Table { id, .. }
            | Self::Tree { id, .. }
            | Self::Progress { id, .. }
            | Self::Presentation { id, .. } => id,
        }
    }
    /// Iterates over the direct children of a `Split` or `WeightedSplit`, in order.
    /// Children are borrowed, not copied, so the tree keeps ownership.
    /// Other variants yield nothing.
    pub fn child_widgets(&self) -> impl Iterator<Item = &Widget> {
        let weighted = match self {
            Self::WeightedSplit { children, .. } => children.as_slice(),
            _ => &[],
        };
        self.children()
            .iter()
            .chain(weighted.iter().map(|c| c.widget.as_ref()))
    }
    /// Returns the children of a `Split` only. A `WeightedSplit` is not included here;
    /// use `child_widgets` to walk both kinds. Other variants return an empty slice.
    pub fn children(&self) -> &[Widget] {
        match self {
            Self::Split { children, .. } => children,
            _ => &[],
        }
    }
}

impl AppView {
    /// Checks the view before the host renders it. Returns `Err` with a short
    /// message when the status or `state_scope` is unsafe, when widget ids are
    /// empty or repeated, or when the tree exceeds the limits: depth 12, 2048
    /// widgets, and 65536 entries in total. The transport separately caps
    /// encoded messages at one MiB. Does not modify the view.
    pub fn validate(&self) -> Result<(), String> {
        if !safe_text(&self.status) {
            return Err("app status contains terminal controls".into());
        }
        if self.state_scope.len() > 256 || self.state_scope.chars().any(char::is_control) {
            return Err("invalid app state scope".into());
        }
        let mut ids = std::collections::HashSet::new();
        let mut stack = vec![(&self.root, 0)];
        let mut total = 0;
        let mut entries = 0usize;
        while let Some((w, depth)) = stack.pop() {
            total += 1;
            if depth > 12 || total > 2048 {
                return Err("app widget budget exceeded".into());
            }
            if !valid_id(w.id()) || !ids.insert(w.id()) {
                return Err("app widget IDs must be nonempty and unique".into());
            }
            entries = entries.saturating_add(match w {
                Widget::List { items, .. } => items.len(),
                Widget::Table {
                    columns,
                    rows,
                    actions,
                    ..
                } => columns
                    .len()
                    .saturating_mul(rows.len())
                    .saturating_add(actions.len()),
                Widget::Tree { items, actions, .. } => items.len().saturating_add(actions.len()),
                Widget::Form { fields, .. } => fields
                    .iter()
                    .map(|f| f.choices.len().saturating_add(1))
                    .sum(),
                Widget::Grid { cells, .. } => cells.len(),
                Widget::Actions { actions, .. } | Widget::Presentation { actions, .. } => {
                    actions.len()
                }
                _ => 0,
            });
            if entries > 65536 {
                return Err("aggregate app content budget exceeded".into());
            }
            let safe = match w {
                Widget::List { title, items, .. } => {
                    safe_text(title) && items.iter().all(|i| safe_text(&i.label))
                }
                Widget::Text { title, text, .. } => safe_text(title) && safe_text(text),
                Widget::Form {
                    title,
                    fields,
                    submit,
                    ..
                } => {
                    safe_text(title)
                        && safe_text(submit)
                        && fields.iter().all(|f| {
                            safe_text(&f.label)
                                && safe_text(&f.value)
                                && safe_text(&f.helper)
                                && safe_text(&f.error)
                                && f.choices
                                    .iter()
                                    .all(|c| safe_text(&c.label) && safe_text(&c.value))
                        })
                }
                Widget::Table {
                    title,
                    columns,
                    rows,
                    ..
                } => {
                    safe_text(title)
                        && columns.iter().all(|c| safe_text(&c.label))
                        && rows.iter().all(|r| r.cells.iter().all(|c| safe_text(c)))
                }
                Widget::Tree { title, items, .. } => {
                    safe_text(title) && items.iter().all(|i| safe_text(&i.label))
                }
                Widget::Confirm {
                    message, accept, ..
                } => safe_text(message) && safe_text(accept),
                Widget::Progress { label, .. } => safe_text(label),
                Widget::Presentation { title, message, .. } => {
                    safe_text(title) && safe_text(message)
                }
                _ => true,
            };
            if !safe {
                return Err("app text contains terminal controls".into());
            }
            match w {
                Widget::List { items, .. } => {
                    let mut seen = std::collections::HashSet::new();
                    if items.len() > 4096
                        || items
                            .iter()
                            .any(|i| !valid_id(&i.id) || !seen.insert(&i.id))
                    {
                        return Err("invalid list items".into());
                    }
                }
                Widget::Form {
                    fields,
                    instance,
                    binding,
                    ..
                } => {
                    let mut seen = std::collections::HashSet::new();
                    if instance.len() > 256
                        || instance.chars().any(char::is_control)
                        || !valid_binding(binding)
                        || fields.len() > 64
                        || fields.iter().any(|f| {
                            let mut options = std::collections::HashSet::new();
                            !valid_id(&f.id)
                                || !seen.insert(&f.id)
                                || f.value.len() > 32 * 1024
                                || f.choices.len() > 4096
                                || f.choices.iter().any(|o| {
                                    !valid_id(&o.id)
                                        || !options.insert(&o.id)
                                        || o.value.len() > 32 * 1024
                                })
                        })
                    {
                        return Err("invalid form fields or binding".into());
                    }
                }
                Widget::WeightedSplit { children, .. } => {
                    if children.is_empty()
                        || children.len() > 64
                        || children.iter().any(|c| c.weight == 0 || c.min_size > 4096)
                    {
                        return Err("invalid split constraints".into());
                    }
                }
                Widget::Table {
                    columns,
                    rows,
                    actions,
                    ..
                } => {
                    let mut column_ids = std::collections::HashSet::new();
                    let mut row_ids = std::collections::HashSet::new();
                    if columns.is_empty()
                        || columns.len() > 64
                        || rows.len() > 4096
                        || columns.iter().any(|c| {
                            !valid_id(&c.id) || !column_ids.insert(&c.id) || c.width == Some(0)
                        })
                        || rows.iter().any(|r| {
                            !valid_id(&r.id)
                                || !row_ids.insert(&r.id)
                                || r.cells.len() != columns.len()
                                || !valid_binding(&r.binding)
                        })
                        || !valid_actions(actions)
                    {
                        return Err("invalid table".into());
                    }
                }
                Widget::Tree { items, actions, .. } => {
                    let mut nodes = std::collections::HashMap::new();
                    if items.len() > 4096
                        || !valid_actions(actions)
                        || items.iter().any(|i| {
                            !valid_id(&i.id)
                                || !valid_binding(&i.binding)
                                || nodes.insert(i.id.as_str(), i.parent.as_deref()).is_some()
                        })
                    {
                        return Err("invalid tree items".into());
                    }
                    check_tree_ancestry(items, &nodes)?;
                }
                Widget::Actions { actions, .. } | Widget::Presentation { actions, .. } => {
                    if !valid_actions(actions) {
                        return Err("invalid actions".into());
                    }
                }
                Widget::Confirm {
                    binding, accept, ..
                } => {
                    if !valid_binding(binding) || !valid_id(accept) {
                        return Err("invalid confirmation action or binding".into());
                    }
                }
                Widget::Progress {
                    current,
                    total,
                    cancel,
                    ..
                } => {
                    if current.zip(*total).is_some_and(|(n, total)| n > total)
                        || cancel
                            .as_ref()
                            .is_some_and(|a| !valid_actions(std::slice::from_ref(a)))
                    {
                        return Err("invalid progress".into());
                    }
                }
                Widget::Grid {
                    width,
                    height,
                    cells,
                    cursor,
                    ..
                } => {
                    let mut seen = std::collections::HashSet::new();
                    if *width > 512
                        || *height > 256
                        || cells.len() > 32768
                        || cursor.is_some_and(|(x, y)| x >= *width || y >= *height)
                        || cells.iter().any(|c| {
                            c.x >= *width
                                || c.y >= *height
                                || c.span.text.is_empty()
                                || c.span.text.chars().any(char::is_control)
                                || c.span.slot.as_deref().is_some_and(|slot| {
                                    slot.len() > 128 || slot.chars().any(char::is_control)
                                })
                                || {
                                    let display =
                                        unicode_width::UnicodeWidthStr::width(c.span.text.as_str());
                                    display == 0
                                        || display > 2
                                        || c.x as usize + display > *width as usize
                                        || (0..display)
                                            .any(|offset| !seen.insert((c.x + offset as u16, c.y)))
                                }
                        })
                    {
                        return Err("invalid grid frame".into());
                    }
                }
                _ => {}
            }
            stack.extend(w.children().iter().map(|c| (c, depth + 1)));
            if let Widget::WeightedSplit { children, .. } = w {
                stack.extend(children.iter().map(|c| (c.widget.as_ref(), depth + 1)));
            }
        }
        Ok(())
    }
}

/// Deepest ancestor chain a tree node may have, counting the node itself.
const MAX_TREE_DEPTH: usize = 128;

/// Checks that every tree item reaches a root through existing parents, with
/// no cycle and at most `MAX_TREE_DEPTH` nodes on its chain.
///
/// Each node's chain length is remembered once resolved, so a later item stops
/// at the first resolved ancestor instead of walking to the root again. Returns
/// the number of parent links followed, which is at most twice the item count.
fn check_tree_ancestry(
    items: &[TreeItem],
    nodes: &std::collections::HashMap<&str, Option<&str>>,
) -> Result<usize, &'static str> {
    let mut depth = std::collections::HashMap::<&str, usize>::with_capacity(items.len());
    let mut path = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut steps = 0usize;
    for item in items {
        if depth.contains_key(item.id.as_str()) {
            continue;
        }
        path.clear();
        seen.clear();
        path.push(item.id.as_str());
        seen.insert(item.id.as_str());
        let mut parent = item.parent.as_deref();
        let base = loop {
            let Some(id) = parent else {
                break 0;
            };
            steps += 1;
            // A resolved ancestor's chain holds only resolved nodes, so it
            // cannot meet this path; only its length can still overflow.
            if let Some(&known) = depth.get(id) {
                if path.len() + known > MAX_TREE_DEPTH {
                    return Err("tree cycle or depth exceeded");
                }
                break known;
            }
            if !seen.insert(id) || seen.len() > MAX_TREE_DEPTH {
                return Err("tree cycle or depth exceeded");
            }
            path.push(id);
            parent = *nodes.get(id).ok_or("tree references missing parent")?;
        };
        let len = path.len();
        for (index, &id) in path.iter().enumerate() {
            depth.insert(id, len - index + base);
        }
    }
    Ok(steps)
}

pub(super) fn safe_text(text: &str) -> bool {
    !text
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\t')
}
fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && !id.chars().any(char::is_control)
}
fn valid_binding(binding: &InteractionBinding) -> bool {
    binding.target.len() <= 16
        && binding
            .target
            .iter()
            .all(|(k, v)| valid_id(k) && v.len() <= 1024 && !v.chars().any(char::is_control))
        && binding
            .precondition
            .as_ref()
            .is_none_or(|p| p.len() <= 4096 && !p.chars().any(char::is_control))
}
fn valid_actions(actions: &[Action]) -> bool {
    let mut ids = std::collections::HashSet::new();
    actions.len() <= 128
        && actions.iter().all(|a| {
            valid_id(&a.id)
                && ids.insert(&a.id)
                && valid_binding(&a.binding)
                && safe_text(&a.label)
                && safe_text(&a.disabled_reason)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_duplicate_widget_and_item_ids() {
        let list = Widget::List {
            id: "list".into(),
            title: "".into(),
            items: vec![],
        };
        let view = AppView {
            state_scope: String::new(),
            revision: 1,
            status: "".into(),
            root: Widget::Split {
                id: "root".into(),
                children: vec![list.clone(), list],
                vertical: false,
            },
        };
        assert!(view.validate().is_err());
    }
    #[test]
    fn unsafe_status_is_not_reported_as_a_bad_state_scope() {
        let mut view = AppView {
            state_scope: "account".into(),
            revision: 1,
            status: "bad\u{1b}[2J".into(),
            root: Widget::Text {
                id: "text".into(),
                title: String::new(),
                text: String::new(),
            },
        };
        assert_eq!(
            view.validate().unwrap_err(),
            "app status contains terminal controls"
        );
        view.status.clear();
        view.state_scope = "x".repeat(257);
        assert_eq!(view.validate().unwrap_err(), "invalid app state scope");
    }
    fn tree_view(items: Vec<TreeItem>) -> AppView {
        AppView {
            state_scope: String::new(),
            revision: 1,
            status: String::new(),
            root: Widget::Tree {
                id: "tree".into(),
                title: String::new(),
                items,
                multiple: false,
                actions: vec![],
            },
        }
    }

    fn chain(prefix: &str, len: usize) -> Vec<TreeItem> {
        (0..len)
            .map(|index| TreeItem {
                id: format!("{prefix}-{index}"),
                label: String::new(),
                parent: index.checked_sub(1).map(|up| format!("{prefix}-{up}")),
                binding: InteractionBinding::default(),
                disabled: false,
                expanded: false,
            })
            .collect()
    }

    fn ancestry_steps(items: &[TreeItem]) -> Result<usize, &'static str> {
        let nodes = items
            .iter()
            .map(|i| (i.id.as_str(), i.parent.as_deref()))
            .collect();
        check_tree_ancestry(items, &nodes)
    }

    #[test]
    fn tree_ancestry_check_is_linear_in_the_item_count() {
        // 32 chains of the maximum depth: walking every item to its root costs
        // about 260k parent links; remembering resolved depths needs at most 2n.
        let mut items: Vec<TreeItem> = (0..32)
            .flat_map(|n| chain(&format!("c{n}"), MAX_TREE_DEPTH))
            .collect();
        assert_eq!(items.len(), 4096);
        assert!(tree_view(items.clone()).validate().is_ok());
        let steps = ancestry_steps(&items).expect("legal forest");
        assert!(steps <= 2 * items.len(), "{steps} parent links followed");
        // Leaves first: every item still resolves through remembered depths.
        items.reverse();
        assert!(tree_view(items.clone()).validate().is_ok());
        let steps = ancestry_steps(&items).expect("legal forest, reversed");
        assert!(steps <= 2 * items.len(), "{steps} parent links followed");
    }

    #[test]
    fn tree_ancestry_check_keeps_depth_cycle_and_missing_parent_errors() {
        assert!(tree_view(chain("a", MAX_TREE_DEPTH)).validate().is_ok());
        let too_deep = chain("a", MAX_TREE_DEPTH + 1);
        assert_eq!(
            tree_view(too_deep.clone()).validate().unwrap_err(),
            "tree cycle or depth exceeded"
        );
        // Root first, the deepest leaf stops at its remembered parent (depth
        // 128) and the overflow is still caught from the remembered length.
        assert_eq!(
            ancestry_steps(&too_deep).unwrap_err(),
            "tree cycle or depth exceeded"
        );
        let mut leaf_first = too_deep;
        leaf_first.reverse();
        assert_eq!(
            ancestry_steps(&leaf_first).unwrap_err(),
            "tree cycle or depth exceeded"
        );
        let mut cycle = chain("b", 3);
        cycle[0].parent = Some("b-2".into());
        assert_eq!(
            tree_view(cycle).validate().unwrap_err(),
            "tree cycle or depth exceeded"
        );
        let mut missing = chain("m", 3);
        missing[0].parent = Some("absent".into());
        assert_eq!(
            tree_view(missing).validate().unwrap_err(),
            "tree references missing parent"
        );
    }

    #[test]
    fn bounded_grid_roundtrips() {
        let view = AppView {
            state_scope: String::new(),
            revision: 1,
            status: "".into(),
            root: Widget::Grid {
                id: "grid".into(),
                width: 80,
                height: 24,
                cells: vec![],
                cursor: Some((0, 0)),
            },
        };
        assert!(view.validate().is_ok());
        assert_eq!(
            serde_json::from_str::<AppView>(&serde_json::to_string(&view).unwrap()).unwrap(),
            view
        );
    }
    #[test]
    fn grid_cell_slot_is_bounded_like_an_id() {
        let grid = |slot: Option<String>| AppView {
            state_scope: String::new(),
            revision: 1,
            status: "".into(),
            root: Widget::Grid {
                id: "grid".into(),
                width: 4,
                height: 1,
                cells: vec![GridCell {
                    x: 0,
                    y: 0,
                    span: crate::plugin_api::Span {
                        text: "a".into(),
                        role: crate::plugin_api::StyleRole::Default,
                        slot,
                    },
                }],
                cursor: None,
            },
        };
        assert!(grid(None).validate().is_ok());
        assert!(grid(Some("accent".into())).validate().is_ok());
        assert!(grid(Some("s".repeat(128))).validate().is_ok());
        for bad in ["s".repeat(129), "acc\u{1b}[31ment".into(), "a\nb".into()] {
            assert_eq!(
                grid(Some(bad.clone())).validate(),
                Err("invalid grid frame".into()),
                "{bad:?}"
            );
        }
    }
}
