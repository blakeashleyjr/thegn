//! Host test helpers used by daemon tests while the daemon remains in the host crate.

pub(crate) use crate::testenv::{EnvVarGuard, IsolatedState, refuse_real_state_write};
