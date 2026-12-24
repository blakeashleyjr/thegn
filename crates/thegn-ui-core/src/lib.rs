//! thegn's substrate-free UI core.
//!
//! The pieces of a frontend that are pure data and pure functions: cell
//! geometry ([`geom::Rect`]), the center pane tree ([`center`]), the render
//! decision ([`render_plan`]), the loop's poll-timeout policy ([`idle_poll`]),
//! the [`waker::Waker`] seam an off-thread producer pulses, and the shared
//! [`session`] model with its reducer. No terminal library, no runtime, no I/O — it must compile wherever a client runs,
//! including `wasm32-unknown-unknown`.
//! It also contains the local-echo [`predict`]ion model.
//!
//! `thegn-host` re-exports each module under its original path.

pub mod center;
pub mod file_drawer;
pub mod geom;
pub mod idle_poll;
pub mod key_sequence;
pub mod prefs;
pub mod predict;
pub mod render_plan;
pub mod session;
pub mod statusbar_fit;
pub mod waker;

pub use center::PaneId;
pub use geom::Rect;
pub use waker::Waker;
