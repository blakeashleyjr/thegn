//! thegn's graphical client: a platform-neutral application core plus thin
//! shells for the desktop (winit, native) and the browser (winit's web
//! backend, wasm32).
//!
//! - [`app`] — the state machine: `App::update(UiEvent) -> Vec<Effect>`, the
//!   tab/pane lifecycle, keyboard and pointer handling, damage. No GPU, no
//!   network, no toolkit types.
//! - [`layout`] / [`hit`] — pixel layout as a pure function; hit-testing
//!   answered from the map the view registers while it paints.
//! - [`ui`] — tokens, painter, hit map, zones, widgets, layers.
//! - [`actions`] — every user action (`UiAction`), the key-binding table and
//!   the palette's fuzzy matcher.
//! - [`model`] — the sidebar tree built from the control API's DTO lists.
//! - [`view`] — app state → retained display lists (`thegn-gfx` scene).
//! - [`net`] — the network seam; [`live`] drives a real daemon through
//!   `thegn-client`, [`demo`] is a scripted stand-in; both run on one thread
//!   via [`platform`]'s `spawn`/`sleep`.
//! - [`loop_core`] — damage → pacing → render plan, the 0%-idle contract.
//! - [`shell`] — the winit `ApplicationHandler` both platforms share.
//! - [`surfaces`] — the app-chrome surfaces: settings, help, the key-binding
//!   viewer, toasts and the inbox, and the status bar's topic widgets.

pub mod a11y;
pub mod actions;
pub mod app;
mod clocked;
pub mod demo;
pub mod detach;
pub mod hit;
pub mod keys;
pub mod layout;
pub mod live;
pub mod loop_core;
#[cfg(any(
    target_os = "ios",
    target_os = "android",
    all(test, not(target_arch = "wasm32"))
))]
mod mobile;
pub mod model;
pub mod net;
pub mod platform;
pub mod platform_touch;
pub mod registers;
pub mod shell;
pub mod sidebar_state;
pub mod surfaces;
pub mod term_grid;
pub mod theme;
pub mod ui;
pub mod view;

#[cfg(not(target_arch = "wasm32"))]
pub mod cli;
#[cfg(not(target_arch = "wasm32"))]
pub mod net_native;

#[cfg(target_arch = "wasm32")]
mod web;
#[cfg(target_arch = "wasm32")]
mod web_ime;
