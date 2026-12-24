//! The pure half of the daemon-skew rule: which [`OpenSpec`] fields carry a
//! security property, and whether an open reply acknowledged them. The
//! contract and its rationale are documented on the daemon side, in
//! `thegn_svc::control::open_fields`; both `ControlClient::open` and
//! `thegn-client` enforce it from here.

use crate::control_dto::OpenSpec;

/// A security-relevant `OpenSpec` extension, named by its `OpenSpec` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OpenField {
    /// `env_scrub` (WS02-P4-15): the backend's env removal/clearing.
    EnvScrub,
    /// `egress_lease` (WS04-P2-09): the egress lease the session is bound to.
    EgressLease,
    /// `shell` (WS09-P5-05): a shell intent resolved by the daemon.
    Shell,
    /// `secret_env_file_path`: daemon-owned cleanup after PTY spawn acceptance.
    SecretEnvFile,
}

impl OpenField {
    /// Every security-relevant field, in a stable order.
    pub const ALL: [OpenField; 4] = [
        OpenField::EnvScrub,
        OpenField::EgressLease,
        OpenField::Shell,
        OpenField::SecretEnvFile,
    ];

    /// The field's `OpenSpec` property name, as echoed in `honoured`.
    pub const fn as_str(self) -> &'static str {
        match self {
            OpenField::EnvScrub => "env_scrub",
            OpenField::EgressLease => "egress_lease",
            OpenField::Shell => "shell",
            OpenField::SecretEnvFile => "secret_env_file_path",
        }
    }
}

/// The security-relevant fields an [`OpenSpec`] sets, which the daemon must
/// echo in the open reply's `honoured`.
pub trait OpenSpecSecurity {
    /// The security-relevant fields this spec sets.
    fn security_fields(&self) -> Vec<OpenField>;
}

impl OpenSpecSecurity for OpenSpec {
    fn security_fields(&self) -> Vec<OpenField> {
        if self.secret_env_file_path.is_some() {
            vec![OpenField::SecretEnvFile]
        } else {
            Vec::new()
        }
    }
}

/// The `OpenSpec` properties that existed before the sandbox + remote
/// programme (main at `cbf36fe3a`). None carries a programme security property.
pub const PRE_PROGRAMME_FIELDS: &[&str] = &[
    "argv",
    "cwd",
    "env",
    "rows",
    "cols",
    "worktree",
    "agent",
    "adopt",
    "already_capped",
    "automation_origin",
];

/// `OpenSpec` properties added since the programme began that carry no
/// security property, each with the reason. A new property must be listed
/// here or in [`OpenField::ALL`].
pub const NON_SECURITY_FIELDS: &[(&str, &str)] = &[
    (
        "pane_request_id",
        "compositor launch-telemetry correlation token; never gates or alters the session",
    ),
    (
        "program",
        "names a daemon-resolved program (e.g. the TUI) with no caller argv; scope is that of a \
         raw sessions.open, env is limited to SESSION_PROGRAM_ENV_ALLOWLIST, and the Lead \
         confinement refuses it",
    ),
    (
        "parent_session",
        "lineage and kill-cascade hint only; the daemon ignores it unless it names a live \
         session, and an older daemon that drops it opens a normal, unlinked session",
    ),
];

/// The refusal returned when the daemon did not echo a security-relevant field
/// the client sent: the running daemon predates it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonSkew {
    /// The sent fields the daemon did not echo, in the order they were sent.
    pub missing: Vec<OpenField>,
}

impl DaemonSkew {
    /// The stable refusal id.
    pub const ID: &'static str = "daemon-skew";
}

impl std::fmt::Display for DaemonSkew {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let fields = self
            .missing
            .iter()
            .map(|field| format!("`{}`", field.as_str()))
            .collect::<Vec<_>>()
            .join(", ");
        write!(
            f,
            "{}: the running pane daemon predates {fields}; restart it",
            Self::ID
        )
    }
}

impl std::error::Error for DaemonSkew {}

/// Pure: every field in `sent` must appear in the daemon's `honoured` echo.
/// Names in `honoured` that the client did not send (or does not know) are
/// ignored.
pub fn check_honoured(sent: &[OpenField], honoured: &[String]) -> Result<(), DaemonSkew> {
    let mut missing: Vec<OpenField> = Vec::new();
    for field in sent {
        if !honoured.iter().any(|name| name == field.as_str()) && !missing.contains(field) {
            missing.push(*field);
        }
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(DaemonSkew { missing })
    }
}
