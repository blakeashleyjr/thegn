//! Plugin app views drawn with the GUI's painter: the renderer half of the
//! `AppView` widget vocabulary that the TUI draws in `thegn-plugin-ui`.
//!
//! The GUI may not link `thegn-core` (see `crate_boundaries.rs`), so this
//! module carries its own display model, decoded leniently from the same JSON
//! a plugin sends (`thegn_core::plugin_app::AppView`). A widget this renderer
//! does not draw (`grid`, `presentation`, or a kind a newer plugin adds), or a
//! node that is not an object, becomes [`Widget::Unsupported`]: a labelled
//! fallback in place of that one node, never a failure of the whole view.
//! Drawing never panics: every index is checked and every size clamped.
//!
//! Interaction lives here too. [`AppViewState`] holds focus, row cursors,
//! selections, expanded tree nodes and edited form values;
//! [`AppViewState::key`] and [`AppViewState::click`] turn input into
//! [`AppEvent`]s, the latter against the targets the last [`draw`] recorded.
//! Turning those events into the plugin wire's interaction events is the
//! host transport's job, and so is not done here.

pub mod gallery;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde_json::Value;
use thegn_gfx::Rect;

use crate::surfaces::keys::OKey;
use crate::ui::painter::Painter;
use crate::ui::text_input::Edit;
use crate::ui::tokens::{Type, radius, space};

/// Deepest widget nesting decoded; deeper nodes become a fallback. The same
/// limit `AppView::validate` enforces on the host.
// mechanism: the decoder mirrors the host's validation limit
const MAX_DEPTH: usize = 12;

/// Rows a page key moves.
const PAGE: usize = 10;

// ---- display model -----------------------------------------------------------

/// One app view, as this renderer draws it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppView {
    /// The plugin's namespace for the state attached to this view (an account,
    /// a document). Local state is kept across revisions of one scope and
    /// dropped when the scope changes.
    pub state_scope: String,
    /// The plugin's revision of this view.
    pub revision: u64,
    /// The status line drawn under the widgets (may be empty).
    pub status: String,
    /// The widget tree.
    pub root: Widget,
}

/// One row of a list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListItem {
    /// Identity within the list.
    pub id: String,
    /// What it says.
    pub label: String,
    /// Indentation level.
    pub depth: u16,
}

/// How a form field is edited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldKind {
    /// Free text (also any kind this renderer does not know).
    Text,
    /// One of the field's choices.
    Choice,
    /// On or off (`"true"` / `"false"`).
    Toggle,
    /// A whole number.
    Integer,
    /// A date, typed as text.
    Date,
    /// A date and time, typed as text.
    DateTime,
}

/// One option of a choice field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    /// Routing identity.
    pub id: String,
    /// What it says.
    pub label: String,
    /// The form value it stands for.
    pub value: String,
    /// Shown but not selectable.
    pub disabled: bool,
}

/// One form field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    /// Identity within the form.
    pub id: String,
    /// Its label.
    pub label: String,
    /// The plugin's value.
    pub value: String,
    /// How it is edited.
    pub kind: FieldKind,
    /// Marked as required.
    pub required: bool,
    /// Shown but not editable.
    pub read_only: bool,
    /// Not available at all.
    pub disabled: bool,
    /// Text that takes more than one line.
    pub multiline: bool,
    /// Supporting text.
    pub helper: String,
    /// A validation message.
    pub error: String,
    /// The options of a choice field.
    pub choices: Vec<Choice>,
}

/// A command offered to the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Action {
    /// Identity within the widget.
    pub id: String,
    /// What it says.
    pub label: String,
    /// Not available.
    pub disabled: bool,
    /// Why not.
    pub disabled_reason: String,
}

/// A table column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    /// Identity.
    pub id: String,
    /// Header text.
    pub label: String,
    /// The plugin's requested width, in cells.
    pub width: Option<u16>,
}

/// A table row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// Identity.
    pub id: String,
    /// Cell text in column order.
    pub cells: Vec<String>,
    /// Not selectable or activatable.
    pub disabled: bool,
}

/// A tree node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    /// Identity.
    pub id: String,
    /// What it says.
    pub label: String,
    /// The parent's id, `None` at the top.
    pub parent: Option<String>,
    /// Not selectable or activatable.
    pub disabled: bool,
    /// Its children are shown at first.
    pub expanded: bool,
}

/// One node of the widget tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Widget {
    /// Children side by side (or stacked), each with a relative weight. A
    /// plain `split` gives every child weight 1.
    Split {
        /// Identity.
        id: String,
        /// Stacked rather than side by side.
        vertical: bool,
        /// `(weight, child)`, weight at least 1.
        children: Vec<(u16, Widget)>,
    },
    /// Labelled items.
    List {
        /// Identity.
        id: String,
        /// Heading.
        title: String,
        /// Items.
        items: Vec<ListItem>,
    },
    /// Read-only text.
    Text {
        /// Identity.
        id: String,
        /// Heading.
        title: String,
        /// The text.
        text: String,
    },
    /// Inputs and a submit button.
    Form {
        /// Identity.
        id: String,
        /// Tells repeated instances of one form apart: edits belong to one
        /// instance and are not carried to another.
        instance: String,
        /// Heading.
        title: String,
        /// Inputs.
        fields: Vec<Field>,
        /// The submit button's label.
        submit: String,
    },
    /// Rows of cells.
    Table {
        /// Identity.
        id: String,
        /// Heading.
        title: String,
        /// Columns.
        columns: Vec<Column>,
        /// Rows.
        rows: Vec<Row>,
        /// More than one row may be selected.
        multiple: bool,
        /// Actions under the table.
        actions: Vec<Action>,
    },
    /// Nodes under nodes.
    Tree {
        /// Identity.
        id: String,
        /// Heading.
        title: String,
        /// Nodes (each names its parent).
        items: Vec<Node>,
        /// More than one node may be selected.
        multiple: bool,
        /// Actions under the tree.
        actions: Vec<Action>,
    },
    /// A row of buttons.
    Actions {
        /// Identity.
        id: String,
        /// Buttons.
        actions: Vec<Action>,
    },
    /// A question and an accept button.
    Confirm {
        /// Identity.
        id: String,
        /// The question.
        message: String,
        /// The accept button's label.
        accept: String,
    },
    /// Progress of an operation.
    Progress {
        /// Identity.
        id: String,
        /// What is in progress.
        label: String,
        /// Work done, if known.
        current: Option<u64>,
        /// Work in all, if known.
        total: Option<u64>,
        /// A cancel button.
        cancel: Option<Action>,
    },
    /// A widget this renderer does not draw: a labelled fallback.
    Unsupported {
        /// Identity (may be empty for a node that had none).
        id: String,
        /// The node's `kind`, as sent.
        kind: String,
        /// Its most telling text (title, message, label or text).
        summary: String,
    },
}

/// Drop control characters (plugin text is untrusted display data); `lines`
/// keeps line breaks for text that may span lines.
fn clean(s: &str, lines: bool) -> String {
    s.chars()
        .filter(|c| !c.is_control() || (lines && *c == '\n'))
        .collect()
}

fn text_of(v: &Value, k: &str) -> String {
    v.get(k)
        .and_then(Value::as_str)
        .map(|s| clean(s, false))
        .unwrap_or_default()
}

fn lines_of(v: &Value, k: &str) -> String {
    v.get(k)
        .and_then(Value::as_str)
        .map(|s| clean(s, true))
        .unwrap_or_default()
}

fn flag(v: &Value, k: &str) -> bool {
    v.get(k).and_then(Value::as_bool).unwrap_or(false)
}

fn array<'a>(v: &'a Value, k: &str) -> &'a [Value] {
    v.get(k)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn action_of(v: &Value) -> Action {
    Action {
        id: text_of(v, "id"),
        label: text_of(v, "label"),
        disabled: flag(v, "disabled"),
        disabled_reason: text_of(v, "disabled_reason"),
    }
}

fn actions_of(v: &Value) -> Vec<Action> {
    array(v, "actions").iter().map(action_of).collect()
}

fn field_of(v: &Value) -> Field {
    let kind = match v.get("kind").and_then(Value::as_str) {
        Some("choice") => FieldKind::Choice,
        Some("toggle") => FieldKind::Toggle,
        Some("integer") => FieldKind::Integer,
        Some("date") => FieldKind::Date,
        Some("date_time") => FieldKind::DateTime,
        _ => FieldKind::Text,
    };
    Field {
        id: text_of(v, "id"),
        label: text_of(v, "label"),
        value: lines_of(v, "value"),
        kind,
        required: flag(v, "required"),
        read_only: flag(v, "read_only"),
        disabled: flag(v, "disabled"),
        multiline: flag(v, "multiline"),
        helper: text_of(v, "helper"),
        error: text_of(v, "error"),
        choices: array(v, "choices")
            .iter()
            .map(|c| Choice {
                id: text_of(c, "id"),
                label: text_of(c, "label"),
                value: text_of(c, "value"),
                disabled: flag(c, "disabled"),
            })
            .collect(),
    }
}

impl AppView {
    /// Decode a view from the plugin's JSON. Only text that is not JSON at
    /// all is an error; anything else this renderer cannot draw degrades to
    /// a fallback node.
    pub fn from_json(s: &str) -> Result<Self, String> {
        let v: Value = serde_json::from_str(s).map_err(|e| e.to_string())?;
        Ok(Self::from_value(&v))
    }

    /// Decode a view from an already parsed JSON value.
    pub fn from_value(v: &Value) -> Self {
        Self {
            state_scope: text_of(v, "state_scope"),
            revision: v.get("revision").and_then(Value::as_u64).unwrap_or(0),
            status: text_of(v, "status"),
            root: Widget::from_value(v.get("root").unwrap_or(&Value::Null), 0),
        }
    }
}

impl Widget {
    /// Decode one node (and its children) at nesting `depth`.
    pub fn from_value(v: &Value, depth: usize) -> Self {
        let id = text_of(v, "id");
        let Some(kind) = v.get("kind").and_then(Value::as_str) else {
            return Self::Unsupported {
                id,
                kind: "(no kind)".into(),
                summary: String::new(),
            };
        };
        if depth > MAX_DEPTH {
            return Self::Unsupported {
                id,
                kind: clean(kind, false),
                summary: "nested too deeply".into(),
            };
        }
        match kind {
            "split" => Self::Split {
                id,
                vertical: flag(v, "vertical"),
                children: array(v, "children")
                    .iter()
                    .map(|c| (1, Self::from_value(c, depth + 1)))
                    .collect(),
            },
            "weighted_split" => Self::Split {
                id,
                vertical: flag(v, "vertical"),
                children: array(v, "children")
                    .iter()
                    .map(|c| {
                        let weight = c
                            .get("weight")
                            .and_then(Value::as_u64)
                            .unwrap_or(1)
                            .clamp(1, u64::from(u16::MAX));
                        let child = c.get("widget").unwrap_or(&Value::Null);
                        (
                            u16::try_from(weight).unwrap_or(1),
                            Self::from_value(child, depth + 1),
                        )
                    })
                    .collect(),
            },
            "list" => Self::List {
                id,
                title: text_of(v, "title"),
                items: array(v, "items")
                    .iter()
                    .map(|i| ListItem {
                        id: text_of(i, "id"),
                        label: text_of(i, "label"),
                        depth: i
                            .get("depth")
                            .and_then(Value::as_u64)
                            .and_then(|d| u16::try_from(d).ok())
                            .unwrap_or(0),
                    })
                    .collect(),
            },
            "text" => Self::Text {
                id,
                title: text_of(v, "title"),
                text: lines_of(v, "text"),
            },
            "form" => Self::Form {
                id,
                instance: text_of(v, "instance"),
                title: text_of(v, "title"),
                fields: array(v, "fields").iter().map(field_of).collect(),
                submit: text_of(v, "submit"),
            },
            "table" => Self::Table {
                id,
                title: text_of(v, "title"),
                columns: array(v, "columns")
                    .iter()
                    .map(|c| Column {
                        id: text_of(c, "id"),
                        label: text_of(c, "label"),
                        width: c
                            .get("width")
                            .and_then(Value::as_u64)
                            .and_then(|w| u16::try_from(w).ok()),
                    })
                    .collect(),
                rows: array(v, "rows")
                    .iter()
                    .map(|r| Row {
                        id: text_of(r, "id"),
                        cells: array(r, "cells")
                            .iter()
                            .map(|c| c.as_str().map(|s| clean(s, false)).unwrap_or_default())
                            .collect(),
                        disabled: flag(r, "disabled"),
                    })
                    .collect(),
                multiple: flag(v, "multiple"),
                actions: actions_of(v),
            },
            "tree" => Self::Tree {
                id,
                title: text_of(v, "title"),
                items: array(v, "items")
                    .iter()
                    .map(|n| Node {
                        id: text_of(n, "id"),
                        label: text_of(n, "label"),
                        parent: n.get("parent").and_then(Value::as_str).map(str::to_owned),
                        disabled: flag(n, "disabled"),
                        expanded: flag(n, "expanded"),
                    })
                    .collect(),
                multiple: flag(v, "multiple"),
                actions: actions_of(v),
            },
            "actions" => Self::Actions {
                id,
                actions: actions_of(v),
            },
            "confirm" => Self::Confirm {
                id,
                message: lines_of(v, "message"),
                accept: text_of(v, "accept"),
            },
            "progress" => Self::Progress {
                id,
                label: text_of(v, "label"),
                current: v.get("current").and_then(Value::as_u64),
                total: v.get("total").and_then(Value::as_u64),
                cancel: v.get("cancel").filter(|c| c.is_object()).map(action_of),
            },
            other => {
                let summary = ["title", "message", "label", "text"]
                    .iter()
                    .map(|k| text_of(v, k))
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(": ");
                Self::Unsupported {
                    id,
                    kind: clean(other, false),
                    summary,
                }
            }
        }
    }

    /// The node's identity.
    pub fn id(&self) -> &str {
        match self {
            Self::Split { id, .. }
            | Self::List { id, .. }
            | Self::Text { id, .. }
            | Self::Form { id, .. }
            | Self::Table { id, .. }
            | Self::Tree { id, .. }
            | Self::Actions { id, .. }
            | Self::Confirm { id, .. }
            | Self::Progress { id, .. }
            | Self::Unsupported { id, .. } => id,
        }
    }

    /// Every node, depth first, in drawing order.
    fn walk<'a>(&'a self, out: &mut Vec<&'a Widget>) {
        out.push(self);
        if let Self::Split { children, .. } = self {
            for (_, c) in children {
                c.walk(out);
            }
        }
    }
}

// ---- interaction ---------------------------------------------------------------

/// Where keyboard focus can rest, in the view's reading order.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Stop {
    /// The rows of a list, table or tree (a cursor moves within them).
    Rows(String),
    /// One form field: `(form, field)`.
    Field(String, String),
    /// A form's submit button.
    Submit(String),
    /// An action button: `(widget, action)`.
    Action(String, String),
    /// A confirm widget's accept button.
    Accept(String),
    /// A progress widget's cancel button.
    Cancel(String),
}

/// What input means to the plugin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppEvent {
    /// A row was activated (Enter).
    Activate {
        /// The list, table or tree.
        widget: String,
        /// The row.
        item: String,
    },
    /// The selection of a list, table or tree changed.
    Select {
        /// The widget.
        widget: String,
        /// The selected rows, in row order.
        items: Vec<String>,
    },
    /// A tree node was expanded or collapsed.
    Expand {
        /// The tree.
        widget: String,
        /// The node.
        node: String,
        /// Now expanded.
        expanded: bool,
    },
    /// A field's value changed.
    Edit {
        /// The form.
        widget: String,
        /// The field.
        field: String,
        /// The new value.
        value: String,
    },
    /// A form was submitted.
    Submit {
        /// The form.
        widget: String,
        /// `(field, value)` for every field, in field order.
        values: Vec<(String, String)>,
    },
    /// An action button was pressed.
    Action {
        /// The widget that offers it.
        widget: String,
        /// The action.
        action: String,
    },
    /// A confirmation was accepted.
    Confirm {
        /// The confirm widget.
        widget: String,
    },
    /// A progress widget's operation was cancelled.
    Cancel {
        /// The progress widget.
        widget: String,
    },
}

/// What a click at a recorded rectangle means. Rows are named by identity, not
/// position: a reordered list must not aim a click at another row.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Target {
    Stop(Stop),
    Row { widget: String, row: String },
    Disclose { widget: String, node: String },
}

/// One visible row of a list, table or tree.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RowRef {
    id: String,
    label: String,
    depth: u16,
    disabled: bool,
    /// `Some(expanded)` for a tree node with children.
    branch: Option<bool>,
    cells: Vec<String>,
}

/// The interactive state of one rendered app view.
///
/// Input is aimed at what was drawn. [`draw`] records the view it painted, the
/// controls it actually painted and where; a key or click arriving for any
/// other view (a revision that has not been painted yet) is ignored rather
/// than aimed at a control the user never saw. Before the first [`draw`] a
/// view's logical stops stand in for the painted ones.
#[derive(Clone, Debug, Default)]
pub struct AppViewState {
    /// The `state_scope` the state below belongs to.
    scope: Option<String>,
    focus: Option<Stop>,
    cursor: HashMap<String, usize>,
    selected: HashMap<String, BTreeSet<String>>,
    expanded: HashMap<(String, String), bool>,
    /// `(form, instance, field)` to the user's edit.
    values: HashMap<(String, String, String), String>,
    targets: Vec<(Rect, Target)>,
    /// The view the last [`draw`] painted.
    drawn: Option<AppView>,
    /// The rectangle the last [`draw`] was given.
    bounds: Rect,
    /// The focus stops the last [`draw`] painted in full.
    painted: HashSet<Stop>,
}

fn widget_by_id<'a>(view: &'a AppView, id: &str) -> Option<&'a Widget> {
    let mut all = Vec::new();
    view.root.walk(&mut all);
    all.into_iter().find(|w| w.id() == id)
}

fn inside(r: Rect, x: f32, y: f32) -> bool {
    x >= r.x && y >= r.y && x < r.x + r.w && y < r.y + r.h
}

/// The part of `a` that is also in `b` (empty when they do not meet).
fn clip(a: Rect, b: Rect) -> Rect {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = (a.x + a.w).min(b.x + b.w);
    let y1 = (a.y + a.h).min(b.y + b.h);
    Rect::new(x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0))
}

/// Marks that attach to the character before them: never a place to cut.
fn extends(c: char) -> bool {
    matches!(
        c,
        '\u{0300}'..='\u{036f}'
            | '\u{1ab0}'..='\u{1aff}'
            | '\u{200d}'
            | '\u{20d0}'..='\u{20ff}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{1f3fb}'..='\u{1f3ff}'
            | '\u{e0020}'..='\u{e007f}'
    )
}

/// The byte offset where the last user-perceived character of `s` starts: a
/// base character with the marks that attach to it, and a joined sequence
/// (emoji linked by zero-width joiners) as one.
fn cluster_start(s: &str) -> usize {
    let mut at = s.len();
    loop {
        let Some((i, c)) = s[..at].char_indices().next_back() else {
            return 0;
        };
        at = i;
        if extends(c) {
            continue;
        }
        match s[..at].char_indices().next_back() {
            Some((j, '\u{200d}')) => at = j,
            _ => return at,
        }
    }
}

impl AppViewState {
    /// The focus stops of `view`, in reading order. Disabled fields and
    /// actions are skipped.
    pub fn stops(view: &AppView) -> Vec<Stop> {
        let mut all = Vec::new();
        view.root.walk(&mut all);
        let mut out = Vec::new();
        let acts = |id: &str, actions: &[Action], out: &mut Vec<Stop>| {
            out.extend(
                actions
                    .iter()
                    .filter(|a| !a.disabled)
                    .map(|a| Stop::Action(id.to_owned(), a.id.clone())),
            );
        };
        for w in all {
            match w {
                Widget::List { id, .. } => out.push(Stop::Rows(id.clone())),
                Widget::Table { id, actions, .. } | Widget::Tree { id, actions, .. } => {
                    out.push(Stop::Rows(id.clone()));
                    acts(id, actions, &mut out);
                }
                Widget::Form { id, fields, .. } => {
                    out.extend(
                        fields
                            .iter()
                            .filter(|f| !f.disabled)
                            .map(|f| Stop::Field(id.clone(), f.id.clone())),
                    );
                    out.push(Stop::Submit(id.clone()));
                }
                Widget::Actions { id, actions } => acts(id, actions, &mut out),
                Widget::Confirm { id, .. } => out.push(Stop::Accept(id.clone())),
                Widget::Progress {
                    id,
                    cancel: Some(a),
                    ..
                } if !a.disabled => out.push(Stop::Cancel(id.clone())),
                _ => {}
            }
        }
        out
    }

    /// The focused stop, after `view` has been drawn or keyed at least once.
    pub fn focus(&self) -> Option<&Stop> {
        self.focus.as_ref()
    }

    /// The row cursor of a list, table or tree.
    pub fn cursor(&self, widget: &str) -> usize {
        self.cursor.get(widget).copied().unwrap_or(0)
    }

    /// The selected rows of a list, table or tree.
    pub fn selected(&self, widget: &str) -> Vec<String> {
        self.selected
            .get(widget)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// The current value of a field: the user's edit (of this form instance),
    /// else the plugin's.
    pub fn value(&self, view: &AppView, form: &str, field: &str) -> Option<String> {
        match widget_by_id(view, form)? {
            Widget::Form {
                instance, fields, ..
            } => {
                let f = fields.iter().find(|f| f.id == field)?;
                Some(self.value_in(form, instance, f))
            }
            _ => None,
        }
    }

    /// A field's current value, the form's instance already known.
    fn value_in(&self, form: &str, instance: &str, f: &Field) -> String {
        self.values
            .get(&(form.to_owned(), instance.to_owned(), f.id.clone()))
            .cloned()
            .unwrap_or_else(|| f.value.clone())
    }

    /// Whether input may act on `view`: it is the view that was painted last
    /// (or nothing has been painted yet).
    fn is_current(&self, view: &AppView) -> bool {
        self.drawn.as_ref().is_none_or(|d| d == view)
    }

    /// Take `view` as the one the state belongs to: a new `state_scope` starts
    /// from nothing, and what no longer exists in the view (a form instance, a
    /// row, a tree node) is forgotten, so an edit or a selection can never be
    /// carried to something else with the same ids.
    fn adopt(&mut self, view: &AppView) {
        let moved = self
            .scope
            .as_deref()
            .is_some_and(|scope| scope != view.state_scope);
        if moved {
            *self = Self::default();
        }
        self.scope = Some(view.state_scope.clone());
        let mut all = Vec::new();
        view.root.walk(&mut all);
        let mut rows: HashMap<&str, BTreeSet<&str>> = HashMap::new();
        let mut fields: HashSet<(&str, &str, &str)> = HashSet::new();
        for w in all {
            match w {
                Widget::List { id, items, .. } => {
                    rows.entry(id.as_str())
                        .or_insert_with(|| items.iter().map(|i| i.id.as_str()).collect());
                }
                Widget::Table { id, rows: rs, .. } => {
                    rows.entry(id.as_str())
                        .or_insert_with(|| rs.iter().map(|r| r.id.as_str()).collect());
                }
                Widget::Tree { id, items, .. } => {
                    rows.entry(id.as_str())
                        .or_insert_with(|| items.iter().map(|n| n.id.as_str()).collect());
                }
                Widget::Form {
                    id,
                    instance,
                    fields: fs,
                    ..
                } => {
                    for f in fs {
                        fields.insert((id.as_str(), instance.as_str(), f.id.as_str()));
                    }
                }
                _ => {}
            }
        }
        self.selected.retain(|w, set| {
            let Some(have) = rows.get(w.as_str()) else {
                return false;
            };
            set.retain(|i| have.contains(i.as_str()));
            !set.is_empty()
        });
        self.expanded
            .retain(|(t, n), _| rows.get(t.as_str()).is_some_and(|h| h.contains(n.as_str())));
        self.cursor.retain(|w, _| rows.contains_key(w.as_str()));
        self.values
            .retain(|(f, i, fld), _| fields.contains(&(f.as_str(), i.as_str(), fld.as_str())));
    }

    /// The stops input can reach now: the view's, and once it has been
    /// painted only those painted in full.
    fn live_stops(&self, view: &AppView) -> Vec<Stop> {
        let mut stops = Self::stops(view);
        if self.drawn.is_some() {
            stops.retain(|s| self.painted.contains(s));
        }
        stops
    }

    /// Keep the focus on a stop that still exists (a new revision may have
    /// removed it), else the first one.
    fn repair_focus(&mut self, stops: &[Stop]) {
        if !self.focus.as_ref().is_some_and(|f| stops.contains(f)) {
            self.focus = stops.first().cloned();
        }
    }

    fn sync(&mut self, view: &AppView) -> Vec<Stop> {
        let stops = self.live_stops(view);
        self.repair_focus(&stops);
        stops
    }

    /// Everything the box shows that input can change, as one comparable
    /// string: a change is a new frame.
    pub fn stamp(&self) -> String {
        let cursor: BTreeMap<_, _> = self.cursor.iter().collect();
        let selected: BTreeMap<_, _> = self.selected.iter().collect();
        let expanded: BTreeMap<_, _> = self.expanded.iter().collect();
        let values: BTreeMap<_, _> = self.values.iter().collect();
        format!(
            "{:?}|{:?}|{:?}|{:?}|{:?}|{:?}",
            self.scope, self.focus, cursor, selected, expanded, values
        )
    }

    /// Record a click target, cut to the rectangle the view was drawn in.
    /// `false` (and nothing recorded) when none of it is inside.
    fn push_target(&mut self, r: Rect, t: Target) -> bool {
        let r = clip(r, self.bounds);
        if r.is_empty() {
            return false;
        }
        self.targets.push((r, t));
        true
    }

    fn is_expanded(&self, tree: &str, n: &Node) -> bool {
        self.expanded
            .get(&(tree.to_owned(), n.id.clone()))
            .copied()
            .unwrap_or(n.expanded)
    }

    /// The rows a list, table or tree shows now (a tree's collapsed branches
    /// hidden). A node whose parent does not exist is shown at the top; a
    /// parent cycle is cut, never followed.
    fn rows(&self, w: &Widget) -> Vec<RowRef> {
        self.rows_with(w, false)
    }

    /// [`Self::rows`], or with `all` every branch of a tree opened (the whole
    /// of the widget in row order, hidden rows included).
    fn rows_with(&self, w: &Widget, all: bool) -> Vec<RowRef> {
        match w {
            Widget::List { items, .. } => items
                .iter()
                .map(|i| RowRef {
                    id: i.id.clone(),
                    label: i.label.clone(),
                    depth: i.depth,
                    disabled: false,
                    branch: None,
                    cells: Vec::new(),
                })
                .collect(),
            Widget::Table { rows, .. } => rows
                .iter()
                .map(|r| RowRef {
                    id: r.id.clone(),
                    label: r.cells.first().cloned().unwrap_or_default(),
                    depth: 0,
                    disabled: r.disabled,
                    branch: None,
                    cells: r.cells.clone(),
                })
                .collect(),
            Widget::Tree { id, items, .. } => {
                let known: BTreeSet<&str> = items.iter().map(|n| n.id.as_str()).collect();
                let mut out = Vec::new();
                let mut seen = BTreeSet::new();
                let mut stack: Vec<(&Node, u16)> = items
                    .iter()
                    .filter(|n| n.parent.as_deref().is_none_or(|p| !known.contains(p)))
                    .rev()
                    .map(|n| (n, 0))
                    .collect();
                while let Some((n, depth)) = stack.pop() {
                    if !seen.insert(n.id.as_str()) {
                        continue;
                    }
                    let kids: Vec<&Node> = items
                        .iter()
                        .filter(|c| c.parent.as_deref() == Some(n.id.as_str()))
                        .collect();
                    let open = all || self.is_expanded(id, n);
                    out.push(RowRef {
                        id: n.id.clone(),
                        label: n.label.clone(),
                        depth,
                        disabled: n.disabled,
                        branch: (!kids.is_empty()).then_some(open),
                        cells: Vec::new(),
                    });
                    if open {
                        stack.extend(kids.into_iter().rev().map(|c| (c, depth.saturating_add(1))));
                    }
                }
                out
            }
            _ => Vec::new(),
        }
    }

    fn multiple(w: &Widget) -> bool {
        matches!(
            w,
            Widget::Table { multiple: true, .. } | Widget::Tree { multiple: true, .. }
        )
    }

    /// Select the row at `index` (toggle it where several may be selected).
    fn select(&mut self, w: &Widget, index: usize) -> Option<AppEvent> {
        let rows = self.rows(w);
        let row = rows.get(index)?;
        if row.disabled {
            return None;
        }
        let id = w.id().to_owned();
        let set = self.selected.entry(id.clone()).or_default();
        if Self::multiple(w) {
            if !set.remove(&row.id) {
                set.insert(row.id.clone());
            }
        } else {
            set.clear();
            set.insert(row.id.clone());
        }
        let set = set.clone();
        // Every selected row that still exists, the ones a collapsed branch
        // hides included: the selection the plugin hears is the selection
        // that is kept, and expanding the branch shows the same one.
        Some(AppEvent::Select {
            widget: id,
            items: self
                .rows_with(w, true)
                .into_iter()
                .filter(|r| set.contains(&r.id))
                .map(|r| r.id)
                .collect(),
        })
    }

    fn set_expanded(&mut self, w: &Widget, index: usize, open: bool) -> Option<AppEvent> {
        let row = self.rows(w).into_iter().nth(index)?;
        if row.branch? == open {
            return None;
        }
        let tree = w.id().to_owned();
        self.expanded.insert((tree.clone(), row.id.clone()), open);
        Some(AppEvent::Expand {
            widget: tree,
            node: row.id,
            expanded: open,
        })
    }

    fn move_cursor(&mut self, w: &Widget, delta: isize) {
        let len = self.rows(w).len();
        let at = self.cursor(w.id()).min(len.saturating_sub(1));
        let next = at.saturating_add_signed(delta).min(len.saturating_sub(1));
        self.cursor.insert(w.id().to_owned(), next);
    }

    fn move_focus(&mut self, stops: &[Stop], forward: bool) {
        let n = stops.len();
        if n == 0 {
            return;
        }
        let at = self
            .focus
            .as_ref()
            .and_then(|f| stops.iter().position(|s| s == f))
            .unwrap_or(0);
        let next = if forward {
            (at + 1) % n
        } else {
            (at + n - 1) % n
        };
        self.focus = stops.get(next).cloned();
    }

    fn field<'a>(view: &'a AppView, form: &str, field: &str) -> Option<&'a Field> {
        match widget_by_id(view, form)? {
            Widget::Form { fields, .. } => fields.iter().find(|f| f.id == field),
            _ => None,
        }
    }

    /// The instance of the form `form` in `view` (empty for none).
    fn instance_of(view: &AppView, form: &str) -> String {
        match widget_by_id(view, form) {
            Some(Widget::Form { instance, .. }) => instance.clone(),
            _ => String::new(),
        }
    }

    fn set_value(&mut self, view: &AppView, form: &str, field: &str, value: String) -> AppEvent {
        self.values.insert(
            (
                form.to_owned(),
                Self::instance_of(view, form),
                field.to_owned(),
            ),
            value.clone(),
        );
        AppEvent::Edit {
            widget: form.to_owned(),
            field: field.to_owned(),
            value,
        }
    }

    /// Flip a toggle or step a choice; `None` for a field that does neither
    /// or cannot change.
    fn step_field(
        &mut self,
        view: &AppView,
        form: &str,
        f: &Field,
        forward: bool,
    ) -> Option<AppEvent> {
        if f.read_only || f.disabled {
            return None;
        }
        let cur = self.value(view, form, &f.id).unwrap_or_default();
        match f.kind {
            FieldKind::Toggle => {
                let next = if cur == "true" { "false" } else { "true" };
                Some(self.set_value(view, form, &f.id, next.into()))
            }
            FieldKind::Choice => {
                let open: Vec<&Choice> = f.choices.iter().filter(|c| !c.disabled).collect();
                if open.is_empty() {
                    return None;
                }
                let n = open.len();
                let at = open.iter().position(|c| c.value == cur);
                let next = match (at, forward) {
                    (Some(i), true) => (i + 1) % n,
                    (Some(i), false) => (i + n - 1) % n,
                    (None, _) => 0,
                };
                let value = open.get(next)?.value.clone();
                (value != cur).then(|| self.set_value(view, form, &f.id, value))
            }
            _ => None,
        }
    }

    fn submit(&self, view: &AppView, form: &str) -> Option<AppEvent> {
        let Widget::Form { fields, .. } = widget_by_id(view, form)? else {
            return None;
        };
        Some(AppEvent::Submit {
            widget: form.to_owned(),
            values: fields
                .iter()
                .map(|f| {
                    let v = self.value(view, form, &f.id).unwrap_or_default();
                    (f.id.clone(), v)
                })
                .collect(),
        })
    }

    /// Press a button stop (or the field's own activation). The button must
    /// still be there and enabled in `view`: a stop is never trusted on its
    /// own.
    fn press(&mut self, view: &AppView, stop: &Stop) -> Option<AppEvent> {
        match stop {
            Stop::Action(w, a) => {
                let actions: &[Action] = match widget_by_id(view, w)? {
                    Widget::Actions { actions, .. }
                    | Widget::Table { actions, .. }
                    | Widget::Tree { actions, .. } => actions.as_slice(),
                    _ => return None,
                };
                actions
                    .iter()
                    .any(|x| x.id == *a && !x.disabled)
                    .then(|| AppEvent::Action {
                        widget: w.clone(),
                        action: a.clone(),
                    })
            }
            Stop::Submit(w) => self.submit(view, w),
            Stop::Accept(w) => matches!(widget_by_id(view, w)?, Widget::Confirm { .. })
                .then(|| AppEvent::Confirm { widget: w.clone() }),
            Stop::Cancel(w) => match widget_by_id(view, w)? {
                Widget::Progress {
                    cancel: Some(a), ..
                } if !a.disabled => Some(AppEvent::Cancel { widget: w.clone() }),
                _ => None,
            },
            Stop::Field(form, field) => {
                let f = Self::field(view, form, field)?.clone();
                self.step_field(view, form, &f, true)
            }
            Stop::Rows(_) => None,
        }
    }

    /// A key, while the view has the keyboard. Tab and Shift+Tab move focus;
    /// arrows move a row cursor (Left/Right fold a tree, step a choice);
    /// Space selects a row or flips a toggle; Enter activates a row, presses
    /// a button or submits the form of a single-line field; typing edits the
    /// focused text field.
    pub fn key(&mut self, view: &AppView, k: OKey) -> Option<AppEvent> {
        if !self.is_current(view) {
            return None;
        }
        self.adopt(view);
        let stops = self.sync(view);
        let focus = self.focus.clone()?;
        match (&focus, k) {
            (_, OKey::Tab) => {
                self.move_focus(&stops, true);
                None
            }
            (_, OKey::BackTab) => {
                self.move_focus(&stops, false);
                None
            }
            (Stop::Rows(id), k) => {
                let w = widget_by_id(view, id)?.clone();
                let at = self.cursor(id);
                match k {
                    OKey::Up => self.move_cursor(&w, -1),
                    OKey::Down => self.move_cursor(&w, 1),
                    OKey::PageUp => self.move_cursor(&w, -(PAGE as isize)),
                    OKey::PageDown => self.move_cursor(&w, PAGE as isize),
                    OKey::Top => self.move_cursor(&w, isize::MIN / 2),
                    OKey::Bottom => self.move_cursor(&w, isize::MAX / 2),
                    OKey::Left => return self.set_expanded(&w, at, false),
                    OKey::Right => return self.set_expanded(&w, at, true),
                    OKey::Space => return self.select(&w, at),
                    OKey::Enter => {
                        let row = self.rows(&w).into_iter().nth(at)?;
                        return (!row.disabled).then(|| AppEvent::Activate {
                            widget: id.clone(),
                            item: row.id,
                        });
                    }
                    _ => {}
                }
                None
            }
            (Stop::Field(form, field), k) => {
                let f = Self::field(view, form, field)?.clone();
                let typed = matches!(
                    f.kind,
                    FieldKind::Text | FieldKind::Integer | FieldKind::Date | FieldKind::DateTime
                );
                let editable = typed && !f.read_only && !f.disabled;
                match k {
                    OKey::Up => {
                        self.move_focus(&stops, false);
                        None
                    }
                    OKey::Down => {
                        self.move_focus(&stops, true);
                        None
                    }
                    OKey::Left => self.step_field(view, form, &f, false),
                    OKey::Right => self.step_field(view, form, &f, true),
                    OKey::Space if !editable => self.step_field(view, form, &f, true),
                    OKey::Space => self.type_text(view, form, &f, " "),
                    OKey::Enter if editable && f.multiline => self.type_text(view, form, &f, "\n"),
                    OKey::Enter => self.submit(view, form),
                    OKey::Edit(Edit::Insert(s)) if editable => self.type_text(view, form, &f, &s),
                    OKey::Edit(Edit::Backspace) if editable => {
                        let mut v = self.value(view, form, field).unwrap_or_default();
                        if v.is_empty() {
                            return None;
                        }
                        // A whole character: an emoji sequence goes in one.
                        v.truncate(cluster_start(&v));
                        Some(self.set_value(view, form, field, v))
                    }
                    _ => None,
                }
            }
            (stop, OKey::Enter | OKey::Space) => self.press(view, stop),
            (_, OKey::Left | OKey::Up) => {
                self.move_focus(&stops, false);
                None
            }
            (_, OKey::Right | OKey::Down) => {
                self.move_focus(&stops, true);
                None
            }
            _ => None,
        }
    }

    fn type_text(&mut self, view: &AppView, form: &str, f: &Field, s: &str) -> Option<AppEvent> {
        let typed: String = s
            .chars()
            .filter(|c| !c.is_control() || (f.multiline && *c == '\n'))
            .collect();
        let mut v = self.value(view, form, &f.id).unwrap_or_default();
        let typed: String = match f.kind {
            // Digits, and a minus sign only as the very first character of
            // what the field would then hold.
            FieldKind::Integer => {
                let mut kept = String::new();
                for c in typed.chars() {
                    if c.is_ascii_digit() || (c == '-' && v.is_empty() && kept.is_empty()) {
                        kept.push(c);
                    }
                }
                kept
            }
            _ => typed,
        };
        if typed.is_empty() {
            return None;
        }
        v.push_str(&typed);
        Some(self.set_value(view, form, &f.id, v))
    }

    /// A primary click at `(x, y)`, in the coordinates [`draw`] was given.
    /// Focuses what is under it and acts as Space would there: selects a row,
    /// folds a tree branch, flips a toggle, presses a button.
    ///
    /// A click acts only on the view that was drawn, and only on a control
    /// that is still there, enabled and painted: the rectangles it reads were
    /// recorded for that view, so another revision's click is ignored until it
    /// has been drawn.
    pub fn click(&mut self, view: &AppView, x: f32, y: f32) -> Option<AppEvent> {
        if !self.is_current(view) {
            return None;
        }
        self.adopt(view);
        let live = self.sync(view);
        let target = self
            .targets
            .iter()
            .rev()
            .find(|(r, _)| inside(*r, x, y))
            .map(|(_, t)| t.clone())?;
        match target {
            Target::Stop(stop) => {
                if !live.contains(&stop) {
                    return None;
                }
                self.focus = Some(stop.clone());
                self.press(view, &stop)
            }
            Target::Row { widget, row } => {
                let w = widget_by_id(view, &widget)?.clone();
                let index = self.rows(&w).iter().position(|r| r.id == row)?;
                self.focus = Some(Stop::Rows(widget.clone()));
                self.cursor.insert(widget, index);
                self.select(&w, index)
            }
            Target::Disclose { widget, node } => {
                let w = widget_by_id(view, &widget)?.clone();
                let index = self.rows(&w).iter().position(|r| r.id == node)?;
                self.focus = Some(Stop::Rows(widget.clone()));
                self.cursor.insert(widget, index);
                let open = self.rows(&w).get(index)?.branch?;
                self.set_expanded(&w, index, !open)
            }
        }
    }
}

// ---- drawing ---------------------------------------------------------------------

/// Draw `view` into `rect`, recording the click targets [`AppViewState::click`]
/// reads. A rectangle too small for a widget draws less of it, never more.
///
/// It also records what it painted: the view, and the focus stops that were
/// drawn in full. Only those can take input afterwards, so a control the
/// layout left out (a confirmation that did not fit) cannot be activated
/// from the keyboard.
pub fn draw(p: &mut Painter<'_>, rect: Rect, view: &AppView, st: &mut AppViewState) {
    st.adopt(view);
    st.targets.clear();
    st.painted.clear();
    st.drawn = None;
    st.bounds = rect;
    // The first frame of a view highlights a stop that exists in it.
    let logical = AppViewState::stops(view);
    st.repair_focus(&logical);
    if !rect.is_empty() {
        let mut body = rect;
        if !view.status.is_empty() {
            let h = row_h(p).min(body.h);
            let style = p.style(Type::Caption);
            let color = p.roles().text_3;
            let y = body.y + body.h - h;
            p.text_fit(&view.status, &style, body.x, y, h, body.w, color);
            body.h -= h;
        }
        draw_widget(p, st, &view.root, body);
    }
    st.drawn = Some(view.clone());
    let painted = st.live_stops(view);
    st.repair_focus(&painted);
}

fn row_h(p: &Painter<'_>) -> f32 {
    p.line(Type::Body) + p.sp(space::XS) * 2.0
}

fn focused(st: &AppViewState, stop: &Stop) -> bool {
    st.focus.as_ref() == Some(stop)
}

/// The frame every titled widget sits in; returns the content rectangle.
fn frame(p: &mut Painter<'_>, r: Rect, title: &str, focus: bool) -> Rect {
    let roles = p.roles();
    p.outline(
        r,
        if focus {
            roles.focus_ring
        } else {
            roles.border
        },
        radius::SM,
    );
    let pad = p.sp(space::SM);
    let mut c = Rect::new(
        r.x + pad,
        r.y + pad,
        (r.w - pad * 2.0).max(0.0),
        (r.h - pad * 2.0).max(0.0),
    );
    if !title.is_empty() && c.h > 0.0 {
        let h = (p.line(Type::Overline) + p.sp(space::XS)).min(c.h);
        let style = p.style(Type::Overline);
        p.text_fit(
            &title.to_uppercase(),
            &style,
            c.x,
            c.y,
            h,
            c.w,
            roles.text_3,
        );
        c.y += h;
        c.h -= h;
    }
    c
}

/// A button in `at` (its left edge, top and height; its width is what the
/// label needs, cut to `at.w`); records its target and, when it takes focus,
/// that it was painted. Returns its width, 0 when there is no room for one.
fn button(
    p: &mut Painter<'_>,
    st: &mut AppViewState,
    at: Rect,
    label: &str,
    stop: Option<Stop>,
) -> f32 {
    let style = p.style(Type::Label);
    let w = (p.measure(label, &style) + p.sp(space::MD) * 2.0).min(at.w);
    if w < p.sp(space::MD) * 2.0 || at.h <= 0.0 {
        return 0.0;
    }
    let (x, y, h) = (at.x, at.y, at.h);
    let r = Rect::new(x, y, w, h);
    let roles = p.roles();
    let on = stop.is_some();
    p.rquad(r, roles.raised, roles.border, p.hair(), radius::SM);
    p.text_center(
        label,
        &style,
        x,
        w,
        y,
        h,
        if on { roles.text } else { roles.text_off },
    );
    if let Some(stop) = stop {
        if focused(st, &stop) {
            p.focus_ring(r, radius::SM);
        }
        if st.push_target(r, Target::Stop(stop.clone())) {
            st.painted.insert(stop);
        }
    }
    w
}

/// A row of action buttons at `y`; disabled ones are drawn inert.
fn action_row(
    p: &mut Painter<'_>,
    st: &mut AppViewState,
    widget: &str,
    actions: &[Action],
    c: Rect,
    y: f32,
    h: f32,
) {
    let gap = p.sp(space::SM);
    let mut x = c.x;
    for a in actions {
        let style = p.style(Type::Label);
        let avail = c.x + c.w - x;
        // A button that does not fit whole is left out, not cut.
        if p.measure(&a.label, &style) + p.sp(space::MD) * 2.0 > avail {
            break;
        }
        let stop = (!a.disabled).then(|| Stop::Action(widget.to_owned(), a.id.clone()));
        x += button(p, st, Rect::new(x, y, avail, h), &a.label, stop) + gap;
    }
}

fn draw_widget(p: &mut Painter<'_>, st: &mut AppViewState, w: &Widget, r: Rect) {
    if r.is_empty() {
        return;
    }
    match w {
        Widget::Split {
            vertical, children, ..
        } => {
            let total: f32 = children.iter().map(|(wt, _)| f32::from(*wt)).sum();
            if children.is_empty() || total <= 0.0 {
                return;
            }
            let gap = p.sp(space::XS);
            let gaps = gap * (children.len() - 1) as f32;
            let avail = (if *vertical { r.h } else { r.w } - gaps).max(0.0);
            let mut at = if *vertical { r.y } else { r.x };
            for (wt, child) in children {
                let len = (avail * f32::from(*wt) / total).floor();
                let cr = if *vertical {
                    Rect::new(r.x, at, r.w, len)
                } else {
                    Rect::new(at, r.y, len, r.h)
                };
                draw_widget(p, st, child, cr);
                at += len + gap;
            }
        }
        Widget::List { id, title, .. }
        | Widget::Table { id, title, .. }
        | Widget::Tree { id, title, .. } => {
            draw_rows(p, st, w, id, title, r);
        }
        Widget::Text { title, text, .. } => {
            let c = frame(p, r, title, false);
            let style = p.style(Type::Body);
            let lh = p.line(Type::Body);
            let color = p.roles().text;
            let mut y = c.y;
            'paras: for para in text.split('\n') {
                let lines = if para.is_empty() {
                    vec![String::new()]
                } else {
                    p.wrap(para, &style, c.w, usize::MAX)
                };
                for line in lines {
                    if y + lh > c.y + c.h {
                        break 'paras;
                    }
                    p.text_fit(&line, &style, c.x, y, lh, c.w, color);
                    y += lh;
                }
            }
        }
        Widget::Form {
            id,
            instance,
            title,
            fields,
            submit,
        } => draw_form(p, st, (id, instance), title, fields, submit, r),
        Widget::Actions { id, actions } => {
            let h = row_h(p).min(r.h);
            action_row(p, st, id, actions, r, r.y, h);
        }
        Widget::Confirm {
            id,
            message,
            accept,
        } => {
            let c = frame(p, r, "", focused(st, &Stop::Accept(id.clone())));
            let rh = row_h(p);
            let style = p.style(Type::Body);
            let color = p.roles().text;
            let lines = p.wrap(message, &style, c.w, usize::MAX);
            let room = ((c.h - rh).max(0.0) / p.line(Type::Body)).floor() as usize;
            let mut y = c.y;
            for line in lines.iter().take(room) {
                p.text_fit(line, &style, c.x, y, p.line(Type::Body), c.w, color);
                y += p.line(Type::Body);
            }
            if y + rh <= c.y + c.h {
                let label = if accept.is_empty() {
                    "OK"
                } else {
                    accept.as_str()
                };
                button(
                    p,
                    st,
                    Rect::new(c.x, y, c.w, rh),
                    label,
                    Some(Stop::Accept(id.clone())),
                );
            }
        }
        Widget::Progress {
            id,
            label,
            current,
            total,
            cancel,
        } => {
            let c = frame(p, r, "", false);
            let rh = row_h(p).min(c.h);
            let roles = p.roles();
            let style = p.style(Type::Body);
            let caption = p.style(Type::Caption);
            let figure = match (current, total) {
                (Some(cur), Some(t)) if *t > 0 => format!("{cur}/{t}"),
                (Some(cur), _) => cur.to_string(),
                _ => String::new(),
            };
            let fw = if figure.is_empty() {
                0.0
            } else {
                p.text_right(&figure, &caption, c.x + c.w, c.y, rh, roles.text_3) + p.sp(space::SM)
            };
            p.text_fit(label, &style, c.x, c.y, rh, (c.w - fw).max(0.0), roles.text);
            let bar_y = c.y + rh;
            let bar_h = p.sp(space::XS);
            if bar_y + bar_h <= c.y + c.h {
                let track = Rect::new(c.x, bar_y, c.w, bar_h);
                p.rounded(track, roles.border, radius::XS);
                if let (Some(cur), Some(t)) = (current, total)
                    && *t > 0
                {
                    let share = (*cur as f32 / *t as f32).clamp(0.0, 1.0);
                    p.rounded(
                        Rect::new(c.x, bar_y, (c.w * share).floor(), bar_h),
                        roles.accent,
                        radius::XS,
                    );
                }
            }
            let by = bar_y + bar_h + p.sp(space::SM);
            if let Some(a) = cancel
                && by + rh <= c.y + c.h
            {
                let stop = (!a.disabled).then(|| Stop::Cancel(id.clone()));
                let label = if a.label.is_empty() {
                    "Cancel"
                } else {
                    a.label.as_str()
                };
                button(p, st, Rect::new(c.x, by, c.w, rh), label, stop);
            }
        }
        Widget::Unsupported { id, kind, summary } => {
            let roles = p.roles();
            p.outline(r, roles.warn.line, radius::SM);
            let pad = p.sp(space::SM);
            let c = Rect::new(
                r.x + pad,
                r.y + pad,
                (r.w - pad * 2.0).max(0.0),
                (r.h - pad * 2.0).max(0.0),
            );
            let lh = p.line(Type::Label).min(c.h);
            let label = p.style(Type::Label);
            let head = if id.is_empty() {
                format!("Unsupported widget: {kind}")
            } else {
                format!("Unsupported widget: {kind} ({id})")
            };
            p.text_fit(&head, &label, c.x, c.y, lh, c.w, roles.warn.fg);
            if !summary.is_empty() && c.h >= lh * 2.0 {
                let body = p.style(Type::Body);
                p.text_fit(
                    summary,
                    &body,
                    c.x,
                    c.y + lh,
                    p.line(Type::Body),
                    c.w,
                    roles.text_2,
                );
            }
        }
    }
}

fn draw_rows(
    p: &mut Painter<'_>,
    st: &mut AppViewState,
    w: &Widget,
    id: &str,
    title: &str,
    r: Rect,
) {
    let stop = Stop::Rows(id.to_owned());
    let focus = focused(st, &stop);
    let mut c = frame(p, r, title, focus);
    let rh = row_h(p);
    let roles = p.roles();
    let style = p.style(Type::Body);
    let (columns, actions) = match w {
        Widget::Table {
            columns, actions, ..
        } => (columns.as_slice(), actions.as_slice()),
        Widget::Tree { actions, .. } => (&[][..], actions.as_slice()),
        _ => (&[][..], &[][..]),
    };
    if !actions.is_empty() && c.h >= rh * 2.0 {
        let y = c.y + c.h - rh;
        action_row(p, st, id, actions, c, y, rh);
        c.h -= rh + p.sp(space::XS);
    }
    // Column x offsets: the plugin's widths where it gave them all, else even.
    let cols: Vec<(f32, f32)> = if columns.is_empty() {
        Vec::new()
    } else {
        let hinted = columns.iter().all(|col| col.width.is_some_and(|w| w > 0));
        let weights: Vec<f32> = columns
            .iter()
            .map(|col| {
                if hinted {
                    f32::from(col.width.unwrap_or(1))
                } else {
                    1.0
                }
            })
            .collect();
        let total: f32 = weights.iter().sum::<f32>().max(1.0);
        let mut x = c.x;
        weights
            .iter()
            .map(|wt| {
                let cw = (c.w * wt / total).floor();
                let at = (x, cw);
                x += cw;
                at
            })
            .collect()
    };
    if !cols.is_empty() && c.h >= rh {
        let label = p.style(Type::Label);
        for (col, (x, cw)) in columns.iter().zip(&cols) {
            p.text_fit(
                &col.label,
                &label,
                *x,
                c.y,
                rh,
                (cw - p.sp(space::SM)).max(0.0),
                roles.text_3,
            );
        }
        p.hline(c.x, c.y + rh, c.w, roles.border);
        c.y += rh;
        c.h -= rh;
    }
    if c.w > 0.0 && c.h >= rh {
        st.painted.insert(stop);
    }
    let rows = st.rows(w);
    if rows.is_empty() {
        if c.h >= rh {
            p.text_fit("Nothing here", &style, c.x, c.y, rh, c.w, roles.text_3);
        }
        return;
    }
    let fit = (c.h / rh).floor().max(0.0) as usize;
    let cursor = st.cursor(id).min(rows.len() - 1);
    st.cursor.insert(id.to_owned(), cursor);
    let start = (cursor + 1).saturating_sub(fit.max(1));
    let selected = st.selected.get(id).cloned().unwrap_or_default();
    let indent = p.sp(space::LG);
    for (i, row) in rows.iter().enumerate().skip(start).take(fit) {
        let y = c.y + (i - start) as f32 * rh;
        let band = Rect::new(c.x, y, c.w, rh);
        if selected.contains(&row.id) {
            p.fill(band, roles.selected);
        }
        if focus && i == cursor {
            p.outline(band, roles.focus_ring, radius::XS);
        }
        let color = if row.disabled {
            roles.text_off
        } else {
            roles.text
        };
        st.push_target(
            band,
            Target::Row {
                widget: id.to_owned(),
                row: row.id.clone(),
            },
        );
        if cols.is_empty() {
            let right = c.x + c.w;
            let mut x = c.x + p.sp(space::XS) + f32::from(row.depth) * indent;
            if let Some(open) = row.branch
                && x < right
            {
                // The disclosure mark and its target stop at the widget's
                // edge, however deep the node is nested.
                let mark = if open { "\u{25be}" } else { "\u{25b8}" };
                let mw = p.text_fit(mark, &style, x, y, rh, right - x, roles.text_2);
                st.push_target(
                    Rect::new(x, y, mw.max(indent).min(right - x), rh),
                    Target::Disclose {
                        widget: id.to_owned(),
                        node: row.id.clone(),
                    },
                );
            }
            if matches!(w, Widget::Tree { .. }) {
                x += indent;
            }
            p.text_fit(
                &row.label,
                &style,
                x,
                y,
                rh,
                (c.x + c.w - x).max(0.0),
                color,
            );
        } else {
            for ((x, cw), cell) in cols.iter().zip(&row.cells) {
                p.text_fit(
                    cell,
                    &style,
                    *x,
                    y,
                    rh,
                    (cw - p.sp(space::SM)).max(0.0),
                    color,
                );
            }
        }
    }
}

fn draw_form(
    p: &mut Painter<'_>,
    st: &mut AppViewState,
    (id, instance): (&str, &str),
    title: &str,
    fields: &[Field],
    submit: &str,
    r: Rect,
) {
    let c = frame(p, r, title, false);
    let rh = row_h(p);
    let roles = p.roles();
    let label = p.style(Type::Label);
    let body = p.style(Type::Body);
    let caption = p.style(Type::Caption);
    let widest = fields
        .iter()
        .map(|f| p.measure(&field_label(f), &label))
        .fold(0.0, f32::max);
    let lw = (widest + p.sp(space::MD)).min(c.w / 2.0);
    let bottom = c.y + c.h;
    let mut y = c.y;
    for f in fields {
        let lines = if f.multiline { 3 } else { 1 };
        let h = rh * lines as f32;
        if y + h > bottom {
            return;
        }
        let stop = Stop::Field(id.to_owned(), f.id.clone());
        let value = st.value_in(id, instance, f);
        let muted = f.disabled || f.read_only;
        let lc = if f.disabled {
            roles.text_off
        } else {
            roles.text_2
        };
        p.text_fit(&field_label(f), &label, c.x, y, rh, lw, lc);
        let bx = c.x + lw;
        let boxr = Rect::new(bx, y, (c.w - lw).max(0.0), h);
        p.rquad(boxr, roles.raised, roles.border, p.hair(), radius::SM);
        if focused(st, &stop) {
            p.focus_ring(boxr, radius::SM);
        }
        let pad = p.sp(space::SM);
        let tw = (boxr.w - pad * 2.0).max(0.0);
        let vc = if f.disabled {
            roles.text_off
        } else if muted {
            roles.text_3
        } else {
            roles.text
        };
        match f.kind {
            FieldKind::Toggle => {
                let on = value == "true";
                let d = p.line(Type::Body).min(rh);
                let check = Rect::new(bx + pad, y + (rh - d) / 2.0, d, d);
                // The box and its word stay inside the field's own box.
                if pad + d <= boxr.w {
                    if on {
                        p.rquad(check, roles.accent, roles.accent, p.hair(), radius::XS);
                    } else {
                        p.outline(check, roles.border, radius::XS);
                    }
                    let word = if on { "On" } else { "Off" };
                    p.text_fit(
                        word,
                        &body,
                        check.x + d + pad,
                        y,
                        rh,
                        (tw - d - pad).max(0.0),
                        vc,
                    );
                }
            }
            FieldKind::Choice => {
                let shown = f
                    .choices
                    .iter()
                    .find(|ch| ch.value == value)
                    .map_or(value.as_str(), |ch| ch.label.as_str());
                let text = format!("\u{25c2} {shown} \u{25b8}");
                p.text_fit(&text, &body, bx + pad, y, rh, tw, vc);
            }
            _ => {
                for (i, line) in value.split('\n').take(lines).enumerate() {
                    p.text_fit(line, &body, bx + pad, y + i as f32 * rh, rh, tw, vc);
                }
            }
        }
        if !f.disabled && !boxr.is_empty() {
            st.painted.insert(stop.clone());
        }
        if !muted {
            st.push_target(boxr, Target::Stop(stop));
        }
        y += h;
        for (note, color) in [(&f.error, roles.error.fg), (&f.helper, roles.text_3)] {
            if !note.is_empty() && y + p.line(Type::Caption) <= bottom {
                let ch = p.line(Type::Caption);
                p.text_fit(note, &caption, bx, y, ch, (c.w - lw).max(0.0), color);
                y += ch;
            }
        }
        y += p.sp(space::XS);
    }
    if y + rh <= bottom {
        let label = if submit.is_empty() { "Submit" } else { submit };
        button(
            p,
            st,
            Rect::new(c.x + lw, y, (c.w - lw).max(0.0), rh),
            label,
            Some(Stop::Submit(id.to_owned())),
        );
    }
}

fn field_label(f: &Field) -> String {
    if f.required {
        format!("{} *", f.label)
    } else {
        f.label.clone()
    }
}

#[cfg(test)]
mod tests;
