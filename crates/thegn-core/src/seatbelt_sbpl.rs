//! Small, target-independent SBPL writer shared by Seatbelt callers.
//!
//! Keep policy construction in callers; this module owns the operation
//! vocabulary and deterministic rendering. Dynamic plugin paths retain the
//! historical quoted-path form until the parameterized pane policy lands.

use std::path::PathBuf;

/// SBPL operations this writer recognizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Op {
    Default,
    FileReadAll,
    FileReadData,
    FileReadMetadata,
    FileWriteAll,
    FileWriteData,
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
    NetworkAll,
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
            Self::Default => "default",
            Self::FileReadAll => "file-read*",
            Self::FileReadData => "file-read-data",
            Self::FileReadMetadata => "file-read-metadata",
            Self::FileWriteAll => "file-write*",
            Self::FileWriteData => "file-write-data",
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
            Self::NetworkAll => "network*",
            Self::NetworkInbound => "network-inbound",
            Self::NetworkBind => "network-bind",
            Self::SystemSocket => "system-socket",
            Self::PseudoTty => "pseudo-tty",
            Self::UserPreferenceRead => "user-preference-read",
        }
    }

    /// Every operation accepted by the writer.
    pub const ALL: [Self; 26] = [
        Self::Default,
        Self::FileReadAll,
        Self::FileReadData,
        Self::FileReadMetadata,
        Self::FileWriteAll,
        Self::FileWriteData,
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
        Self::NetworkAll,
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
    Regex(&'static str),
    Param(ParamKey),
    RemoteIp(IpHost),
    LocalIp(IpHost),
    RemoteUnixSocket(Box<Filter>),
    Path(Box<Filter>),
    GlobalName(String),
    GlobalNameRegex(&'static str),
    SysctlName(&'static str),
    SysctlPrefix(&'static str),
    IokitUserClientClass(&'static str),
    SocketDomain(SocketDomain),
    PreferenceDomain(&'static str),
    TargetSameSandbox,
    RequireAll(Vec<Filter>),
    Extension(&'static str),
}

/// A validated key used to pass an opaque value to SBPL with `-D`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ParamKey(String);

impl ParamKey {
    /// Create a key matching `[A-Z][A-Z0-9_]{0,31}`.
    pub fn new(value: impl Into<String>) -> Result<Self, SbplError> {
        let value = value.into();
        let mut chars = value.chars();
        let valid_first = chars.next().is_some_and(|ch| ch.is_ascii_uppercase());
        if !valid_first
            || value.len() > 32
            || !chars.all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_')
        {
            return Err(SbplError::BadParamKey(value));
        }
        Ok(Self(value))
    }

    /// Return the validated key spelling.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// An IP host filter accepted by the WS05 policy grammar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpHost {
    Any,
    Localhost(u16),
    LocalhostAny,
}

/// IP socket domains supported by the writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketDomain {
    Inet,
    Inet6,
    Unix,
}

impl SocketDomain {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Inet => "AF_INET",
            Self::Inet6 => "AF_INET6",
            Self::Unix => "AF_UNIX",
        }
    }
}

/// One rendered policy rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub action: Action,
    pub ops: Vec<Op>,
    pub filters: Vec<Filter>,
    pub tagged: bool,
}

/// An ordered SBPL profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub deny_default: bool,
    pub tag: Option<String>,
    pub params: Vec<(ParamKey, String)>,
    pub rules: Vec<Rule>,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            deny_default: true,
            tag: None,
            params: Vec::new(),
            rules: Vec::new(),
        }
    }
}

/// Errors returned when a profile cannot be represented safely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SbplError {
    /// A literal contains a quote, backslash, or control character.
    BadLiteral(String),
    /// A sandbox path grant overlaps a path that must remain protected.
    PathOverlap(String),
    /// A path cannot be represented as a UTF-8 SBPL string.
    NotUtf8(String),
    /// A literal contains a control character.
    ControlCharacter(String),
    /// A dynamic outbound network rule has no destination filter.
    UnfilteredOutbound,
    /// A rule has no operations.
    EmptyOperations,
    /// A parameter value contains NUL and cannot be passed with `-D`.
    NulInParam,
    /// A filter is not valid in the position where it was used.
    InvalidFilter,
    /// A tagged rule needs a profile tag.
    MissingTag,
    /// A parameter key does not match `[A-Z][A-Z0-9_]{0,31}`.
    BadParamKey(String),
}

impl std::fmt::Display for SbplError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadLiteral(value) => {
                write!(f, "SBPL literal contains an unsafe character: {value:?}")
            }
            Self::PathOverlap(value) => {
                write!(f, "Seatbelt path grant overlaps a protected path: {value}")
            }
            // Plugin admission allowlists the manifest's `fs:` target, but a
            // valid grant such as `fs:/tmp/grant` can canonicalize to an
            // attacker-controlled filename holding ESC, newline or non-UTF-8
            // bytes on filesystems that permit them. Quote both spellings so
            // the message cannot drive the terminal or forge log lines when
            // it reaches the UI.
            Self::NotUtf8(path) => {
                write!(f, "SBPL path is not valid UTF-8: {path:?}")
            }
            Self::ControlCharacter(path) => {
                write!(
                    f,
                    "plugin sandbox path contains a control character: {path:?}"
                )
            }
            Self::UnfilteredOutbound => f.write_str("unfiltered network-outbound is never emitted"),
            Self::EmptyOperations => f.write_str("SBPL rule has no operations"),
            Self::NulInParam => f.write_str("SBPL parameter value contains NUL"),
            Self::InvalidFilter => f.write_str("SBPL filter is not valid in this position"),
            Self::MissingTag => f.write_str("tagged SBPL rule requires a profile tag"),
            Self::BadParamKey(key) => write!(f, "SBPL parameter key is invalid: {key:?}"),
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

fn quote_regex(value: &str) -> Result<String, SbplError> {
    if value.chars().any(|ch| ch == '"' || ch.is_control()) {
        return Err(SbplError::BadLiteral(value.to_owned()));
    }
    Ok(format!("#\"{value}\""))
}

/// Render an ordered profile, rejecting unfiltered `network-outbound` rules.
pub fn render(profile: &Profile) -> Result<String, SbplError> {
    let mut out = String::from("(version 1)\n");
    if profile.deny_default {
        out.push_str("(deny default");
        if let Some(tag) = &profile.tag {
            out.push_str(" (with message ");
            out.push_str(&quote_escaped(tag)?);
            out.push(')');
        }
        out.push_str(")\n");
    }
    for (_, value) in &profile.params {
        if value.contains('\0') {
            return Err(SbplError::NulInParam);
        }
    }
    for rule in &profile.rules {
        if rule.ops.is_empty() {
            return Err(SbplError::EmptyOperations);
        }
        // `network*` covers `network-outbound`, so an unfiltered allow of it is
        // the same blanket egress grant under another spelling.
        let outbound = rule.ops.contains(&Op::NetworkOutbound)
            || (rule.action == Action::Allow && rule.ops.contains(&Op::NetworkAll));
        if outbound && rule.filters.is_empty() {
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
            render_filter(filter, &mut out)?;
        }
        if rule.tagged {
            let tag = profile.tag.as_ref().ok_or(SbplError::MissingTag)?;
            out.push_str("\n    (with message ");
            out.push_str(&quote_escaped(tag)?);
            out.push(')');
        }
        out.push_str("\n)\n");
    }
    Ok(out)
}

/// Convert profile parameters to the `-D KEY=VALUE` arguments for
/// `sandbox-exec`, preserving declaration order.
pub fn render_parameters(profile: &Profile) -> Result<Vec<String>, SbplError> {
    profile
        .params
        .iter()
        .map(|(key, value)| {
            if value.contains('\0') {
                Err(SbplError::NulInParam)
            } else {
                Ok(format!("{}={value}", key.as_str()))
            }
        })
        .collect()
}

/// Render one rule without the profile header, preserving the established rule
/// formatting for callers that combine independently rendered sections.
pub fn render_rule(rule: &Rule) -> Result<String, SbplError> {
    render_rule_with_tag(rule, None)
}

/// Render a rule with an optional message tag for callers that build a
/// profile from ordered, independently rendered rules.
pub fn render_rule_with_tag(rule: &Rule, tag: Option<&str>) -> Result<String, SbplError> {
    let profile = Profile {
        deny_default: false,
        tag: tag.map(str::to_owned),
        params: Vec::new(),
        rules: vec![rule.clone()],
    };
    let rendered = render(&profile)?;
    Ok(rendered
        .strip_prefix("(version 1)\n")
        .unwrap_or(&rendered)
        .to_owned())
}

fn render_filter(filter: &Filter, out: &mut String) -> Result<(), SbplError> {
    match filter {
        Filter::Literal(value) => render_quoted_form("literal", value, out)?,
        Filter::Subpath(value) => render_quoted_form("subpath", value, out)?,
        Filter::Regex(value) => render_regex_form("regex", value, out)?,
        Filter::Param(key) => {
            out.push_str("(param ");
            out.push_str(&quote_escaped(key.as_str())?);
            out.push(')');
        }
        Filter::RemoteIp(host) => render_ip("remote", *host, out),
        Filter::LocalIp(host) => render_ip("local", *host, out),
        Filter::RemoteUnixSocket(filter) => {
            if !matches!(
                filter.as_ref(),
                Filter::Literal(_) | Filter::Subpath(_) | Filter::Param(_)
            ) {
                return Err(SbplError::InvalidFilter);
            }
            out.push_str("(remote unix-socket ");
            render_filter(filter, out)?;
            out.push(')');
        }
        Filter::Path(filter) => {
            if !matches!(
                filter.as_ref(),
                Filter::Literal(_) | Filter::Subpath(_) | Filter::Param(_)
            ) {
                return Err(SbplError::InvalidFilter);
            }
            out.push_str("(path ");
            render_filter(filter, out)?;
            out.push(')');
        }
        Filter::GlobalName(value) => render_quoted_form("global-name", value, out)?,
        Filter::GlobalNameRegex(value) => render_regex_form("global-name-regex", value, out)?,
        Filter::SysctlName(value) => render_quoted_form("sysctl-name", value, out)?,
        Filter::SysctlPrefix(value) => render_quoted_form("sysctl-name-prefix", value, out)?,
        Filter::IokitUserClientClass(value) => {
            render_quoted_form("iokit-user-client-class", value, out)?
        }
        Filter::SocketDomain(domain) => {
            out.push_str("(socket-domain ");
            out.push_str(domain.as_str());
            out.push(')');
        }
        Filter::PreferenceDomain(value) => render_quoted_form("preference-domain", value, out)?,
        Filter::TargetSameSandbox => out.push_str("(target same-sandbox)"),
        Filter::RequireAll(filters) => {
            if filters.is_empty() {
                return Err(SbplError::InvalidFilter);
            }
            out.push_str("(require-all");
            for item in filters {
                out.push(' ');
                render_filter(item, out)?;
            }
            out.push(')');
        }
        Filter::Extension(value) => render_quoted_form("extension", value, out)?,
    }
    Ok(())
}

fn render_quoted_form(head: &str, value: &str, out: &mut String) -> Result<(), SbplError> {
    out.push('(');
    out.push_str(head);
    out.push(' ');
    out.push_str(&quote_escaped(value)?);
    out.push(')');
    Ok(())
}

fn render_regex_form(head: &str, value: &str, out: &mut String) -> Result<(), SbplError> {
    out.push('(');
    out.push_str(head);
    out.push(' ');
    out.push_str(&quote_regex(value)?);
    out.push(')');
    Ok(())
}

fn render_ip(direction: &str, host: IpHost, out: &mut String) {
    out.push('(');
    out.push_str(direction);
    out.push_str(" ip ");
    let value = match host {
        IpHost::Any => "*:*".to_owned(),
        IpHost::Localhost(port) => format!("localhost:{port}"),
        IpHost::LocalhostAny => "localhost:*".to_owned(),
    };
    out.push_str(&format!("\"{value}\""));
    out.push(')');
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
        deny_default: false,
        tag: None,
        params: Vec::new(),
        rules: vec![Rule {
            action: Action::Allow,
            ops,
            filters,
            tagged: false,
        }],
    };
    render_rule(&profile.rules[0])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_literal_refuses_quote_backslash_control() {
        assert_eq!(quote_literal("plain/path").unwrap(), "\"plain/path\"");
        for value in ["a\"b", "a\\b", "a\nb"] {
            assert!(matches!(
                quote_literal(value),
                Err(SbplError::BadLiteral(_))
            ));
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
            deny_default: true,
            tag: None,
            params: Vec::new(),
            rules: vec![Rule {
                action: Action::Allow,
                ops: vec![Op::FileReadAll],
                filters: vec![Filter::Subpath("/tmp/tree".to_owned())],
                tagged: false,
            }],
        };
        let left = render(&profile).unwrap();
        let right = render(&profile).unwrap();
        assert_eq!(left, right);
    }

    #[test]
    fn unfiltered_network_outbound_rejected() {
        let profile = Profile {
            deny_default: true,
            tag: None,
            params: Vec::new(),
            rules: vec![Rule {
                action: Action::Allow,
                ops: vec![Op::NetworkOutbound],
                filters: Vec::new(),
                tagged: false,
            }],
        };
        assert_eq!(render(&profile), Err(SbplError::UnfilteredOutbound));
    }

    #[test]
    fn unfiltered_network_wildcard_allow_rejected() {
        let rule = |action| Rule {
            action,
            ops: vec![Op::NetworkAll],
            filters: Vec::new(),
            tagged: false,
        };
        // `allow network*` includes outbound: the same blanket egress grant.
        assert_eq!(
            render_rule(&rule(Action::Allow)),
            Err(SbplError::UnfilteredOutbound)
        );
        // A blanket deny stays expressible (the lead sandbox relies on it).
        assert_eq!(
            render_rule(&rule(Action::Deny)).unwrap(),
            "(deny network*\n)\n"
        );
    }

    #[test]
    fn complete_profile_has_deny_default_and_tagged_header() {
        assert_eq!(
            render(&Profile::default()).unwrap(),
            "(version 1)\n(deny default)\n"
        );
        let profile = Profile {
            tag: Some("thegn:run-1".to_owned()),
            ..Profile::default()
        };
        assert_eq!(
            render(&profile).unwrap(),
            "(version 1)\n(deny default (with message \"thegn:run-1\"))\n"
        );
        let tagged = Rule {
            action: Action::Deny,
            ops: vec![Op::FileWriteAll],
            filters: vec![Filter::Subpath("/tmp/secret".to_owned())],
            tagged: true,
        };
        assert_eq!(render_rule(&tagged), Err(SbplError::MissingTag));
        assert_eq!(
            render_rule_with_tag(&tagged, Some("thegn:run-1")).unwrap(),
            "(deny file-write*\n    (subpath \"/tmp/secret\")\n    (with message \"thegn:run-1\")\n)\n"
        );
    }

    #[test]
    fn param_key_grammar_and_parameter_arguments() {
        assert_eq!(ParamKey::new("P_RO_0").unwrap().as_str(), "P_RO_0");
        for key in [
            "",
            "lower",
            "1BAD",
            "BAD-KEY",
            "ABCDEFGHIJKLMNOPQRSTUVWXYZ1234567",
        ] {
            assert!(matches!(ParamKey::new(key), Err(SbplError::BadParamKey(_))));
        }
        let profile = Profile {
            params: vec![(ParamKey::new("P_RO_0").unwrap(), "/a path".to_owned())],
            ..Profile::default()
        };
        assert_eq!(render_parameters(&profile).unwrap(), ["P_RO_0=/a path"]);
        let nul = Profile {
            params: vec![(ParamKey::new("P").unwrap(), "a\0b".to_owned())],
            ..Profile::default()
        };
        assert_eq!(render_parameters(&nul), Err(SbplError::NulInParam));
        assert_eq!(render(&nul), Err(SbplError::NulInParam));
    }

    #[test]
    fn filters_render_typed_syntax_and_escape_strings() {
        let key = ParamKey::new("TTY").unwrap();
        let rule = Rule {
            action: Action::Allow,
            ops: vec![Op::NetworkOutbound, Op::NetworkBind, Op::SystemSocket],
            filters: vec![
                Filter::RemoteIp(IpHost::Any),
                Filter::LocalIp(IpHost::Localhost(42)),
                Filter::RemoteIp(IpHost::LocalhostAny),
                Filter::LocalIp(IpHost::Localhost(0)),
                Filter::SocketDomain(SocketDomain::Inet),
                Filter::SocketDomain(SocketDomain::Inet6),
                Filter::SocketDomain(SocketDomain::Unix),
                Filter::RemoteUnixSocket(Box::new(Filter::Subpath("/tmp/a\"b\\c".to_owned()))),
                Filter::Param(key.clone()),
                Filter::Path(Box::new(Filter::Param(key))),
                Filter::Regex("^/safe$"),
                Filter::GlobalName("com.apple.test".to_owned()),
                Filter::GlobalNameRegex("^com\\.apple\\..*"),
                Filter::SysctlName("kern.osrelease"),
                Filter::SysctlPrefix("kern."),
                Filter::IokitUserClientClass("AppleKeyStoreUserClient"),
                Filter::PreferenceDomain("com.apple.test"),
                Filter::TargetSameSandbox,
                Filter::RequireAll(vec![
                    Filter::Literal("/tmp/root".to_owned()),
                    Filter::Subpath("/tmp/child".to_owned()),
                ]),
                Filter::Extension("com.apple.app-sandbox.read"),
            ],
            tagged: false,
        };
        assert_eq!(
            render_rule(&rule).unwrap(),
            "(allow network-outbound network-bind system-socket\n    (remote ip \"*:*\")\n    (local ip \"localhost:42\")\n    (remote ip \"localhost:*\")\n    (local ip \"localhost:0\")\n    (socket-domain AF_INET)\n    (socket-domain AF_INET6)\n    (socket-domain AF_UNIX)\n    (remote unix-socket (subpath \"/tmp/a\\\"b\\\\c\"))\n    (param \"TTY\")\n    (path (param \"TTY\"))\n    (regex #\"^/safe$\")\n    (global-name \"com.apple.test\")\n    (global-name-regex #\"^com\\.apple\\..*\")\n    (sysctl-name \"kern.osrelease\")\n    (sysctl-name-prefix \"kern.\")\n    (iokit-user-client-class \"AppleKeyStoreUserClient\")\n    (preference-domain \"com.apple.test\")\n    (target same-sandbox)\n    (require-all (literal \"/tmp/root\") (subpath \"/tmp/child\"))\n    (extension \"com.apple.app-sandbox.read\")\n)\n"
        );
    }

    #[test]
    fn writer_rejects_empty_operations_invalid_filters_and_control_paths() {
        let empty = Rule {
            action: Action::Allow,
            ops: Vec::new(),
            filters: Vec::new(),
            tagged: false,
        };
        assert_eq!(render_rule(&empty), Err(SbplError::EmptyOperations));
        let invalid = Rule {
            action: Action::Allow,
            ops: vec![Op::FileReadAll],
            filters: vec![Filter::RemoteUnixSocket(Box::new(Filter::RemoteIp(
                IpHost::Any,
            )))],
            tagged: false,
        };
        assert_eq!(render_rule(&invalid), Err(SbplError::InvalidFilter));
        let control = Rule {
            action: Action::Allow,
            ops: vec![Op::FileReadAll],
            filters: vec![Filter::Subpath("/tmp/bad\npath".to_owned())],
            tagged: false,
        };
        assert!(matches!(
            render_rule(&control),
            Err(SbplError::ControlCharacter(_))
        ));
        assert!(matches!(
            render_path_block("unknown-op", &[]),
            Err(SbplError::BadLiteral(_))
        ));
        assert!(matches!(
            render_path_block("unknown-op", &[PathBuf::from("/tmp/a")]),
            Err(SbplError::BadLiteral(_))
        ));
    }

    #[test]
    fn errors_quote_untrusted_paths_instead_of_echoing_control_bytes() {
        // A plugin manifest controls the path: an ESC sequence or newline in
        // it must not reach the terminal or a log line verbatim.
        let hostile = "/tmp/\u{1b}]52;c;cHduZWQ=\u{7}\nERROR forged";
        let rule = Rule {
            action: Action::Allow,
            ops: vec![Op::FileReadAll],
            filters: vec![Filter::Subpath(hostile.to_owned())],
            tagged: false,
        };
        let error = render_rule(&rule).unwrap_err();
        assert!(matches!(error, SbplError::ControlCharacter(_)));
        for message in [
            error.to_string(),
            SbplError::NotUtf8(hostile.to_owned()).to_string(),
        ] {
            assert!(
                !message.chars().any(char::is_control),
                "control byte echoed: {message:?}"
            );
            assert!(message.contains("\\u{1b}]52"), "{message}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn path_block_rejects_non_utf8_paths() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let path = PathBuf::from(OsString::from_vec(vec![b'/', b't', b'm', b'p', b'/', 0xff]));
        assert!(matches!(
            render_path_block("file-read*", &[path]),
            Err(SbplError::NotUtf8(_))
        ));
    }
}
