//! Shared test-facing pieces of the thegn host.

#[path = "chrome_text.rs"]
#[allow(dead_code)]
// The painted-cell helpers serve the binary's chrome; the lib shares only sanitization.
mod chrome_text;

#[path = "emulator.rs"]
pub mod emulator;
