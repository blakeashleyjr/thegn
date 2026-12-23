//! The widget gallery as a GUI surface.
//!
//! The host's gallery fixture (`thegn plugin preview --gallery`) drawn by the
//! app-view renderer in an overlay box, so the renderer is reachable from the
//! running client through the ordinary frame, keyboard and pointer paths: the
//! `gui-plugin-gallery` action opens it, the box's keys go to
//! [`AppViewState::key`], a press in its body to [`AppViewState::click`], and
//! the events they produce are shown under the widgets (there is no plugin
//! here to send them to).
//!
//! The renderer's state is shared with the painter through a lock, as the
//! help page's measurements are: painting records where the controls are, and
//! the next click reads them.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::Value;
use thegn_gfx::Rect;

use super::{AppEvent, AppView, AppViewState, draw};
use crate::hit::Hit;
use crate::surfaces::SurfaceHit;
use crate::surfaces::geom::Geom;
use crate::surfaces::keys::OKey;
use crate::ui::painter::Painter;
use crate::ui::tokens::{Type, space};

/// The host's widget gallery fixture (`thegn plugin preview --gallery`).
const FIXTURE: &str = include_str!("../../../../../crates/thegn-host/src/cmd/plugin/gallery.json");

/// The hint under the box.
const HINT: &str = "Tab and arrows move focus \u{b7} Space selects or flips \u{b7} Enter activates or submits \u{b7} type to edit \u{b7} Esc close";

/// The open gallery: the fixture's view and the renderer's state for it.
#[derive(Clone, Debug)]
pub struct GalleryState {
    view: Arc<AppView>,
    state: Arc<Mutex<AppViewState>>,
    last: Option<AppEvent>,
}

impl GalleryState {
    /// Open the gallery on the host's fixture. A fixture that cannot be read
    /// opens as the renderer's labelled fallback, never a failure.
    pub fn open() -> Self {
        let view = serde_json::from_str::<Value>(FIXTURE)
            .map(|fixture| AppView::from_value(&fixture["view"]))
            .unwrap_or_else(|_| AppView::from_value(&Value::Null));
        Self {
            view: Arc::new(view),
            state: Arc::default(),
            last: None,
        }
    }

    /// The view on show.
    pub fn view(&self) -> &AppView {
        &self.view
    }

    /// The renderer's state (focus, cursors, selections, edits).
    pub fn state(&self) -> MutexGuard<'_, AppViewState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A key, while the gallery has the keyboard (Esc is the caller's).
    pub fn key(&mut self, k: OKey) {
        let event = self.state().key(&self.view, k);
        self.note(event);
    }

    /// A press at `(x, y)` (physical px, the window's coordinates).
    pub fn click(&mut self, x: f32, y: f32) {
        let event = self.state().click(&self.view, x, y);
        self.note(event);
    }

    fn note(&mut self, event: Option<AppEvent>) {
        if event.is_some() {
            self.last = event;
        }
    }

    /// The last event the renderer produced, in words.
    pub fn last_event(&self) -> Option<String> {
        self.last.as_ref().map(describe)
    }

    /// Everything the box shows that input can change.
    pub fn stamp(&self) -> String {
        format!("{}|{:?}", self.state().stamp(), self.last)
    }
}

#[cfg(test)]
impl GalleryState {
    /// The middle of the first row the last paint recorded a target for.
    pub(crate) fn first_row_point(&self) -> Option<(f32, f32)> {
        self.state()
            .targets
            .iter()
            .find(|(_, t)| matches!(t, super::Target::Row { .. }))
            .map(|(r, _)| (r.x + r.w / 2.0, r.y + r.h / 2.0))
    }
}

fn describe(e: &AppEvent) -> String {
    match e {
        AppEvent::Activate { widget, item } => format!("{widget}: activated {item}"),
        AppEvent::Select { widget, items } => {
            format!("{widget}: selected [{}]", items.join(", "))
        }
        AppEvent::Expand {
            widget,
            node,
            expanded,
        } => {
            let what = if *expanded { "expanded" } else { "collapsed" };
            format!("{widget}: {node} {what}")
        }
        AppEvent::Edit {
            widget,
            field,
            value,
        } => format!("{widget}.{field} = {value:?}"),
        AppEvent::Submit { widget, values } => {
            format!("{widget}: submitted {} values", values.len())
        }
        AppEvent::Action { widget, action } => format!("{widget}: action {action}"),
        AppEvent::Confirm { widget } => format!("{widget}: confirmed"),
        AppEvent::Cancel { widget } => format!("{widget}: cancelled"),
    }
}

/// Paint the box: its frame, the widgets in the body (whose press is the
/// renderer's), and the last event under them.
pub(in crate::view) fn paint(p: &mut Painter<'_>, g: &Geom, s: &GalleryState) {
    crate::view::surface::frame(p, g, "Plugin app gallery", Some("preview"), HINT);
    let roles = p.roles();
    let caption = p.style(Type::Caption);
    let line = p.line(Type::Caption) + p.sp(space::XS);
    let id = p.id("gallery");
    p.name(id, "Plugin app gallery");
    p.area(id, g.body, Hit::Surface(SurfaceHit::Page));
    let mut body: Rect = g.body;
    let h = line.min(body.h);
    body.h -= h;
    let text = s.last_event().map_or_else(
        || "No event yet: interact with the widgets above".to_string(),
        |e| format!("Last event: {e}"),
    );
    p.text_fit(
        &text,
        &caption,
        g.body.x,
        g.body.y + body.h,
        h,
        g.body.w,
        roles.text_3,
    );
    draw(p, body, &s.view, &mut s.state());
}
