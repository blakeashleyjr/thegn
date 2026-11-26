//! Browser adapter. It mirrors a changed neutral tree into a visually hidden
//! subtree and reports activation through the winit event proxy.

use std::{cell::Cell, rc::Rc};
use wasm_bindgen::{JsCast, closure::Closure};
use web_sys::{Document, Event, HtmlElement, KeyboardEvent, Node};
use winit::event_loop::EventLoopProxy;

use super::{Node as A11yNode, NodeId, Role, Tree, TreeDiff};
use crate::shell::UserEvent;

pub struct WebA11y {
    document: Document,
    root: HtmlElement,
    listeners: Vec<Closure<dyn FnMut(Event)>>,
    _persistent_listeners: Vec<Closure<dyn FnMut(Event)>>,
    focus_listener: Option<Closure<dyn FnMut(Event)>>,
    restoring_focus: Rc<Cell<bool>>,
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
        let mut persistent_listeners = Vec::new();
        // Winit's `prevent_default(false)` is needed for browser Tab traversal,
        // but it also exposes the canvas context menu and (see `keydown`
        // below) every key's browser default. Keep those owned by the
        // application.
        if let Some(canvas) = document.query_selector("canvas")? {
            let context_menu = Closure::<dyn FnMut(Event)>::new(|event: Event| {
                event.prevent_default();
            });
            canvas.add_event_listener_with_callback(
                "contextmenu",
                context_menu.as_ref().unchecked_ref(),
            )?;
            // The canvas outlives this adapter; retain the callback with the
            // other DOM listeners.
            persistent_listeners.push(context_menu);
            // Winit is told not to suppress browser defaults (so Tab can leave
            // the canvas for the accessibility mirror), which would otherwise
            // hand every other key to the browser: Ctrl+R would reload the page
            // and drop the session. Suppress all of them except Tab/Shift+Tab.
            let keydown = Closure::<dyn FnMut(Event)>::new(|event: Event| {
                if let Some(key) = event.dyn_ref::<KeyboardEvent>()
                    && !super::browser_default_allowed(
                        &key.key(),
                        key.ctrl_key(),
                        key.alt_key(),
                        key.meta_key(),
                    )
                {
                    event.prevent_default();
                }
            });
            canvas.add_event_listener_with_callback(
                "keydown",
                keydown.as_ref().unchecked_ref(),
            )?;
            persistent_listeners.push(keydown);
        }
        Ok(Self {
            document,
            root,
            listeners: Vec::new(),
            _persistent_listeners: persistent_listeners,
            focus_listener: None,
            restoring_focus: Rc::new(Cell::new(false)),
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
        if let Some(listener) = self.focus_listener.take() {
            self.document.remove_event_listener_with_callback(
                "focusin",
                listener.as_ref().unchecked_ref(),
            )?;
        }
        // Keep the browser's real focus on the same stable model node while
        // replacing the mirror after a redraw. Without this, DOM focus falls
        // back to the document body on every tree update.
        let focused_id = self
            .document
            .active_element()
            .and_then(|element| element.get_attribute("data-thegn-node"));
        while let Some(child) = self.root.first_child() {
            self.root.remove_child(&child)?;
        }
        self.listeners.clear();
        let mut pending = vec![(tree.root(), false)];
        let mut tree_element = None;
        let mut selected_row = None;
        while let Some((id, in_sidebar_tree)) = pending.pop() {
            let Some(node) = tree.get(id) else { continue };
            let element = self.make_node(node, proxy.clone(), in_sidebar_tree)?;
            if node.role == Role::Tree {
                tree_element = Some(element.clone());
            }
            if node.role == Role::TreeItem && node.states.selected {
                selected_row = Some(element.id());
            }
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
            pending.extend(
                tree.children_of(id)
                    .into_iter()
                    .rev()
                    .map(|child| (child.id, in_sidebar_tree || node.role == Role::Tree)),
            );
        }
        if let (Some(tree), Some(selected_row)) = (tree_element, selected_row) {
            tree.set_attribute("aria-activedescendant", &selected_row)?;
        }
        if let Some(canvas) = self.document.query_selector("canvas")? {
            if tree
                .nodes()
                .any(|node| node.role == Role::Log && node.states.focused)
            {
                canvas.set_attribute("data-focused", "true")?;
            } else {
                canvas.remove_attribute("data-focused")?;
            }
        }
        if let Some(id) = focused_id
            && let Some(element) = self.document.get_element_by_id(&id)
        {
            self.restoring_focus.set(true);
            // best-effort: focus is a hint; a node that is not focusable leaves focus where it is.
            let _ = element.dyn_ref::<HtmlElement>().map(HtmlElement::focus);
            self.restoring_focus.set(false);
        }
        let restoring = Rc::clone(&self.restoring_focus);
        let proxy_for_focus = proxy.clone();
        let focus = Closure::<dyn FnMut(Event)>::new(move |event: Event| {
            if restoring.get() {
                return;
            }
            let Some(target) = event
                .target()
                .and_then(|target| target.dyn_into::<web_sys::Element>().ok())
            else {
                return;
            };
            let destination = if target.closest("[role=tree]").ok().flatten().is_some() {
                Some(UserEvent::A11yFocusSidebar)
            } else if target.tag_name().eq_ignore_ascii_case("canvas")
                || target.get_attribute("data-thegn-node").is_some()
            {
                Some(UserEvent::A11yFocusCenter)
            } else {
                None
            };
            if let Some(destination) = destination
                && proxy_for_focus.send_event(destination).is_err()
            {
                log::debug!("accessibility focus event dropped after shell shutdown");
            }
        });
        self.document
            .add_event_listener_with_callback("focusin", focus.as_ref().unchecked_ref())?;
        self.focus_listener = Some(focus);
        Ok(true)
    }

    fn make_node(
        &mut self,
        node: &A11yNode,
        proxy: EventLoopProxy<UserEvent>,
        in_sidebar_tree: bool,
    ) -> Result<HtmlElement, wasm_bindgen::JsValue> {
        let element = self
            .document
            .create_element("div")?
            .dyn_into::<HtmlElement>()?;
        element.set_id(&format!("thegn-a11y-{}", node.id.0));
        element.set_attribute("data-thegn-node", &format!("thegn-a11y-{}", node.id.0))?;
        element.set_attribute("role", role_name(node.role))?;
        element.set_attribute("aria-label", &node.name)?;
        element.set_attribute(
            "tabindex",
            if node.role == Role::Tree
                || (node.action.is_some() && node.role != Role::TreeItem && !in_sidebar_tree)
            {
                "0"
            } else if node.states.focused && !in_sidebar_tree {
                "0"
            } else {
                "-1"
            },
        )?;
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
        if node.action.is_some() || node.role == Role::Tree || node.states.focused {
            let id = node.id;
            let actionable = node.action.is_some();
            let callback = Closure::<dyn FnMut(Event)>::new(move |event: Event| {
                let keyboard = event.dyn_ref::<KeyboardEvent>();
                let key = keyboard.map(KeyboardEvent::key);
                let enter = key.as_deref() == Some("Enter");
                let arrow = matches!(key.as_deref(), Some("ArrowUp" | "ArrowDown"));
                if event.type_() == "click" && actionable {
                    let target = event
                        .target()
                        .and_then(|target| target.dyn_into::<web_sys::Element>().ok());
                    // A nested row action belongs to the clicked node only;
                    // do not let it activate actionable ancestors as well.
                    event.prevent_default();
                    event.stop_propagation();
                    if proxy.send_event(UserEvent::A11yActivate(id)).is_err() {
                        log::debug!("accessibility activation dropped after shell shutdown");
                    }
                    if let Some(target) = target
                        && ((node_role_is_tree_item(&target)
                            && target
                                .get_attribute("aria-label")
                                .is_some_and(|name| name.starts_with("Session ")))
                            || (target.get_attribute("role").as_deref() == Some("button")
                                && target.closest("[role=tree]").ok().flatten().is_some()))
                    {
                        if let Some(canvas) = target
                            .owner_document()
                            .and_then(|doc| doc.query_selector("canvas").ok().flatten())
                        {
                            // best-effort: focus is a hint; a node that is not focusable leaves focus where it is.
                            let _ = canvas.dyn_ref::<HtmlElement>().map(HtmlElement::focus);
                        }
                    }
                    return;
                }
                if event.type_() == "keydown" {
                    let target = event
                        .target()
                        .and_then(|target| target.dyn_into::<web_sys::Element>().ok());
                    let tree = target
                        .as_ref()
                        .and_then(|target| target.closest("[role=tree]").ok().flatten());
                    let Some(target) = target else {
                        return;
                    };
                    if key.as_deref() == Some("ArrowRight")
                        && target.get_attribute("role").as_deref() == Some("tree")
                    {
                        if let Ok(Some(action)) = target
                            .query_selector("[role=treeitem][aria-selected=true] > [role=button]")
                        {
                            event.prevent_default();
                            event.stop_propagation();
                            // best-effort: focus is a hint; a node that is not focusable leaves focus where it is.
                            let _ = action.dyn_ref::<HtmlElement>().map(HtmlElement::focus);
                        } else {
                            event.prevent_default();
                            event.stop_propagation();
                        }
                        return;
                    }
                    if key.as_deref() == Some("ArrowLeft")
                        && target.get_attribute("role").as_deref() == Some("button")
                        && tree.is_some()
                    {
                        event.prevent_default();
                        event.stop_propagation();
                        if let Some(tree) = tree {
                            // best-effort: focus is a hint; a node that is not focusable leaves focus where it is.
                            let _ = tree.dyn_ref::<HtmlElement>().map(HtmlElement::focus);
                        }
                        return;
                    }
                    if arrow {
                        // Arrow behavior belongs only to the sidebar tree;
                        // other controls retain their normal key behavior.
                        let Some(_tree) = tree else { return };
                        event.prevent_default();
                        event.stop_propagation();
                        let movement = if key.as_deref() == Some("ArrowDown") {
                            crate::actions::SidebarKey::Down
                        } else {
                            crate::actions::SidebarKey::Up
                        };
                        if proxy
                            .send_event(UserEvent::A11ySidebarMove(movement))
                            .is_err()
                        {
                            log::debug!("accessibility navigation dropped after shell shutdown");
                        }
                    } else if enter
                        && (actionable || target.get_attribute("role").as_deref() == Some("tree"))
                    {
                        event.prevent_default();
                        event.stop_propagation();
                        let activation = if actionable {
                            Some(id)
                        } else {
                            target
                                .query_selector("[role=treeitem][aria-selected=true]")
                                .ok()
                                .flatten()
                                .and_then(|row| row.get_attribute("data-thegn-node"))
                                .and_then(|id| id.strip_prefix("thegn-a11y-")?.parse::<u64>().ok())
                                .map(NodeId)
                        };
                        if activation.is_some_and(|id| {
                            proxy.send_event(UserEvent::A11yActivate(id)).is_err()
                        }) {
                            log::debug!("accessibility activation dropped after shell shutdown");
                        }
                        // Attaching a session changes the app's focus to the
                        // center. Move browser focus there as well; expanding
                        // project/worktree rows keeps focus in the tree.
                        if target.get_attribute("role").as_deref() == Some("tree")
                            && target
                                .query_selector("[role=treeitem][aria-selected=true]")
                                .ok()
                                .flatten()
                                .and_then(|row| row.get_attribute("aria-label"))
                                .is_some_and(|name| name.starts_with("Session "))
                            && let Some(canvas) = target
                                .owner_document()
                                .and_then(|doc| doc.query_selector("canvas").ok().flatten())
                        {
                            // best-effort: focus is a hint; a node that is not focusable leaves focus where it is.
                            let _ = canvas.dyn_ref::<HtmlElement>().map(HtmlElement::focus);
                        }
                    }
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

fn node_role_is_tree_item(element: &web_sys::Element) -> bool {
    element.get_attribute("role").as_deref() == Some("treeitem")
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
