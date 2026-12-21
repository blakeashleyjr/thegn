//! Mouse-side handling for the compositor's overlays, extracted from `run.rs`
//! (kept flat). Each function runs ON the event loop and
//! must stay I/O-free apart from the PTY write it forwards.

use termwiz::input::{Modifiers, MouseButtons, MouseEvent};

use crate::compositor::Rect;

/// Close an open overlay and request a repaint.
pub(crate) fn dismiss<T>(overlay: &mut Option<T>, dirty: &mut bool) -> bool {
    if overlay.take().is_some() {
        *dirty = true;
        true
    } else {
        false
    }
}

#[cfg(test)]
#[path = "overlay_tests.rs"]
mod tests;

/// Whether cell `(x, y)` falls inside rect `r`.
fn contains(r: Rect, x: usize, y: usize) -> bool {
    x >= r.x && x < r.x + r.cols && y >= r.y && y < r.y + r.rows
}

/// Outcome of the mouse arm's front-matter (`pre_dispatch`).
pub(crate) enum MousePre {
    /// The event was fully handled — the caller should `continue`.
    Consumed,
    /// Nothing consumed it; carry the resolved `hit_pane` and the pane frame
    /// layout into the caller's remaining wheel/press/drag dispatch.
    Fall(Option<(u32, Rect)>, Vec<(u32, Rect, Rect)>),
    /// A left press on a zoomed tab's collapsed stack bar: the caller focuses
    /// and expands that pane (`pane_zoom::activate_stack_member`).
    StackBar(u32),
}

/// Front-matter of the compositor's mouse handling, extracted from `run.rs`:
///  1. a summoned detail popup is modal to the mouse — an outside left-press
///     dismisses it (like Esc) and every mouse event is swallowed so nothing
///     reaches the panes/chrome behind the dim;
///  2. resolve the pane (or bottom drawer) under the cursor;
///  3. forward the event into a mouse-reporting pane app (htop/lazygit).
///
/// Returns `MousePre::Consumed` when the caller should `continue`, else
/// `MousePre::Fall` carrying `hit_pane` for the wheel/press dispatch.
#[allow(clippy::too_many_arguments)]
pub(crate) fn pre_dispatch(
    dismiss_on_click_outside: bool,
    bar_detail: &mut Option<crate::detail::DetailOverlay>,
    monitor: &mut Option<crate::monitor::MonitorOverlay>,
    board: &mut Option<crate::pipeline_board::PipelineBoard>,
    help: &mut Option<crate::help::HelpOverlay>,
    m: &MouseEvent,
    mx: usize,
    my: usize,
    left: bool,
    cols: usize,
    rows: usize,
    chrome: &crate::layout::ChromeLayout,
    model: &crate::chrome::FrameModel,
    app_host: &mut crate::apps::AppHost,
    drawer: Option<u32>,
    forwarded_pane_capture: &mut Option<(u32, Rect)>,
    panes: &mut crate::panes::Panes,
    focus: &mut crate::focus::FocusState,
    session: &mut crate::session::Session,
    // Set when a click inside the detail popup produced an action the loop must
    // execute (the popup itself can't — it lacks the loop's borrows).
    detail_act: &mut Option<crate::detail::DetailAction>,
    mouse_left_down: &mut bool,
    mouse_selecting: &mut bool,
    mouse_sel: &mut Option<(u32, crate::copymode::Selection)>,
    dirty: &mut bool,
    // Pointer capture: a live sidebar drag owns the mouse wherever it wanders.
    sidebar_drag_active: bool,
) -> MousePre {
    // 0. The help overlay is modal to the mouse like a detail popup: wheel
    // scrolls the page, an outside left-press dismisses, and an inside press
    // navigates (TOC row, search hit, or a link on the clicked line).
    if let Some(h) = help.as_mut() {
        if let Some(boxr) = h.box_rect(Rect {
            x: 0,
            y: 0,
            cols,
            rows,
        }) {
            if m.mouse_buttons.contains(MouseButtons::VERT_WHEEL) {
                let delta = if m.mouse_buttons.contains(MouseButtons::WHEEL_POSITIVE) {
                    -3
                } else {
                    3
                };
                h.scroll_by(delta);
                *dirty = true;
            } else if left && !*mouse_left_down {
                // `OpenInPanel` is keyboard-only (`o`), so a click can only ask
                // to close or to stay open.
                if !contains(boxr, mx, my)
                    || h.handle_click(mx, my) == crate::help::HelpOutcome::Close
                {
                    *help = None;
                }
                *dirty = true;
            }
        }
        if !m.mouse_buttons.contains(MouseButtons::VERT_WHEEL) {
            *mouse_left_down = left;
        }
        *mouse_selecting = false;
        *mouse_sel = None;
        return MousePre::Consumed;
    }
    // 0b. The pipeline board is modal to the mouse like the help overlay, plus
    // one thing they don't do: a press INSIDE the box selects the row under the
    // pointer (and activates it on a second press), which is what makes a board
    // row look — and behave — clickable. An activation can't be carried out
    // here (it needs the loop's session/sidebar borrows), so the request is
    // left in the board's action slot for the caller to drain.
    if let Some(b) = board.as_mut() {
        if let Some(boxr) = b.box_rect(Rect {
            x: 0,
            y: 0,
            cols,
            rows,
        }) {
            if m.mouse_buttons.contains(MouseButtons::VERT_WHEEL) {
                let delta = if m.mouse_buttons.contains(MouseButtons::WHEEL_POSITIVE) {
                    -3
                } else {
                    3
                };
                b.wheel(delta);
                *dirty = true;
            } else if left && !*mouse_left_down {
                if contains(boxr, mx, my) {
                    b.handle_click(mx, my);
                } else {
                    *board = None;
                }
                *dirty = true;
            }
        }
        if !m.mouse_buttons.contains(MouseButtons::VERT_WHEEL) {
            *mouse_left_down = left;
        }
        *mouse_selecting = false;
        *mouse_sel = None;
        return MousePre::Consumed;
    }
    // 0c. The system monitor is modal to the mouse the same way the help
    // overlay is: the wheel scrolls it, an outside left-press dismisses it, and
    // nothing reaches the panes behind the dim.
    if let Some(mon) = monitor.as_mut() {
        if let Some(boxr) = mon.box_rect(Rect {
            x: 0,
            y: 0,
            cols,
            rows,
        }) {
            if m.mouse_buttons.contains(MouseButtons::VERT_WHEEL) {
                let delta = if m.mouse_buttons.contains(MouseButtons::WHEEL_POSITIVE) {
                    -3
                } else {
                    3
                };
                mon.wheel(delta);
                *dirty = true;
            } else if left && !*mouse_left_down && !contains(boxr, mx, my) {
                *monitor = None;
                *dirty = true;
            }
        }
        if !m.mouse_buttons.contains(MouseButtons::VERT_WHEEL) {
            *mouse_left_down = left;
        }
        *mouse_selecting = false;
        *mouse_sel = None;
        return MousePre::Consumed;
    }
    // 1. A detail popup owns the mouse INSIDE its own box, always — the
    // calendar's day cells and month chevrons are clickable, and a wheel notch
    // pages it. OUTSIDE the box, behaviour is unchanged: only when
    // `dismiss_overlay_on_click_outside` is set does a press dismiss and
    // swallow; with it off the event falls through to the panes as before.
    let screen = Rect {
        x: 0,
        y: 0,
        cols,
        rows,
    };
    if let Some(boxr) = bar_detail.as_ref().and_then(|d| d.box_rect(screen)) {
        if contains(boxr, mx, my) {
            if let Some(d) = bar_detail.as_mut() {
                let outcome = if m.mouse_buttons.contains(MouseButtons::VERT_WHEEL) {
                    let delta = if m.mouse_buttons.contains(MouseButtons::WHEEL_POSITIVE) {
                        -1
                    } else {
                        1
                    };
                    d.handle_wheel(delta, screen)
                } else if left && !*mouse_left_down {
                    d.handle_click(mx, my, screen)
                } else {
                    crate::detail::DetailOutcome::Pending
                };
                match outcome {
                    crate::detail::DetailOutcome::Close => {
                        *bar_detail = None;
                        *dirty = true;
                    }
                    // A click/wheel that navigated in place still needs a
                    // repaint; `detail_act` carries anything the loop must run.
                    crate::detail::DetailOutcome::Pending => *dirty = true,
                    crate::detail::DetailOutcome::Refused(_) => *dirty = true,
                    crate::detail::DetailOutcome::Act(a) => {
                        *dirty = true;
                        *detail_act = Some(a);
                    }
                }
            }
            if !m.mouse_buttons.contains(MouseButtons::VERT_WHEEL) {
                *mouse_left_down = left;
            }
            *mouse_selecting = false;
            *mouse_sel = None;
            return MousePre::Consumed;
        }
        if dismiss_on_click_outside {
            if left && !*mouse_left_down {
                *bar_detail = None;
                *dirty = true;
            }
            // Reset drag state since we skip the caller's branch-tail
            // bookkeeping.
            if !m.mouse_buttons.contains(MouseButtons::VERT_WHEEL) {
                *mouse_left_down = left;
            }
            *mouse_selecting = false;
            *mouse_sel = None;
            return MousePre::Consumed;
        }
        // Flag off: fall through to the pane/chrome dispatch, exactly as before.
    }
    // 2. Resolve the pane (or bottom drawer) under the cursor — against the
    // tree as DISPLAYED. While a tab is zoomed that is the stack (one expanded
    // pane + collapsed bars), not the tab's split: hit-testing the split put the
    // selection anchor, drag clamp, wheel and hidden-seam resize under the
    // wrong pane/rect.
    let displayed = crate::handlers::pane_zoom::displayed_tree(session);
    let crate::center::FramedLayout { frames, bars } =
        displayed.layout_framed_with_bars(chrome.center);
    let over_drawer = app_host.active_tile_mut().is_none()
        && drawer.is_some()
        && chrome.drawer.is_some_and(|rect| contains(rect, mx, my));
    // A press expands only a bar the renderer actually displays. App tiles
    // replace the work band, and render_panes replaces all frames/bars with a
    // splash while loading. Boxed overlays (including replay and corner cards)
    // record their painted coverage during compose; cursor claims do not alter
    // that input occlusion. Existing modal dispatch above still takes priority.
    if left
        && !*mouse_left_down
        && !over_drawer
        && !sidebar_drag_active
        && app_host.active_tile_mut().is_none()
        && !crate::chrome::center_shows_splash(&frames, model, |id| panes.table.contains_key(&id))
        && !crate::caret::covered_at(mx, my)
        && let Some((id, _)) = bars.into_iter().find(|(_, r)| contains(*r, mx, my))
    {
        *mouse_left_down = true;
        *mouse_selecting = false;
        *mouse_sel = None;
        return MousePre::StackBar(id);
    }
    let hit_pane = if over_drawer
        && let Some(drawer_id) = drawer
        && let Some(rect) = chrome.drawer
    {
        Some((drawer_id, rect))
    } else {
        frames
            .iter()
            .find(|(_, _, c)| contains(*c, mx, my))
            .map(|(id, _, c)| (*id, *c))
    };
    let forwarding_hit = captured_forwarding_hit(
        *forwarded_pane_capture,
        *mouse_left_down,
        m.mouse_buttons.contains(MouseButtons::VERT_WHEEL),
        hit_pane,
    );
    // 3. Forward into a mouse-reporting pane app; consumes when one is hit.
    if forward_pane_mouse(
        forwarding_hit,
        m,
        mx,
        my,
        left,
        panes,
        focus,
        session,
        mouse_left_down,
        mouse_selecting,
        mouse_sel,
        dirty,
        sidebar_drag_active,
        drawer,
        forwarded_pane_capture,
    ) {
        return MousePre::Consumed;
    }
    if !left && *mouse_left_down {
        *forwarded_pane_capture = None;
    }
    MousePre::Fall(hit_pane, frames)
}

fn captured_forwarding_hit(
    capture: Option<(u32, Rect)>,
    mouse_left_down: bool,
    wheel: bool,
    hit: Option<(u32, Rect)>,
) -> Option<(u32, Rect)> {
    if !mouse_left_down || wheel {
        return hit;
    }
    capture
}

pub(crate) fn release_forwarded_capture(
    capture: &mut Option<(u32, Rect)>,
    panes: &mut crate::panes::Panes,
) {
    use crate::input::{PaneMouse, encode_mouse};

    let Some((id, _)) = capture.take() else {
        return;
    };
    if let Some(pane) = panes.table.get_mut(&id) {
        let (mode, sgr) = pane.emulator().mouse_mode();
        if let Some(bytes) = encode_mouse(PaneMouse::Release(0), mode, sgr, 0, 0)
            && let Err(error) = pane.write_input(&bytes)
        {
            tracing::debug!(%error, "could not release captured pane mouse gesture");
        }
    }
}

pub(crate) fn pane_focus_zone(id: u32, drawer: Option<u32>) -> crate::focus::Zone {
    if drawer == Some(id) {
        crate::focus::Zone::Drawer
    } else {
        crate::focus::Zone::Center
    }
}

pub(crate) fn focus_mouse_pane(
    id: u32,
    drawer: Option<u32>,
    focus: &mut crate::focus::FocusState,
    session: &mut crate::session::Session,
) {
    focus.zone = pane_focus_zone(id, drawer);
    if drawer != Some(id)
        && let Some(tab) = session.active_tab_mut()
    {
        // Like the content-click path (`SessionOp::FocusPane`), a clicked
        // member of a real stack is expanded (HUNT-host-70).
        tab.center.activate_stack_member(id);
        tab.focus_pane(id);
    }
}

/// Whether a mouse event over a pane belongs to the pane's app.
///
/// `sidebar_drag_active` is **pointer capture**: while a sidebar drag is armed
/// or in flight the gesture owns the pointer wherever it wanders. Without it, a
/// drag whose pointer crossed a mouse-reporting pane had its RELEASE written
/// into that pane and consumed — so `on_release` never ran, the phase stayed
/// `Dragging`, and the next left-drag anywhere in the app was hijacked back
/// into the sidebar handler.
///
/// Shift bypassing the app is the convention every terminal uses, and it still
/// applies whenever no drag is in flight.
pub(crate) fn should_forward_to_pane(
    pane_reports_mouse: bool,
    shift: bool,
    sidebar_drag_active: bool,
) -> bool {
    pane_reports_mouse && !shift && !sidebar_drag_active
}

/// Full terminal support: when the app inside the hit pane asked for mouse
/// reporting (htop, lazygit, …), forward the event into the pane instead of
/// handling it ourselves. Holding Shift bypasses the app and forces host
/// selection — the convention every terminal uses. Returns `true` when the
/// event was consumed (the caller should `continue`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn forward_pane_mouse(
    hit_pane: Option<(u32, Rect)>,
    m: &MouseEvent,
    mx: usize,
    my: usize,
    left: bool,
    panes: &mut crate::panes::Panes,
    focus: &mut crate::focus::FocusState,
    session: &mut crate::session::Session,
    mouse_left_down: &mut bool,
    mouse_selecting: &mut bool,
    mouse_sel: &mut Option<(u32, crate::copymode::Selection)>,
    dirty: &mut bool,
    sidebar_drag_active: bool,
    drawer: Option<u32>,
    forwarded_pane_capture: &mut Option<(u32, Rect)>,
) -> bool {
    let Some((id, content)) = hit_pane else {
        return false;
    };
    let capture_active = forwarded_pane_capture
        .as_ref()
        .is_some_and(|(captured, _)| *captured == id && *mouse_left_down);
    let Some((mode, sgr)) = panes.table.get(&id).map(|p| p.emulator().mouse_mode()) else {
        if capture_active {
            let wheel = m.mouse_buttons.contains(MouseButtons::VERT_WHEEL);
            if !left && !wheel {
                *forwarded_pane_capture = None;
            }
            if !wheel {
                *mouse_left_down = left;
            }
            *mouse_selecting = false;
            return true;
        }
        return false;
    };
    if !capture_active
        && !should_forward_to_pane(
            mode != crate::emulator::MouseMode::None,
            m.modifiers.contains(Modifiers::SHIFT),
            sidebar_drag_active,
        )
    {
        return false;
    }
    use crate::input::{PaneMouse, encode_mouse};
    let col = mx
        .saturating_sub(content.x)
        .min(content.cols.saturating_sub(1)) as u16;
    let row = my
        .saturating_sub(content.y)
        .min(content.rows.saturating_sub(1)) as u16;
    let ev = if m.mouse_buttons.contains(MouseButtons::VERT_WHEEL) {
        if m.mouse_buttons.contains(MouseButtons::WHEEL_POSITIVE) {
            Some(PaneMouse::WheelUp)
        } else {
            Some(PaneMouse::WheelDown)
        }
    } else if left && !*mouse_left_down {
        // A press also focuses the pane.
        focus_mouse_pane(id, drawer, focus, session);
        *forwarded_pane_capture = Some((id, content));
        *mouse_sel = None;
        *dirty = true;
        Some(PaneMouse::Press(0))
    } else if left && *mouse_left_down {
        Some(PaneMouse::Drag(0))
    } else if !left && *mouse_left_down {
        *forwarded_pane_capture = None;
        Some(PaneMouse::Release(0))
    } else {
        Some(PaneMouse::Move)
    };
    if let Some(ev) = ev
        && let Some(bytes) = encode_mouse(ev, mode, sgr, col, row)
        && let Some(p) = panes.table.get_mut(&id)
    {
        let _ = p.write_input(&bytes); // best-effort: input write: the pane may be gone; a dropped click is harmless
    }
    if !m.mouse_buttons.contains(MouseButtons::VERT_WHEEL) {
        *mouse_left_down = left;
    }
    *mouse_selecting = false;
    true
}
