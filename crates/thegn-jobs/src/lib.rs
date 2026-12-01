//! Runtime storage adapters for Thegn Jobs. The portable lease contract stays
//! independent of a database implementation.

mod sqlite;
pub use sqlite::{Attempt, AttemptRecord, AttemptUsage, CommitOutcome, Queue, QueueError};
