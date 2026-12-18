//! `tg-kit` — the thegn embedding contract.
//!
//! Sibling TUIs plug into the thegn compositor as top-level
//! **app tabs**, while each still ships as a standalone binary. This crate is
//! the seam they share so the look, input model, and event discipline stay
//! identical in both modes — and it deliberately depends on neither tokio,
//! termwiz, nor `thegn-core`, so a standalone app can link it without
//! dragging in thegn's stack.
//!
//! - [`AppTile`] — the drive contract the host calls each frame.
//! - [`InputEvent`] / [`Key`] / [`Modifiers`] — backend-agnostic input; the
//!   host translates termwiz into these, the standalone harness translates
//!   crossterm.
//! - [`Theme`] — semantic tokens → sRGB, with [`Theme::prism`] defaults that
//!   mirror thegn's chrome palette. [`Theme::load_thegn_config_checked`] reads
//!   only XDG `thegn/config.toml`, with a 256 KiB limit and regular-file check,
//!   and returns a typed [`theme::ThemeLoad`] outcome distinguishing selected Prism
//!   from fallback cases. Named presets resolve exactly only with the
//!   `host-presets` feature. It does not read `--config`, `THEGN_*`,
//!   `THEGN_PROFILE`, or local user themes; use [`Theme::load_from_path`] for
//!   an explicit file.
//! - `standalone::run` (feature `standalone`) — a ~zero-idle crossterm loop
//!   that shrinks each app's `main` to a few lines.
//!
//! ## ratatui version pinning
//!
//! [`ratatui`] is re-exported here. The host and every app MUST render through
//! `tg_kit::ratatui` (never a direct `ratatui` dep at a different version), so
//! the shared [`ratatui::buffer::Buffer`] is one type everywhere and drift is a
//! compile error rather than a silent mis-render.
// No unsafe code, and none may be added: unsafe belongs in the per-OS leaf
// crates behind a safe API (Google Rust style guide, "Unsafe code").
#![forbid(unsafe_code)]
// Every public type implements Debug (Rust API Guidelines C-DEBUG).
#![warn(missing_debug_implementations)]

pub use ratatui;

pub mod input;
pub mod theme;
pub mod tile;

#[cfg(feature = "standalone")]
pub mod standalone;

pub use input::{
    InputEvent, InputResult, Key, Modifiers, TouchFrame, TouchGesture, TouchPoint, TouchReducer,
};
pub use theme::{Rgb, Theme, Tok};
pub use tile::{AppTile, ChangeHook};
