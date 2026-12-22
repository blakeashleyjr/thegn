//! DOM bridge for browser and mobile IME composition. Winit's web backend
//! does not implement its native IME cursor-area API, so keep a real editable
//! element at the app's current text caret and forward composition events to
//! the normal app input path.

use std::cell::Cell;
use std::rc::Rc;
use wasm_bindgen::{JsCast, closure::Closure};
use web_sys::{
    CompositionEvent, Event, HtmlCanvasElement, HtmlTextAreaElement, InputEvent, KeyboardEvent,
    KeyboardEventInit, PointerEvent,
};
use winit::event_loop::EventLoopProxy;

use crate::app::input::ImeTarget;
use crate::shell::UserEvent;

pub(crate) struct HiddenInput {
    element: HtmlTextAreaElement,
    proxy: EventLoopProxy<UserEvent>,
    _start: Closure<dyn FnMut(CompositionEvent)>,
    _update: Closure<dyn FnMut(CompositionEvent)>,
    _end: Closure<dyn FnMut(CompositionEvent)>,
    _input: Closure<dyn FnMut(Event)>,
    _blur: Closure<dyn FnMut(Event)>,
    _focus: Closure<dyn FnMut(Event)>,
    _visibility: Closure<dyn FnMut(Event)>,
    _tap: Closure<dyn FnMut(Event)>,
    _keydown: Closure<dyn FnMut(KeyboardEvent)>,
    _keyup: Closure<dyn FnMut(KeyboardEvent)>,
    tap_allowed: Rc<Cell<bool>>,
    session: Rc<Cell<u64>>,
    target: Cell<Option<ImeTarget>>,
    composing: Rc<Cell<bool>>,
    composition_session: Rc<Cell<Option<u64>>>,
    accepting: Rc<Cell<bool>>,
    active: Cell<bool>,
}

impl HiddenInput {
    pub(crate) fn new(proxy: EventLoopProxy<UserEvent>) -> Result<Self, wasm_bindgen::JsValue> {
        let document = web_sys::window()
            .and_then(|window| window.document())
            .ok_or_else(|| wasm_bindgen::JsValue::from_str("browser document is unavailable"))?;
        let element: HtmlTextAreaElement = document.create_element("textarea")?.dyn_into()?;
        element.set_attribute("aria-label", "Terminal text input")?;
        element.set_attribute("autocapitalize", "off")?;
        element.set_attribute("autocomplete", "off")?;
        element.set_attribute("autocorrect", "off")?;
        element.set_attribute("spellcheck", "false")?;
        element.set_attribute("inputmode", "text")?;
        element.set_attribute("data-thegn-ime", "")?;
        element.set_attribute("rows", "1")?;
        element.style().set_property("position", "fixed")?;
        element.style().set_property("z-index", "2")?;
        element.style().set_property("opacity", "0.01")?;
        element.style().set_property("color", "transparent")?;
        element.style().set_property("background", "transparent")?;
        element.style().set_property("border", "0")?;
        element.style().set_property("padding", "0")?;
        element.style().set_property("margin", "0")?;
        element.style().set_property("resize", "none")?;
        element.style().set_property("overflow", "hidden")?;
        element.style().set_property("font-size", "16px")?;
        element.style().set_property("line-height", "1")?;
        element.style().set_property("caret-color", "transparent")?;
        element.style().set_property("user-select", "none")?;
        element.style().set_property("pointer-events", "none")?;
        element
            .style()
            .set_property("-webkit-user-select", "none")?;
        document
            .body()
            .ok_or_else(|| wasm_bindgen::JsValue::from_str("browser document body is unavailable"))?
            .append_child(&element)?;

        let session = Rc::new(Cell::new(0));
        let composing = Rc::new(Cell::new(false));
        let composition_session = Rc::new(Cell::new(None));
        let accepting = Rc::new(Cell::new(false));
        let tap_allowed = Rc::new(Cell::new(false));
        let start_proxy = proxy.clone();
        let start_session = session.clone();
        let start_composing = composing.clone();
        let start_composition_session = composition_session.clone();
        let start_accepting = accepting.clone();
        let start = Closure::wrap(Box::new(move |_event: CompositionEvent| {
            if !start_accepting.get() {
                return;
            }
            start_composing.set(true);
            start_composition_session.set(Some(start_session.get()));
            if let Some(event) = composition_start(start_session.get(), start_accepting.get()) {
                let _ = start_proxy.send_event(event);
            }
        }) as Box<dyn FnMut(_)>);
        element
            .add_event_listener_with_callback("compositionstart", start.as_ref().unchecked_ref())?;

        let update_proxy = proxy.clone();
        let update_session = session.clone();
        let update_composing = composing.clone();
        let update_composition_session = composition_session.clone();
        let update_session_generation = session.clone();
        let update_accepting = accepting.clone();
        let update = Closure::wrap(Box::new(move |event: CompositionEvent| {
            if update_composing.get()
                && update_accepting.get()
                && update_composition_session.get() == Some(update_session_generation.get())
            {
                if let Some(preedit) = composition_update(
                    update_session.get(),
                    update_composition_session.get(),
                    update_accepting.get(),
                    event.data().unwrap_or_default(),
                ) {
                    let _ = update_proxy.send_event(preedit);
                }
            }
        }) as Box<dyn FnMut(_)>);
        element.add_event_listener_with_callback(
            "compositionupdate",
            update.as_ref().unchecked_ref(),
        )?;

        let end_element = element.clone();
        let end_session = session.clone();
        let end_composing = composing.clone();
        let end_composition_session = composition_session.clone();
        let end_session_generation = session.clone();
        let end_proxy = proxy.clone();
        let end_accepting = accepting.clone();
        let end = Closure::wrap(Box::new(move |event: CompositionEvent| {
            let active_session = end_composition_session.take();
            if take_composition(&end_composing)
                && active_session == Some(end_session_generation.get())
            {
                if let Some(result) = composition_end(
                    end_session.get(),
                    end_accepting.get(),
                    event.data().unwrap_or_default(),
                ) {
                    let _ = end_proxy.send_event(result);
                }
            }
            reset_input(&end_element);
        }) as Box<dyn FnMut(_)>);
        element.add_event_listener_with_callback("compositionend", end.as_ref().unchecked_ref())?;

        // Some mobile keyboards commit an edit through `input` without a
        // usable key event or a compositionend event. Composition updates are
        // left to the composition handlers; this path owns only plain edits.
        let input_element = element.clone();
        let input_session = session.clone();
        let input_composing = composing.clone();
        let input_accepting = accepting.clone();
        let input_proxy = proxy.clone();
        let input = Closure::wrap(Box::new(move |event: Event| {
            let composition_input = event
                .dyn_ref::<InputEvent>()
                .is_some_and(is_composition_input);
            // The browser owns the textarea's live preedit value. Clearing it
            // on the `input` events paired with composition updates makes
            // multi-step IMEs lose their marked text before the next update.
            // `compositionend` (or a real target/visibility change) resets it.
            if input_composing.get() {
                return;
            }
            if discard_orphaned_composition_input(input_composing.get(), composition_input) {
                reset_input(&input_element);
                return;
            }
            let text = input_element.value();
            let had_text = !text.is_empty();
            let commit = input_commit(
                input_composing.get(),
                composition_input,
                input_accepting.get(),
                text,
                input_session.get(),
            );
            if let Some(commit) = commit {
                reset_input(&input_element);
                let _ = input_proxy.send_event(commit);
            } else {
                if had_text {
                    reset_input(&input_element);
                }
                return;
            }
        }) as Box<dyn FnMut(_)>);
        element.add_event_listener_with_callback("input", input.as_ref().unchecked_ref())?;

        let blur_element = element.clone();
        let blur_session = session.clone();
        let blur_composing = composing.clone();
        let blur_composition_session = composition_session.clone();
        let blur_accepting = accepting.clone();
        let blur_proxy = proxy.clone();
        let blur = Closure::wrap(Box::new(move |_event: Event| {
            let next = advance_session(&blur_session);
            blur_composing.set(false);
            blur_composition_session.set(None);
            blur_accepting.set(false);
            let _ = blur_proxy.send_event(UserEvent::ImeCancel { session: next });
            reset_input(&blur_element);
        }) as Box<dyn FnMut(_)>);
        element.add_event_listener_with_callback("blur", blur.as_ref().unchecked_ref())?;

        // Browsers may blur the hidden input when the window loses focus and
        // restore focus to that same element when the window becomes active
        // again. Re-enable delivery only when the current pane still accepts
        // input; a stale target cannot be revived by a focus event.
        let focus_accepting = accepting.clone();
        let focus_tap_allowed = tap_allowed.clone();
        let focus = Closure::wrap(Box::new(move |_event: Event| {
            focus_accepting.set(allow_focus(focus_tap_allowed.get()));
        }) as Box<dyn FnMut(_)>);
        element.add_event_listener_with_callback("focus", focus.as_ref().unchecked_ref())?;

        let visibility_session = session.clone();
        let visibility_composing = composing.clone();
        let visibility_composition_session = composition_session.clone();
        let visibility_accepting = accepting.clone();
        let visibility_element = element.clone();
        let visibility_tap_allowed = tap_allowed.clone();
        let visibility_focus_element = element.clone();
        let visibility_proxy = proxy.clone();
        let visibility = Closure::wrap(Box::new(move |_event: Event| {
            let Some(document) = web_sys::window().and_then(|window| window.document()) else {
                return;
            };
            if document.visibility_state() == web_sys::VisibilityState::Visible {
                let focused = document.active_element().is_some_and(|active| {
                    active.is_same_node(Some(
                        visibility_focus_element.unchecked_ref::<web_sys::Node>(),
                    ))
                });
                if focused && visibility_tap_allowed.get() {
                    visibility_accepting.set(true);
                }
                return;
            }
            let next = advance_session(&visibility_session);
            visibility_composing.set(false);
            visibility_composition_session.set(None);
            visibility_accepting.set(false);
            let _ = visibility_proxy.send_event(UserEvent::ImeCancel { session: next });
            reset_input(&visibility_element);
        }) as Box<dyn FnMut(_)>);
        document.add_event_listener_with_callback(
            "visibilitychange",
            visibility.as_ref().unchecked_ref(),
        )?;

        // Pointer activation must focus synchronously inside the browser's
        // user gesture so mobile browsers are allowed to open the soft keyboard.
        // Forward non-composition keys to the canvas' winit handlers. The input
        // stays a body child because canvas fallback descendants aren't rendered.
        let tap_element = element.clone();
        let tap_enabled = tap_allowed.clone();
        let tap_accepting = accepting.clone();
        let tap = Closure::wrap(Box::new(move |event: Event| {
            // Touch input is focused only after the app's touch recognizer
            // accepts a tap. Focusing on pointerdown opens the keyboard for
            // scrolls and pinches, and can use the text target from before
            // the tap was resolved.
            let is_touch = event
                .dyn_ref::<PointerEvent>()
                .is_some_and(|event| event.pointer_type() == "touch");
            if !is_touch && tap_enabled.get() {
                tap_accepting.set(true);
                let _ = tap_element.focus();
            }
        }) as Box<dyn FnMut(_)>);

        let keydown_element = element.clone();
        let keydown = Closure::wrap(Box::new(move |event: KeyboardEvent| {
            forward_key(&keydown_element, &event);
        }) as Box<dyn FnMut(_)>);
        element.add_event_listener_with_callback("keydown", keydown.as_ref().unchecked_ref())?;

        let keyup_element = element.clone();
        let keyup = Closure::wrap(Box::new(move |event: KeyboardEvent| {
            forward_key(&keyup_element, &event);
        }) as Box<dyn FnMut(_)>);
        element.add_event_listener_with_callback("keyup", keyup.as_ref().unchecked_ref())?;

        Ok(Self {
            element,
            proxy,
            _start: start,
            _update: update,
            _end: end,
            _input: input,
            _blur: blur,
            _focus: focus,
            _visibility: visibility,
            _tap: tap,
            _keydown: keydown,
            _keyup: keyup,
            tap_allowed,
            session,
            target: Cell::new(None),
            composing,
            composition_session,
            accepting,
            active: Cell::new(false),
        })
    }

    pub(crate) fn attach_to_canvas(&self, canvas: &HtmlCanvasElement) {
        let Some(document) = web_sys::window().and_then(|window| window.document()) else {
            return;
        };
        let _ = canvas
            .add_event_listener_with_callback("pointerdown", self._tap.as_ref().unchecked_ref());
        if let Some(body) = document.body()
            && !self
                .element
                .parent_node()
                .is_some_and(|parent| parent.is_same_node(Some(body.unchecked_ref())))
        {
            let _ = body.append_child(&self.element);
        }
    }

    /// Follow the app's live target and caret. App geometry is in device
    /// pixels; CSS positioning is in viewport pixels.
    pub(crate) fn sync(
        &self,
        target: ImeTarget,
        area: Option<(f32, f32, f32, f32)>,
        scale: f32,
        target_ready: bool,
    ) {
        let allowed = target != ImeTarget::Nowhere && target_ready;
        self.tap_allowed.set(allowed);
        let next_target = (target != ImeTarget::Nowhere).then_some(target);
        if replace_target(&self.target, next_target) {
            let session = advance_session(&self.session);
            self.composing.set(false);
            self.composition_session.set(None);
            reset_input(&self.element);
            let _ = self.proxy.send_event(UserEvent::ImeCancel { session });
        }
        if self.active.replace(allowed) != allowed {
            self.accepting.set(allowed);
            if !allowed {
                let session = advance_session(&self.session);
                self.composing.set(false);
                self.composition_session.set(None);
                reset_input(&self.element);
                let _ = self.proxy.send_event(UserEvent::ImeCancel { session });
            }
        }
        // A reconnect suspends event delivery but keeps the textarea focused;
        // the user can continue typing as soon as the fresh snapshot arrives.
        if target != ImeTarget::Nowhere && !target_ready {
            return;
        }
        let Some((x, y, w, h)) = area.filter(|_| allowed) else {
            if self.is_focused() {
                let _ = self.element.blur();
            }
            return;
        };
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        let style = self.element.style();
        let css = css_anchor((x, y, w, h), scale);
        let _ = style.set_property("left", &format!("{}px", css.0));
        let _ = style.set_property("top", &format!("{}px", css.1));
        let _ = style.set_property("width", &format!("{}px", css.2));
        let _ = style.set_property("height", &format!("{}px", css.3));
        // Keep the textarea passive until a real pointer gesture. Calling
        // focus here is asynchronous relative to the gesture and browsers
        // reject it as a soft-keyboard activation.
    }

    pub(crate) fn is_focused(&self) -> bool {
        web_sys::window()
            .and_then(|window| window.document())
            .and_then(|document| document.active_element())
            .is_some_and(|active| {
                active.is_same_node(Some(self.element.unchecked_ref::<web_sys::Node>()))
            })
    }

    pub(crate) fn session(&self) -> u64 {
        self.session.get()
    }

    /// Activate after a completed touch tap has updated the app target and
    /// caret. This call stays inside the browser's touch gesture dispatch.
    pub(crate) fn activate_after_touch_tap(&self) {
        if self.tap_allowed.get() {
            self.accepting.set(true);
            let _ = self.element.focus();
        }
    }
}

pub(crate) fn accepts_session(current: u64, event: u64) -> bool {
    current == event
}

pub(crate) fn composition_start(session: u64, accepting: bool) -> Option<UserEvent> {
    accepting.then_some(UserEvent::ImePreedit {
        session,
        text: String::new(),
    })
}

pub(crate) fn composition_update(
    session: u64,
    composition_session: Option<u64>,
    accepting: bool,
    text: String,
) -> Option<UserEvent> {
    (accepting && composition_session == Some(session))
        .then_some(UserEvent::ImePreedit { session, text })
}

pub(crate) fn composition_end(session: u64, accepting: bool, text: String) -> Option<UserEvent> {
    if !text.is_empty() && accepting {
        Some(UserEvent::ImeCommit { session, text })
    } else if text.is_empty() {
        Some(UserEvent::ImeCancel { session })
    } else {
        None
    }
}

pub(crate) fn input_commit(
    composing: bool,
    composition_input: bool,
    accepting: bool,
    text: String,
    session: u64,
) -> Option<UserEvent> {
    should_commit_input(composing, composition_input, !text.is_empty(), accepting)
        .then_some(UserEvent::ImeCommit { session, text })
}

pub(crate) fn css_anchor(area: (f32, f32, f32, f32), scale: f32) -> (f32, f32, f32, f32) {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let (x, y, w, h) = area;
    (
        x / scale,
        y / scale,
        (w / scale).max(1.0),
        (h / scale).max(1.0),
    )
}

fn advance_session(session: &Cell<u64>) -> u64 {
    let next = session.get().wrapping_add(1);
    session.set(next);
    next
}

fn replace_target(target: &Cell<Option<ImeTarget>>, next: Option<ImeTarget>) -> bool {
    target.replace(next) != next
}

fn take_composition(composing: &Cell<bool>) -> bool {
    composing.replace(false)
}

fn is_composition_input(event: &InputEvent) -> bool {
    event.is_composing()
        || matches!(
            event.input_type().as_str(),
            "insertCompositionText" | "insertFromComposition"
        )
}

fn discard_orphaned_composition_input(composing: bool, composition_input: bool) -> bool {
    !composing && composition_input
}

fn should_commit_input(
    composing: bool,
    composition_input: bool,
    has_text: bool,
    accepting: bool,
) -> bool {
    !composing && !composition_input && has_text && accepting
}

fn allow_focus(tap_allowed: bool) -> bool {
    tap_allowed
}

#[cfg(test)]
mod tests {
    use super::{
        accepts_session, advance_session, allow_focus, discard_orphaned_composition_input,
        replace_target, should_commit_input, should_forward_key, take_composition,
    };
    use crate::app::input::ImeTarget;
    use std::cell::Cell;

    #[test]
    fn browser_composition_events_from_before_a_pane_switch_are_discarded() {
        let session = Cell::new(4);
        let composing_session = session.get();

        // HiddenInput::sync advances the generation when the focused target
        // changes, then accepts events only from the new target's lifetime.
        let target = Cell::new(Some(ImeTarget::Palette));
        if replace_target(&target, Some(ImeTarget::Search)) {
            advance_session(&session);
        }
        let switched_session = session.get();
        assert!(!accepts_session(switched_session, composing_session));
        assert!(accepts_session(switched_session, switched_session));
    }

    #[test]
    fn browser_composition_commit_is_claimed_once() {
        let composing = Cell::new(true);
        assert!(take_composition(&composing));
        assert!(!take_composition(&composing));
    }

    #[test]
    fn orphaned_composition_input_is_discarded_without_clearing_live_preedit() {
        assert!(!discard_orphaned_composition_input(true, true));
        assert!(discard_orphaned_composition_input(false, true));
        assert!(!discard_orphaned_composition_input(false, false));
    }

    #[test]
    fn composition_start_keys_stay_with_the_browser_ime() {
        assert!(!should_forward_key(false, 0, "Process"));
        assert!(!should_forward_key(false, 0, "Dead"));
        assert!(!should_forward_key(false, 0, "Unidentified"));
        assert!(!should_forward_key(false, 229, "a"));
        assert!(!should_forward_key(true, 0, "a"));
        assert!(should_forward_key(false, 0, "Enter"));
    }

    #[test]
    fn input_only_edits_commit_once_the_input_is_eligible() {
        assert!(should_commit_input(false, false, true, true));
        assert!(!should_commit_input(true, false, true, true));
        assert!(!should_commit_input(false, true, true, true));
        assert!(!should_commit_input(false, false, true, false));
        assert!(!should_commit_input(false, false, false, true));
    }

    #[test]
    fn same_pane_touch_keeps_the_target_and_focus_restoration_reactivates_input() {
        let target = Cell::new(Some(ImeTarget::Pane(0)));
        let session = Cell::new(17);
        assert!(!replace_target(&target, Some(ImeTarget::Pane(0))));
        assert_eq!(session.get(), 17);
        assert!(!allow_focus(false));
        assert!(allow_focus(true));
    }

    #[test]
    fn backgrounding_invalidates_a_pending_commit_across_live_resnapshot() {
        let session = Cell::new(11);
        let composing_session = session.get();

        // blur/visibilitychange invalidates the active browser composition.
        let resumed_session = advance_session(&session);
        assert!(!accepts_session(resumed_session, composing_session));
        assert!(accepts_session(resumed_session, resumed_session));
    }
}

fn reset_input(element: &HtmlTextAreaElement) {
    element.set_value("");
    let _ = element.set_selection_range(0, 0);
    element.set_scroll_top(0);
    element.set_scroll_left(0);
}

fn forward_key(element: &HtmlTextAreaElement, event: &KeyboardEvent) {
    // Let the browser's IME own composition keystrokes. Forwarding keyCode 229
    // or composing keys would make winit encode them as duplicate terminal input.
    if !should_forward_key(event.is_composing(), event.key_code(), &event.key()) {
        return;
    }
    let Some(canvas) = element
        .owner_document()
        .and_then(|document| document.query_selector("canvas").ok().flatten())
    else {
        return;
    };
    let init = KeyboardEventInit::new();
    init.set_bubbles(true);
    init.set_cancelable(true);
    init.set_composed(true);
    init.set_alt_key(event.alt_key());
    init.set_ctrl_key(event.ctrl_key());
    init.set_meta_key(event.meta_key());
    init.set_shift_key(event.shift_key());
    init.set_code(&event.code());
    init.set_key(&event.key());
    init.set_key_code(event.key_code());
    init.set_location(event.location());
    init.set_repeat(event.repeat());
    init.set_is_composing(false);
    if let Ok(forwarded) = KeyboardEvent::new_with_keyboard_event_init_dict(&event.type_(), &init) {
        event.prevent_default();
        let _ = canvas.dispatch_event(&forwarded);
    }
}

fn should_forward_key(is_composing: bool, key_code: u32, key: &str) -> bool {
    !is_composing
        && key_code != 229
        // `compositionstart` may follow a keydown whose isComposing flag is
        // still false. These keys belong to the browser's text system too.
        && !matches!(key, "Process" | "Dead" | "Unidentified")
}
