//! Claude Cloud session dispatch through the installed Claude CLI or routine API.

pub mod cli;
pub mod errors;
pub mod routine;

pub use cli::{DispatchOpts, DispatchOutcome, dispatch, send};
