//! Small, target-independent SBPL writer shared by Seatbelt callers.
//!
//! Keep policy construction in callers; this module owns the operation
//! vocabulary and deterministic rendering. Dynamic plugin paths retain the
//! historical quoted-path form until the parameterized pane policy lands.

use std::path::PathBuf;

/// SBPL operations this writer recognizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Op {
    FileReadAll,
    FileReadData,
    FileReadMetadata,
    FileWriteAll,
    FileIoctl,
    FileMapExecutable,
    ProcessExec,
    ProcessFork,
    ProcessInfoAll,
    Signal,
    SysctlRead,
    SysctlWrite,
    MachLookup,
    IpcPosixShm,
    IpcPosixSem,
    IokitOpen,
    IokitGetProperties,
    NetworkOutbound,
    NetworkInbound,
    NetworkBind,
    SystemSocket,
    PseudoTty,
    UserPreferenceRead,
}

impl Op {
    /// The SBPL spelling of this operation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FileReadAll => "file-read*",
            Self::FileReadData => "file-read-data",
            Self::FileReadMetadata => "file-read-metadata",
            Self::FileWriteAll => "file-write*",
            Self::FileIoctl => "file-ioctl",
            Self::FileMapExecutable => "file-map-executable",
            Self::ProcessExec => "process-exec",
            Self::ProcessFork => "process-fork",
            Self::ProcessInfoAll => "process-info*",
            Self::Signal => "signal",
            Self::SysctlRead => "sysctl-read",
            Self::SysctlWrite => "sysctl-write",
            Self::MachLookup => "mach-lookup",
            Self::IpcPosixShm => "ipc-posix-shm",
            Self::IpcPosixSem => "ipc-posix-sem",
            Self::IokitOpen => "iokit-open",
            Self::IokitGetProperties => "iokit-get-properties",
            Self::NetworkOutbound => "network-outbound",
            Self::NetworkInbound => "network-inbound",
            Self::NetworkBind => "network-bind",
            Self::SystemSocket => "system-socket",
            Self::PseudoTty => "pseudo-tty",
            Self::UserPreferenceRead => "user-preference-read",
        }
    }

    /// Every operation accepted by the writer.
    pub const ALL: [Self; 23] = [
        Self::FileReadAll,
        Self::FileReadData,
        Self::FileReadMetadata,
        Self::FileWriteAll,
        Self::FileIoctl,
        Self::FileMapExecutable,
        Self::ProcessExec,
        Self::ProcessFork,
        Self::ProcessInfoAll,
        Self::Signal,
        Self::SysctlRead,
        Self::SysctlWrite,
        Self::MachLookup,
        Self::IpcPosixShm,
        Self::IpcPosixSem,
        Self::IokitOpen,
        Self::IokitGetProperties,
        Self::NetworkOutbound,
        Self::NetworkInbound,
        Self::NetworkBind,
        Self::SystemSocket,
        Self::PseudoTty,
        Self::UserPreferenceRead,
    ];
}

/// An allow or deny action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Allow,
    Deny,
}

impl Action {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
        }
    }
}

/// A path filter. These strings are quoted as SBPL string literals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Filter {
    Literal(String),
    Subpath(String),
}

/// One rendered policy rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub action: Action,
    pub ops: Vec<Op>,
    pub filters: Vec<Filter>,
}

/// An ordered SBPL profile.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Profile {
    pub rules: Vec<Rule>,
}

/// Errors returned when a profile cannot be represented safely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SbplError {
    /// A literal contains a quote, backslash, or control character.
    BadLiteral(String),
    /// A path cannot be represented as a UTF-8 SBPL string.
    NotUtf8(String),
    /// A literal contains a control character.
    ControlCharacter(String),
    /// A dynamic outbound network rule has no destination filter.
    UnfilteredOutbound,
}

impl std::fmt::Display for SbplError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadLiteral(value) => {
                write!(f, "SBPL literal contains an unsafe character: {value:?}")
            }
            Self::NotUtf8(path) => {
                write!(f, "plugin sandbox path is not valid UTF-8: {path}")
            }
            Self::ControlCharacter(path) => {
                write!(f, "plugin sandbox path contains a control character: {path}")
            }
            Self::UnfilteredOutbound => {
                f.write_str("unfiltered network-outbound is never emitted")
            }
        }
    }
}

impl std::error::Error for SbplError {}

/// Quote a fixed SBPL literal, refusing characters that can alter its syntax.
pub fn quote_literal(value: &str) -> Result<String, SbplError> {
    if value
        .chars()
        .any(|ch| matches!(ch, '"' | '\\') || ch.is_control())
    {
        return Err(SbplError::BadLiteral(value.to_owned()));
    }
    Ok(format!("\"{value}\""))
}

fn quote_escaped(value: &str) -> Result<String, SbplError> {
    let mut out = String::from("\"");
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            ch if ch.is_control() => {
                return Err(SbplError::ControlCharacter(value.to_owned()));
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
    Ok(out)
}

/// Render an ordered profile, rejecting unfiltered `network-outbound` rules.
pub fn render(profile: &Profile) -> Result<String, SbplError> {
    let mut out = String::from("(version 1)\n");
    for rule in &profile.rules {
        if rule.ops.is_empty() {
            return Err(SbplError::BadLiteral("rule has no operations".to_owned()));
        }
        if rule.ops.contains(&Op::NetworkOutbound) && rule.filters.is_empty() {
            return Err(SbplError::UnfilteredOutbound);
        }
        out.push('(');
        out.push_str(rule.action.as_str());
        for op in &rule.ops {
            out.push(' ');
            out.push_str(op.as_str());
        }
        for filter in &rule.filters {
            out.push_str("\n    ");
            match filter {
                Filter::Literal(value) => {
                    out.push_str("(literal ");
                    out.push_str(&quote_escaped(value)?);
                    out.push(')');
                }
                Filter::Subpath(value) => {
                    out.push_str("(subpath ");
                    out.push_str(&quote_escaped(value)?);
                    out.push(')');
                }
            }
        }
        out.push_str("\n)\n");
    }
    Ok(out)
}

/// Render the plugin generator's path block with its established formatting.
///
/// The path inputs are converted to subpath filters; control characters remain
/// rejected and quotes/backslashes retain their historical escaped spelling.
pub fn render_path_block(operations: &str, paths: &[PathBuf]) -> Result<String, SbplError> {
    let ops = operations
        .split_whitespace()
        .map(|name| {
            Op::ALL
                .into_iter()
                .find(|op| op.as_str() == name)
                .ok_or_else(|| SbplError::BadLiteral(name.to_owned()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if paths.is_empty() {
        return Ok(String::new());
    }
    let filters = paths
        .iter()
        .map(|path| {
            path.to_str()
                .map(|value| Filter::Subpath(value.to_owned()))
                .ok_or_else(|| SbplError::NotUtf8(path.display().to_string()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let profile = Profile {
        rules: vec![Rule {
            action: Action::Allow,
            ops,
            filters,
        }],
    };
    let rendered = render(&profile)?;
    let mut lines = rendered.lines();
    let _version = lines.next();
    let mut block = lines.collect::<Vec<_>>().join("\n");
    block.push('\n');
    Ok(block)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_literal_refuses_quote_backslash_control() {
        assert_eq!(quote_literal("plain/path").unwrap(), "\"plain/path\"");
        for value in ["a\"b", "a\\b", "a\nb"] {
            assert!(matches!(quote_literal(value), Err(SbplError::BadLiteral(_))));
        }
    }

    #[test]
    fn operation_table_is_unique_and_round_trips() {
        let names = Op::ALL.map(Op::as_str);
        for (index, name) in names.iter().enumerate() {
            assert!(names[index + 1..].iter().all(|other| other != name));
            assert_eq!(Op::ALL[index].as_str(), *name);
        }
    }

    #[test]
    fn render_is_deterministic() {
        let profile = Profile {
            rules: vec![Rule {
                action: Action::Allow,
                ops: vec![Op::FileReadAll],
                filters: vec![Filter::Subpath("/tmp/tree".to_owned())],
            }],
        };
        assert_eq!(render(&profile), render(&profile));
    }

    #[test]
    fn unfiltered_network_outbound_rejected() {
        let profile = Profile {
            rules: vec![Rule {
                action: Action::Allow,
                ops: vec![Op::NetworkOutbound],
                filters: Vec::new(),
            }],
        };
        assert_eq!(render(&profile), Err(SbplError::UnfilteredOutbound));
    }

    #[test]
    fn plugin_profile_unchanged_by_refactor() {
        let block = render_path_block(
            "file-read* file-map-executable process-exec",
            &[PathBuf::from("/tmp/a\"b\\c")],
        )
        .unwrap();
        assert_eq!(
            block,
            "(allow file-read* file-map-executable process-exec\n    \
             (subpath \"/tmp/a\\\"b\\\\c\")\n)\n"
        );
    }
}
