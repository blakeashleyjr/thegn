//! Pane terminal emulation for thegn.
//!
//! - [`emulator`]: the `PaneEmulator` seam that turns a PTY byte stream into a
//!   grid of renderer-neutral cells, and its `alacritty_terminal` impl.
//! - [`input`]: the reverse direction — a pure encoder from neutral key, paste
//!   and mouse events to the bytes a program on the PTY expects, honouring the
//!   modes the program set. The TUI's outer terminal does part of this for the
//!   host; a graphical client has no outer terminal, so it encodes here.
//!
//! - [`rich`], [`damage`], [`select`], [`modes`], [`events`]: the types of the
//!   fidelity API a GPU client reads beyond the cell grid — full-attribute
//!   snapshots, damage, selection and search, kitty keyboard flags, and the
//!   drained event queue. All are additive to [`emulator`]'s seam.
//!
//! The host binary re-exports [`emulator`] as `crate::emulator`.

pub mod damage;
pub mod emulator;
pub mod events;
pub mod input;
pub mod modes;
pub mod rich;
pub mod select;
