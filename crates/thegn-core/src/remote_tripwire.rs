//! The remote-mode tripwire: no local database, no local git, no local forge.
//!
//! A terminal UI attached to a remote server (`thegn --connect …`) must draw
//! only what that server sends. Opening the local state database, or running
//! `git` or `gh` against the local machine, would mix two machines' state on
//! one screen and write to a state directory the user did not ask to use.
//!
//! The host arms the tripwire once, before anything else runs. From then on the
//! seams that open the database or launch those tools report here *before* they
//! act. A development or test build panics at the call site; a release build
//! counts the call and warns once per kind, because a stray read must not take
//! a user's session down. An unarmed process pays one relaxed load per call.

use std::panic::Location;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Distinct offending call sites kept for the shutdown report.
const SITE_CAPACITY: usize = 16;

/// What a remote client must not do locally.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Forbidden {
    /// Opening the state database.
    DbOpen,
    /// Launching a `git` subprocess.
    Git,
    /// Launching a forge command-line tool (`gh`, `glab`, …).
    Forge,
}

impl Forbidden {
    const COUNT: usize = 3;

    fn label(self) -> &'static str {
        match self {
            Self::DbOpen => "Db::open",
            Self::Git => "git subprocess",
            Self::Forge => "forge call",
        }
    }
}

/// How many forbidden calls were made since the tripwire was armed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ForbiddenCounts {
    /// Database opens.
    pub db_opens: u64,
    /// `git` launches.
    pub git: u64,
    /// Forge tool launches.
    pub forge: u64,
}

struct Tripwire {
    armed: AtomicBool,
    counts: [AtomicU64; Forbidden::COUNT],
    warned: [AtomicBool; Forbidden::COUNT],
    sites: Mutex<Vec<String>>,
}

static GLOBAL: Tripwire = Tripwire::new();

impl Tripwire {
    const fn new() -> Self {
        Self {
            armed: AtomicBool::new(false),
            counts: [const { AtomicU64::new(0) }; Forbidden::COUNT],
            warned: [const { AtomicBool::new(false) }; Forbidden::COUNT],
            sites: Mutex::new(Vec::new()),
        }
    }

    /// Count one call. `None` when the tripwire is not armed; otherwise the
    /// message, and whether this is the first call of its kind.
    fn count(&self, kind: Forbidden, at: &Location<'_>) -> Option<(String, bool)> {
        if !self.armed.load(Ordering::Relaxed) {
            return None;
        }
        self.counts[kind as usize].fetch_add(1, Ordering::Relaxed);
        let message = format!(
            "{} in remote mode at {}:{}",
            kind.label(),
            at.file(),
            at.line()
        );
        let mut sites = self
            .sites
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if sites.len() < SITE_CAPACITY && !sites.contains(&message) {
            sites.push(message.clone());
        }
        let first = !self.warned[kind as usize].swap(true, Ordering::Relaxed);
        Some((message, first))
    }

    fn note(&self, kind: Forbidden, at: &Location<'_>) {
        let Some((message, first)) = self.count(kind, at) else {
            return;
        };
        if cfg!(any(test, debug_assertions)) {
            panic!("{message}");
        }
        if first {
            tracing::warn!(target: "thegn::remote", "{message}");
        }
    }

    fn counts(&self) -> ForbiddenCounts {
        let of = |kind: Forbidden| self.counts[kind as usize].load(Ordering::Relaxed);
        ForbiddenCounts {
            db_opens: of(Forbidden::DbOpen),
            git: of(Forbidden::Git),
            forge: of(Forbidden::Forge),
        }
    }
}

/// Forbid local database, git and forge access for the rest of this process.
/// Called once, by a terminal UI that attaches to a remote server.
pub fn arm() {
    GLOBAL.armed.store(true, Ordering::Relaxed);
}

/// Report a call that a remote client must not make, before making it.
///
/// # Panics
///
/// In a build with debug assertions, when the tripwire is armed.
pub fn note(kind: Forbidden, at: &'static Location<'static>) {
    GLOBAL.note(kind, at);
}

/// Forbidden calls made since [`arm`].
pub fn counts() -> ForbiddenCounts {
    GLOBAL.counts()
}

/// The first distinct offending call sites, for a diagnostic line.
pub fn sites() -> Vec<String> {
    GLOBAL
        .sites
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Each test owns a tripwire: arming the process-wide one would make every
    // other database or git test running beside it panic.
    fn armed() -> Tripwire {
        let wire = Tripwire::new();
        wire.armed.store(true, Ordering::Relaxed);
        wire
    }

    #[test]
    #[should_panic(expected = "Db::open in remote mode at ")]
    fn forbidden_open_panics_in_debug() {
        armed().note(Forbidden::DbOpen, Location::caller());
    }

    #[test]
    #[should_panic(expected = "git subprocess in remote mode at ")]
    fn forbidden_git_panics_in_debug() {
        armed().note(Forbidden::Git, Location::caller());
    }

    #[test]
    fn forbidden_counter_counts() {
        let wire = armed();
        let here = Location::caller();
        let (message, first) = wire.count(Forbidden::DbOpen, here).expect("armed");
        assert_eq!(
            message,
            format!("Db::open in remote mode at {}:{}", here.file(), here.line())
        );
        assert!(first, "the first call of a kind is the one that warns");
        let (_, again) = wire.count(Forbidden::DbOpen, here).expect("armed");
        assert!(!again, "later calls only count");
        wire.count(Forbidden::Forge, here).expect("armed");
        assert_eq!(
            wire.counts(),
            ForbiddenCounts {
                db_opens: 2,
                git: 0,
                forge: 1
            }
        );
        assert_eq!(wire.sites.lock().unwrap().len(), 2, "sites are distinct");
    }

    #[test]
    fn an_unarmed_tripwire_neither_counts_nor_panics() {
        let wire = Tripwire::new();
        wire.note(Forbidden::Git, Location::caller());
        assert_eq!(wire.counts(), ForbiddenCounts::default());
    }
}
