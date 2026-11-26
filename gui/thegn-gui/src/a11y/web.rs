//! Browser adapter. It mirrors a changed neutral tree into a visually hidden
//! subtree and reports activation through the winit event proxy.

use wasm_bindgen::{JsCast, closure::Closure};
use web_sys::{Document, Event, HtmlElement, KeyboardEvent, Node};
use winit::event_loop::EventLoopProxy;

use super::{Node as A11yNode, NodeId, Role, Tree, TreeDiff};
use crate::shell::UserEvent;

pub struct WebA11y {
    document: Document,
    root: HtmlElement,
    listeners: Vec<Closure<dyn FnMut(Event)>>,
}

impl WebA11y {
    pub fn new(document: Document) -> Result<Self, wasm_bindgen::JsValue> {
        let root = document.create_element("div")?.dyn_into::<HtmlElement>()?;
        root.set_id("thegn-a11y-tree");
        root.set_attribute("aria-label", "thegn application")?;
        root.set_attribute("data-thegn-a11y-root", "true")?;
        let style = root.style();
        // best-effort: inaccessible CSS support must not prevent app startup.
        if let Err(error) = style.set_property("position", "absolute") {
            web_sys::console::debug_1(&error);
        }
        // best-effort: inaccessible CSS support must not prevent app startup.
        if let Err(error) = style.set_property("width", "1px") {
            web_sys::console::debug_1(&error);
        }
        // best-effort: inaccessible CSS support must not prevent app startup.
        if let Err(error) = style.set_property("height", "1px") {
            web_sys::console::debug_1(&error);
        }
        // best-effort: inaccessible CSS support must not prevent app startup.
        if let Err(error) = style.set_property("overflow", "hidden") {
            web_sys::console::debug_1(&error);
        }
        // best-effort: inaccessible CSS support must not prevent app startup.
        if let Err(error) = style.set_property("clip-path", "inset(50%)") {
            web_sys::console::debug_1(&error);
        }
        // best-effort: inaccessible CSS support must not prevent app startup.
        if let Err(error) = style.set_property("white-space", "nowrap") {
            web_sys::console::debug_1(&error);
        }
        document
            .body()
            .ok_or_else(|| wasm_bindgen::JsValue::from_str("document has no body"))?
            .append_child(&root)?;
        Ok(Self {
            document,
            root,
            listeners: Vec::new(),
        })
    }

    /// Rebuilds the DOM mirror only when the model diff contains changes.
    pub fn update(
        &mut self,
        tree: &Tree,
        diff: &TreeDiff,
        proxy: EventLoopProxy<UserEvent>,
    ) -> Result<bool, wasm_bindgen::JsValue> {
        if diff.is_empty {
            return Ok(false);
        }
        while let Some(child) = self.root.first_child() {
            self.root.remove_child(&child)?;
        }
        self.listeners.clear();
        let mut pending = vec![tree.root()];
        while let Some(id) = pending.pop() {
            let Some(node) = tree.get(id) else { continue };
            let element = self.make_node(node, proxy.clone())?;
            let parent = match node.parent {
                Some(parent) => self
                    .document
                    .get_element_by_id(&format!("thegn-a11y-{}", parent.0))
                    .ok_or_else(|| {
                        wasm_bindgen::JsValue::from_str("missing accessibility parent")
                    })?,
                None => self
                    .root
                    .clone()
                    .unchecked_into::<Node>()
                    .dyn_into::<web_sys::Element>()?,
            };
            parent.append_child(&element)?;
            pending.extend(tree.children_of(id).into_iter().rev().map(|child| child.id));
        }
        Ok(true)
    }

    fn make_node(
        &mut self,
        node: &A11yNode,
        proxy: EventLoopProxy<UserEvent>,
    ) -> Result<HtmlElement, wasm_bindgen::JsValue> {
        let element = self
            .document
            .create_element("div")?
            .dyn_into::<HtmlElement>()?;
        element.set_id(&format!("thegn-a11y-{}", node.id.0));
        element.set_attribute("role", role_name(node.role))?;
        element.set_attribute("aria-label", &node.name)?;
        element.set_attribute("tabindex", if node.action.is_some() { "0" } else { "-1" })?;
        if let Some(value) = &node.value {
            element.set_text_content(Some(value));
        }
        if node.states.focused {
            element.set_attribute("data-focused", "true")?;
        }
        if node.states.selected {
            element.set_attribute("aria-selected", "true")?;
        }
        if let Some(expanded) = node.states.expanded {
            element.set_attribute("aria-expanded", if expanded { "true" } else { "false" })?;
        }
        if node.states.disabled {
            element.set_attribute("aria-disabled", "true")?;
        }
        if let Some(checked) = node.states.checked {
            element.set_attribute("aria-checked", if checked { "true" } else { "false" })?;
        }
        if node.states.modal {
            element.set_attribute("aria-modal", "true")?;
        }
        if let Some(description) = &node.description {
            element.set_attribute("aria-description", description)?;
        }
        if node.role == Role::Log {
            element.set_attribute("aria-live", "off")?;
        }
        if node.states.live || node.role == Role::Status {
            element.set_attribute("aria-live", "polite")?;
        }
        if node.action.is_some() {
            let id = node.id;
            let callback = Closure::<dyn FnMut(Event)>::new(move |event: Event| {
                let keyboard = event.dyn_ref::<KeyboardEvent>();
                let enter = keyboard.is_some_and(|key| key.key() == "Enter");
                let activate = event.type_() == "click" || enter;
                if enter {
                    event.prevent_default();
                }
                event.stop_propagation();
                if activate && proxy.send_event(UserEvent::A11yActivate(id)).is_err() {
                    log::debug!("accessibility activation dropped after shell shutdown");
                }
            });
            element.add_event_listener_with_callback("click", callback.as_ref().unchecked_ref())?;
            element
                .add_event_listener_with_callback("keydown", callback.as_ref().unchecked_ref())?;
            self.listeners.push(callback);
        }
        Ok(element)
    }
}

fn role_name(role: Role) -> &'static str {
    match role {
        Role::Window => "application",
        Role::Group => "group",
        Role::Tree => "tree",
        Role::Button => "button",
        Role::TreeItem => "treeitem",
        Role::TabList => "tablist",
        Role::Tab => "tab",
        Role::Text => "text",
        Role::ComboBox => "combobox",
        Role::ListBox => "listbox",
        Role::ListBoxOption => "option",
        Role::Menu => "menu",
        Role::Dialog => "dialog",
        Role::MenuItem => "menuitem",
        Role::TextField => "textbox",
        Role::Status => "status",
        Role::Log => "log",
        Role::Splitter => "separator",
        Role::Switch => "switch",
        Role::Link => "link",
    }
}

impl From<NodeId> for UserEvent {
    fn from(id: NodeId) -> Self {
        Self::A11yActivate(id)
    }
}
