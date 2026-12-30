//! Credentials a launcher handed over outside the environment (THE-4634).
//!
//! Linux shows the environment a process was exec'd with to its own uid in
//! `/proc/<pid>/environ`. Setting a handed-over secret as an ordinary variable
//! would hide it from this process's file, but every child that inherits the
//! environment would then show it in its own. Such values therefore stay in
//! this in-process store. Code that resolves a credential by variable name
//! reads it with [`var`] or [`var_os`], which fall back to the environment, so
//! an ordinary launch behaves as before.
//!
//! Children get nothing by default. [`grant`] and [`hand_to_self_bridge`] are
//! the two deliberate exceptions.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::process::Command;
use std::sync::{OnceLock, PoisonError, RwLock};

static HANDED_OFF: RwLock<BTreeMap<OsString, OsString>> = RwLock::new(BTreeMap::new());

/// The variables `gh` takes a token from.
pub const GH_TOKEN_VARS: &[&str] = &[
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
];

/// Hidden subcommands that thegn runs as its own child to reach a provider.
/// Each resolves the provider credential itself.
const SELF_BRIDGES: &[&str] = &[
    "sprite-exec",
    "sprite-proxy",
    "vercel-exec",
    "vps-ssh",
    "machine0-ssh",
];

/// Passes serialized records to one child without using its environment.
pub type BridgeHandoff = fn(&mut Command, &[u8]) -> std::io::Result<()>;
static BRIDGE_HANDOFF: OnceLock<BridgeHandoff> = OnceLock::new();

/// Keep `vars` in this process, out of the environment.
pub fn adopt(vars: impl IntoIterator<Item = (OsString, OsString)>) {
    HANDED_OFF
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .extend(vars);
}

/// Like [`std::env::var_os`], but a handed-over value wins.
pub fn var_os(name: impl AsRef<OsStr>) -> Option<OsString> {
    let name = name.as_ref();
    let handed_off = HANDED_OFF
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .get(name)
        .cloned();
    handed_off.or_else(|| std::env::var_os(name))
}

/// Like `std::env::var(name).ok()`, but a handed-over value wins.
pub fn var(name: impl AsRef<OsStr>) -> Option<String> {
    var_os(name)?.into_string().ok()
}

/// Drop a handed-over value. The environment is not touched.
pub fn forget(name: impl AsRef<OsStr>) {
    HANDED_OFF
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(name.as_ref());
}

/// The handed-over variables that are valid UTF-8.
pub fn vars() -> Vec<(String, String)> {
    HANDED_OFF
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter_map(|(name, value)| Some((name.to_str()?.to_owned(), value.to_str()?.to_owned())))
        .collect()
}

/// Set the handed-over values of `names` on one command, for an outside tool
/// that takes its credential only from a variable.
///
/// That child's `/proc/<pid>/environ` shows them while it runs, so name only
/// what the tool needs. A value already in the environment is inherited as
/// usual and not touched here.
pub fn grant(command: &mut Command, names: &[&str]) {
    let handed_off = HANDED_OFF.read().unwrap_or_else(PoisonError::into_inner);
    for name in names {
        if let Some(value) = handed_off.get(OsStr::new(name)) {
            command.env(name, value);
        }
    }
}

/// Install the per-OS way to give a child records without its environment.
/// The first one wins.
pub fn install_bridge_handoff(handoff: BridgeHandoff) {
    if BRIDGE_HANDOFF.set(handoff).is_err() {
        tracing::debug!("the child secret handoff is already installed");
    }
}

/// Give the handed-over values to `command` when it runs one of thegn's own
/// provider bridges. Any other command is left alone.
pub fn hand_to_self_bridge(command: &mut Command) {
    let Some(handoff) = BRIDGE_HANDOFF.get() else {
        return;
    };
    let Some(records) = records() else {
        return;
    };
    if !is_self_bridge(command, &crate::util::self_exe_str()) {
        return;
    }
    if let Err(error) = handoff(command, &records) {
        tracing::warn!(%error, "could not hand secrets to a provider bridge");
    }
}

/// Every held value as NUL-terminated `NAME=VALUE` records, `None` when empty.
fn records() -> Option<Vec<u8>> {
    let handed_off = HANDED_OFF.read().unwrap_or_else(PoisonError::into_inner);
    if handed_off.is_empty() {
        return None;
    }
    let mut records = Vec::new();
    for (name, value) in handed_off.iter() {
        records.extend_from_slice(name.as_encoded_bytes());
        records.push(b'=');
        records.extend_from_slice(value.as_encoded_bytes());
        records.push(0);
    }
    Some(records)
}

fn is_self_bridge(command: &Command, self_exe: &str) -> bool {
    command.get_program() == OsStr::new(self_exe)
        && command
            .get_args()
            .next()
            .and_then(OsStr::to_str)
            .is_some_and(|verb| SELF_BRIDGES.contains(&verb))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn explicit(command: &Command, name: &str) -> Option<OsString> {
        command
            .get_envs()
            .find(|(key, _)| *key == OsStr::new(name))
            .and_then(|(_, value)| value.map(OsStr::to_os_string))
    }

    #[test]
    fn handed_over_values_resolve_without_entering_the_environment() {
        const NAME: &str = "THEGN_TEST_4634_LOOKUP_TOKEN";
        assert_eq!(var(NAME), None);
        adopt([(NAME.into(), "handed-over".into())]);
        assert_eq!(var(NAME).as_deref(), Some("handed-over"));
        assert_eq!(std::env::var_os(NAME), None);
        assert!(vars().contains(&(NAME.to_owned(), "handed-over".to_owned())));
        forget(NAME);
        assert_eq!(var_os(NAME), None);
        // Names that were never handed over still come from the environment.
        assert_eq!(
            var_os("CARGO_MANIFEST_DIR"),
            std::env::var_os("CARGO_MANIFEST_DIR")
        );
    }

    #[test]
    fn only_granted_names_reach_a_command() {
        const WANTED: &str = "THEGN_TEST_4634_WANTED_TOKEN";
        const OTHER: &str = "THEGN_TEST_4634_OTHER_TOKEN";
        adopt([
            (WANTED.into(), "wanted".into()),
            (OTHER.into(), "other".into()),
        ]);
        let mut command = Command::new("helper");
        grant(&mut command, &[WANTED, "THEGN_TEST_4634_ABSENT_TOKEN"]);
        assert_eq!(explicit(&command, WANTED), Some("wanted".into()));
        assert_eq!(command.get_envs().count(), 1);
        forget(WANTED);
        forget(OTHER);
    }

    #[test]
    fn only_the_own_provider_bridges_qualify_for_the_handoff() {
        let qualifies = |program: &str, args: &[&str]| {
            let mut command = Command::new(program);
            command.args(args);
            is_self_bridge(&command, "/opt/thegn")
        };
        assert!(qualifies("/opt/thegn", &["sprite-exec", "box", "--"]));
        assert!(!qualifies("/opt/thegn", &["session", "list"]));
        assert!(!qualifies("/opt/thegn", &[]));
        assert!(!qualifies("/tmp/other", &["sprite-exec", "box"]));
    }
}
