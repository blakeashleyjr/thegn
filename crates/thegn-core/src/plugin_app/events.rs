//! Typed app input and local-acceptance results. Display revisions are not mutation locks.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
/// Routing metadata attached to an interaction. The host interprets `target`
/// and checks `precondition` according to the receiving plugin's contract.
pub struct InteractionBinding {
    /// String-valued routing parameters supplied with the interaction.
    #[serde(default)]
    pub target: BTreeMap<String, String>,
    /// Optional plugin-defined condition that must still hold for the interaction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precondition: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
/// Envelope for one event sent to a resident app plugin. Call `validate` before
/// dispatch when constructing an event directly.
pub struct AppEventParams {
    /// Identity of the app surface receiving this event.
    pub surface: String,
    /// Host session associated with the event, or empty when not session-scoped.
    #[serde(default)]
    pub session: String,
    /// State namespace associated with the displayed view.
    #[serde(default)]
    pub state_scope: String,
    /// Revision of the view that produced the event; this is not a mutation lock.
    #[serde(default)]
    pub revision: u64,
    /// Optional focus correlation token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_ticket: Option<String>,
    /// Event-specific payload, flattened into the wire object.
    #[serde(flatten)]
    pub event: AppEvent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
/// An input or lifecycle notification delivered to an app surface.
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum AppEvent {
    /// An action was selected.
    Action(Interaction),
    /// A list, row, or tree item was activated.
    Activate(Interaction),
    /// A form was submitted.
    Submit(Submission),
    /// Editing of a form instance was cancelled.
    Cancel(FormIdentity),
    /// A form's draft values changed.
    Change(FormEdit),
    /// Selection changed in a list, table, or tree.
    Select(Selection),
    /// A key was pressed while the widget had input focus.
    Key(KeyInput),
    /// Text was pasted into a widget.
    Paste {
        /// Target widget identity.
        widget: String,
        /// Pasted text.
        text: String,
    },
    /// The widget's available dimensions changed.
    Resize {
        /// Target widget identity.
        widget: String,
        /// New width in cells.
        width: u16,
        /// New height in cells.
        height: u16,
    },
    /// Focus entered or left the app surface.
    Focus {
        /// Whether the surface now has focus.
        focused: bool,
    },
    /// The app surface became visible or hidden.
    Visibility {
        /// Whether the surface is visible.
        visible: bool,
        /// Whether the surface remains mounted in the background.
        #[serde(default)]
        background: bool,
    },
    /// An app-defined invocation was requested.
    Invoke {
        /// Identity of the requested invocation.
        id: String,
    },
    /// The user changed table sort order.
    Sort {
        /// Target table identity.
        widget: String,
        /// Identity of the sorted column.
        column: String,
        /// Whether sorting is descending.
        descending: bool,
    },
    /// The app surface was closed.
    Closed,
}

impl AppEvent {
    /// Returns whether this event represents a reliable user action rather
    /// than transient input or lifecycle state.
    pub fn reliable(&self) -> bool {
        matches!(
            self,
            Self::Action(_)
                | Self::Activate(_)
                | Self::Submit(_)
                | Self::Cancel(_)
                | Self::Invoke { .. }
                | Self::Sort { .. }
        )
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
/// Identity of a selected action, row, or tree item.
pub struct Interaction {
    /// Identity of the widget receiving the interaction.
    pub widget: String,
    /// Stable action/row/node identity, never a display label.
    pub id: String,
    /// Routing target and optional precondition supplied by the view.
    #[serde(default)]
    pub binding: InteractionBinding,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
/// Identity of a form instance for submit, change, and cancel events.
pub struct FormIdentity {
    /// Identity of the form widget.
    pub widget: String,
    /// Identity distinguishing this instance of the form.
    pub instance: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
/// Values accepted from a form submission.
pub struct Submission {
    /// Identity of the form widget.
    pub widget: String,
    /// Identity distinguishing this instance of the form.
    pub instance: String,
    /// Submitted values keyed by field identity.
    pub values: BTreeMap<String, String>,
    /// Version of the submitted draft.
    pub draft_version: u64,
    /// Routing target and optional precondition for submission.
    #[serde(default)]
    pub binding: InteractionBinding,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
/// Updated draft values from an in-progress form edit.
pub struct FormEdit {
    /// Identity of the form widget.
    pub widget: String,
    /// Identity distinguishing this instance of the form.
    pub instance: String,
    /// Current draft values keyed by field identity.
    pub values: BTreeMap<String, String>,
    /// Version of the updated draft.
    pub draft_version: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
/// Current selected item identities in a list, table, or tree.
pub struct Selection {
    /// Identity of the widget whose selection changed.
    pub widget: String,
    /// Selected item identities.
    pub items: Vec<String>,
    /// Current item identity, when the widget has a current item.
    pub current: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
/// Key input delivered to a focused widget.
pub struct KeyInput {
    /// Identity of the widget receiving the key.
    pub widget: String,
    /// Pressed key.
    pub key: NamedKey,
    /// Modifier keys pressed with the key.
    #[serde(default)]
    pub modifiers: KeyModifiers,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
/// A named key or textual key input.
#[serde(tag = "name", content = "value", rename_all = "snake_case")]
pub enum NamedKey {
    /// A character key, represented by its text.
    Character(String),
    /// Enter key.
    Enter,
    /// Escape key.
    Escape,
    /// Tab key.
    Tab,
    /// Reverse tab key.
    BackTab,
    /// Backspace key.
    Backspace,
    /// Delete key.
    Delete,
    /// Left arrow key.
    Left,
    /// Right arrow key.
    Right,
    /// Up arrow key.
    Up,
    /// Down arrow key.
    Down,
    /// Home key.
    Home,
    /// End key.
    End,
    /// Page up key.
    PageUp,
    /// Page down key.
    PageDown,
    /// Function key numbered from 1 through 35.
    Function(u8),
}

/// Modifier keys held during a key event.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
pub struct KeyModifiers {
    /// Control modifier is pressed.
    pub control: bool,
    /// Alt modifier is pressed.
    pub alt: bool,
    /// Shift modifier is pressed.
    pub shift: bool,
    /// Super modifier is pressed.
    pub super_key: bool,
}

/// Empty successful results acknowledge completed local acceptance. Field
/// errors preserve the caller's submitted snapshot and do not acknowledge a save.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AppEventResult {
    /// Field-specific validation errors keyed by field identity.
    #[serde(default)]
    pub field_errors: BTreeMap<String, String>,
    /// Optional message displayed after local acceptance.
    #[serde(default)]
    pub message: String,
}

impl AppEventParams {
    /// Validates the envelope and event payload before dispatch.
    ///
    /// Rejects invalid identifiers, unsafe or oversized text, excessive form
    /// values or selections, and encoded events at or above one MiB. Returns a
    /// short error message on failure and does not modify the event.
    pub fn validate(&self) -> Result<(), String> {
        if !super::valid_id(&self.surface)
            || self.session.len() > 256
            || self.session.chars().any(char::is_control)
            || self.state_scope.len() > 256
            || self.state_scope.chars().any(char::is_control)
            || self
                .focus_ticket
                .as_ref()
                .is_some_and(|s| s.is_empty() || s.len() > 256 || s.chars().any(char::is_control))
        {
            return Err("invalid event envelope".into());
        }
        let valid_values = |values: &BTreeMap<String, String>| {
            values.len() <= 64
                && values
                    .iter()
                    .all(|(k, v)| super::valid_id(k) && v.len() <= 32 * 1024 && super::safe_text(v))
        };
        let valid_instance = |widget: &str, instance: &str| {
            super::valid_id(widget)
                && instance.len() <= 256
                && !instance.chars().any(char::is_control)
        };
        let ok = match &self.event {
            AppEvent::Action(i) | AppEvent::Activate(i) => {
                super::valid_id(&i.widget)
                    && super::valid_id(&i.id)
                    && super::valid_binding(&i.binding)
            }
            AppEvent::Submit(s) => {
                valid_instance(&s.widget, &s.instance)
                    && valid_values(&s.values)
                    && super::valid_binding(&s.binding)
            }
            AppEvent::Change(s) => {
                valid_instance(&s.widget, &s.instance) && valid_values(&s.values)
            }
            AppEvent::Cancel(s) => valid_instance(&s.widget, &s.instance),
            AppEvent::Select(s) => {
                let mut ids = std::collections::HashSet::new();
                super::valid_id(&s.widget)
                    && s.items.len() <= 4096
                    && s.items
                        .iter()
                        .all(|id| super::valid_id(id) && ids.insert(id))
                    && s.current.as_ref().is_none_or(|id| super::valid_id(id))
            }
            AppEvent::Key(k) => {
                super::valid_id(&k.widget)
                    && match &k.key {
                        NamedKey::Character(c) => {
                            c.len() <= 64 && !c.is_empty() && !c.chars().any(char::is_control)
                        }
                        NamedKey::Function(n) => (1..=35).contains(n),
                        _ => true,
                    }
            }
            AppEvent::Paste { widget, text } => {
                super::valid_id(widget) && text.len() <= 32 * 1024 && super::safe_text(text)
            }
            AppEvent::Resize { widget, .. } => super::valid_id(widget),
            AppEvent::Invoke { id } => super::valid_id(id),
            AppEvent::Sort { widget, column, .. } => {
                super::valid_id(widget) && super::valid_id(column)
            }
            _ => true,
        };
        if !ok {
            return Err("invalid app event data".into());
        }
        // Input already crosses a bounded transport. This second aggregate
        // check also protects SDK users dispatching constructed events directly.
        if encoded_len_reaches(self, MAX_EVENT_BYTES).map_err(|_| "cannot encode app event")? {
            return Err("app event exceeds encoded budget".into());
        }
        Ok(())
    }
}

/// Encoded size at which `AppEventParams::validate` refuses an event.
const MAX_EVENT_BYTES: usize = 1024 * 1024;

/// Whether `value`'s JSON encoding is at least `limit` bytes long.
///
/// The encoding is counted, not buffered, and serialization stops as soon as
/// the count reaches `limit`, so an oversized event costs at most `limit`
/// bytes of encoding work and no allocation for its text.
fn encoded_len_reaches<T: Serialize + ?Sized>(
    value: &T,
    limit: usize,
) -> Result<bool, serde_json::Error> {
    struct Counter {
        len: usize,
        limit: usize,
    }
    impl std::io::Write for Counter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.len = self.len.saturating_add(buf.len());
            if self.len >= self.limit {
                return Err(std::io::Error::other("encoded budget reached"));
            }
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter { len: 0, limit };
    match serde_json::to_writer(&mut counter, value) {
        Ok(()) => Ok(false),
        Err(_) if counter.len >= counter.limit => Ok(true),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// A sequence of 1 KiB strings that counts how many it was asked to encode.
    struct Chunks<'a> {
        count: usize,
        encoded: &'a Cell<usize>,
    }

    impl Serialize for Chunks<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            use serde::ser::SerializeSeq as _;
            let chunk = "x".repeat(1024);
            let mut seq = serializer.serialize_seq(Some(self.count))?;
            for _ in 0..self.count {
                self.encoded.set(self.encoded.get() + 1);
                seq.serialize_element(&chunk)?;
            }
            seq.end()
        }
    }

    #[test]
    fn encoded_size_check_stops_at_the_limit() {
        let encoded = Cell::new(0);
        let value = Chunks {
            count: 1000,
            encoded: &encoded,
        };
        assert!(encoded_len_reaches(&value, 10 * 1024).expect("countable"));
        // Buffering the whole encoding would serialize all 1000 chunks.
        assert!(encoded.get() <= 11, "{} chunks encoded", encoded.get());
    }

    #[test]
    fn encoded_size_check_matches_the_buffered_length_at_the_boundary() {
        let event = AppEventParams {
            surface: "surface".into(),
            session: String::new(),
            state_scope: String::new(),
            revision: 1,
            focus_ticket: None,
            event: AppEvent::Paste {
                widget: "w".into(),
                text: "p".repeat(4096),
            },
        };
        let len = serde_json::to_vec(&event).expect("encode").len();
        for limit in [1, len - 1, len] {
            assert!(
                encoded_len_reaches(&event, limit).expect("encode"),
                "{limit}"
            );
        }
        for limit in [len + 1, len * 2] {
            assert!(
                !encoded_len_reaches(&event, limit).expect("encode"),
                "{limit}"
            );
        }
    }

    #[test]
    fn oversized_change_event_is_refused_without_buffering_it() {
        // 64 values of 32 KiB each pass the per-value bounds but encode to
        // about 2 MiB, past the aggregate budget.
        let values = (0..64)
            .map(|n| (format!("f{n}"), "v".repeat(32 * 1024)))
            .collect();
        let mut event = AppEventParams {
            surface: "surface".into(),
            session: String::new(),
            state_scope: String::new(),
            revision: 1,
            focus_ticket: None,
            event: AppEvent::Change(FormEdit {
                widget: "form".into(),
                instance: String::new(),
                values,
                draft_version: 1,
            }),
        };
        assert_eq!(
            event.validate().unwrap_err(),
            "app event exceeds encoded budget"
        );
        if let AppEvent::Change(edit) = &mut event.event {
            edit.values.retain(|key, _| key.len() == 2);
        }
        assert!(event.validate().is_ok());
    }
}
