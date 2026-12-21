//! Pure per-device policy for paired phone tokens.
//!
//! A phone token is held to a small explicit capability allowlist, regardless
//! of the scopes on the token. The daemon resolves session worktree and pane
//! facts before asking this module to check a session-targeted request.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::capability::for_verb;
use crate::control::Verb;
use crate::control_wire::EventFrame;
use crate::lead_confine::RequestShape;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeviceRule {
    CapabilityOnly,
    Input,
    Wait,
}

fn rule(verb: Verb) -> DeviceRule {
    match verb {
        Verb::SendInput => DeviceRule::Input,
        Verb::Wait => DeviceRule::Wait,
        Verb::ListSessions
        | Verb::SearchSessions
        | Verb::FleetList
        | Verb::EnvStatus
        | Verb::MigrateSession
        | Verb::ListWorktrees
        | Verb::OpenSession
        | Verb::ForkSession
        | Verb::Attach
        | Verb::Detach
        | Verb::Resize
        | Verb::Snapshot
        | Verb::LayoutRead
        | Verb::LayoutWrite
        | Verb::SessionModel
        | Verb::ApplyLayout
        | Verb::SubscribeLayout
        | Verb::KillSession
        | Verb::OpenWorktree
        | Verb::OpenEditor
        | Verb::PreviewFetch
        | Verb::Split
        | Verb::LaunchPreset
        | Verb::RecordSession
        | Verb::GitStatus
        | Verb::GitStage
        | Verb::GitCommit
        | Verb::MergeList
        | Verb::MergeAdd
        | Verb::MergeClear
        | Verb::CalendarEvents
        | Verb::CalendarClocks
        | Verb::Events
        | Verb::LeaseStatus
        | Verb::Me
        | Verb::IssuePairing
        | Verb::ListPairings
        | Verb::RevokePairing
        | Verb::ApprovePairing
        | Verb::Shutdown
        | Verb::PrStatus
        | Verb::CiRuns
        | Verb::CiLogs
        | Verb::NotifyPush
        | Verb::DoctorBundle
        | Verb::SecretSet
        | Verb::SecretRm
        | Verb::SecretList
        | Verb::SecretMigrate
        | Verb::SecretAudit
        | Verb::SecretSshRotate
        | Verb::McpProxyStatus
        | Verb::McpProxyReload
        | Verb::PluginsStatus
        | Verb::ProjectList
        | Verb::ProjectCreate
        | Verb::ProjectRename
        | Verb::ProjectRemove
        | Verb::ProjectAssign
        | Verb::ProjectNewFeature
        | Verb::IssuesList
        | Verb::IssuesGet
        | Verb::IssuesCreate
        | Verb::IssuesUpdate
        | Verb::IssuesComment
        | Verb::DispatchesList
        | Verb::DispatchesPut
        | Verb::AgentDispatch
        | Verb::AgentRun
        | Verb::DispatchesSetStatus
        | Verb::DispatchesVerify
        | Verb::DispatchesWait
        | Verb::DispatchesReport
        | Verb::DispatchesNote
        | Verb::DispatchesStatus
        | Verb::WorktreeCreate
        | Verb::FolderAssign
        | Verb::WorktreeSandboxProfile
        | Verb::WorktreeSandboxProfileSet
        | Verb::ZonesList
        | Verb::ZoneAssign
        | Verb::SearchQuery
        | Verb::SearchReplace
        | Verb::HostDiscover
        | Verb::ContainersList
        | Verb::ContainersControl
        | Verb::ContainersPrune
        | Verb::SemanticMap
        | Verb::SemanticBlastRadius
        | Verb::AgentSessions
        | Verb::AgentList
        | Verb::AutomationsList
        | Verb::AutomationsTest
        | Verb::ToolsRun
        | Verb::SkillsList
        | Verb::SkillsSeed
        | Verb::ModelProxyStatus
        | Verb::ModelProxyStats
        | Verb::AutopilotStatus
        | Verb::ModelProxyStart
        | Verb::ModelProxyStop
        | Verb::OverviewGet
        | Verb::NotificationsList
        | Verb::NotificationsAck
        | Verb::AutomationsPut
        | Verb::AutomationsRm
        | Verb::AutomationsEnable
        | Verb::AutomationsRuns
        | Verb::ApprovalsList
        | Verb::ApprovalsRequest
        | Verb::ApprovalsResolve
        | Verb::MergeDrain
        | Verb::AutomationsPause
        | Verb::AutomationsResume
        | Verb::ApprovalsRedeem
        | Verb::AutomationsHalt
        | Verb::McpProxyProfileEnv
        | Verb::ProducersStatus
        | Verb::WorkersSpawn
        | Verb::WorkersList
        | Verb::WorkersStatus
        | Verb::WorkersTranscript
        | Verb::WorkersSend
        | Verb::WorkersInterrupt
        | Verb::WorkersCollect
        | Verb::WorkersCancel
        | Verb::WorkersApprove => DeviceRule::CapabilityOnly,
    }
}

/// Prefix used for every device-policy refusal.
pub const REFUSAL_PREFIX: &str = "device-policy: ";

/// Maximum PTY input size for the default phone policy.
pub const PHONE_MAX_INPUT_BYTES: usize = 4096;

/// Capability ids allowed by the default phone policy (decision D8).
pub const PHONE_CAPABILITIES: &[&str] = &[
    "me",
    "overview.get",
    "sessions.list",
    "sessions.snapshot",
    "sessions.wait",
    "sessions.input",
];

/// A device's explicit capability, worktree, and input policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DevicePolicy {
    /// Capability ids permitted for this device.
    pub capabilities: BTreeSet<String>,
    /// Registered worktree paths, stored as given.
    pub worktrees: Vec<String>,
    /// Maximum PTY input length in bytes.
    pub max_input_bytes: usize,
    /// Whether input is limited to agent panes.
    pub input_agent_panes_only: bool,
}

impl DevicePolicy {
    /// Build the default phone policy for the supplied registered worktrees.
    pub fn phone_default<I, S>(worktrees: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            capabilities: PHONE_CAPABILITIES
                .iter()
                .map(|id| (*id).to_owned())
                .collect(),
            worktrees: worktrees.into_iter().map(Into::into).collect(),
            max_input_bytes: PHONE_MAX_INPUT_BYTES,
            input_agent_panes_only: true,
        }
    }

    /// Return whether this policy includes the canonical capability for `verb`.
    pub fn allows(&self, verb: Verb) -> bool {
        for_verb(verb).is_some_and(|capability| self.capabilities.contains(capability.id.as_str()))
    }

    /// Serialize this policy as compact JSON.
    pub fn to_json(&self) -> serde_json::Result<String> {
        serde_json::to_string(self)
    }

    /// Parse a policy from JSON, rejecting fields this version does not know.
    pub fn from_json(json: &str) -> serde_json::Result<Self> {
        serde_json::from_str(json)
    }
}

/// Resolved facts used to check a session-targeted device request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetFacts<'a> {
    /// The requested control API verb.
    pub verb: Verb,
    /// The session's registered worktree, if it has one.
    pub worktree: Option<&'a str>,
    /// Whether the target pane belongs to an agent.
    pub is_agent_pane: bool,
    /// Whether `sessions.wait` carries `output_matches`.
    pub wait_uses_regex: bool,
}

/// Why a device request was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceRefusal {
    /// The policy does not include this verb's capability.
    Capability { verb: Verb },
    /// The input exceeds the device's byte limit.
    InputTooLarge { verb: Verb, len: usize, max: usize },
    /// The session has no registered worktree.
    NoWorktree { verb: Verb },
    /// The session's worktree is not registered for this device.
    WorktreeNotAllowed { verb: Verb },
    /// Input was sent to a non-agent pane while the policy is agent-only.
    NotAgentPane { verb: Verb },
    /// The wait request attempted to send a regex to the daemon.
    WaitRegex { verb: Verb },
}

impl DeviceRefusal {
    /// Return the verb associated with this refusal.
    pub fn verb(&self) -> Verb {
        match self {
            Self::Capability { verb }
            | Self::InputTooLarge { verb, .. }
            | Self::NoWorktree { verb }
            | Self::WorktreeNotAllowed { verb }
            | Self::NotAgentPane { verb }
            | Self::WaitRegex { verb } => *verb,
        }
    }
}

fn verb_label(verb: Verb) -> String {
    for_verb(verb).map_or_else(
        || format!("{verb:?}"),
        |capability| capability.id.as_str().to_owned(),
    )
}

impl fmt::Display for DeviceRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Capability { verb } => write!(
                f,
                "{REFUSAL_PREFIX}{} is not allowed for this device",
                verb_label(*verb)
            ),
            Self::InputTooLarge { verb, len, max } => write!(
                f,
                "{REFUSAL_PREFIX}{}: input is {len} bytes; this device's limit is {max}",
                verb_label(*verb)
            ),
            Self::NoWorktree { verb } => write!(
                f,
                "{REFUSAL_PREFIX}{}: the session has no worktree",
                verb_label(*verb)
            ),
            Self::WorktreeNotAllowed { verb } => write!(
                f,
                "{REFUSAL_PREFIX}{}: the session's worktree is not allowed for this device",
                verb_label(*verb)
            ),
            Self::NotAgentPane { verb } => write!(
                f,
                "{REFUSAL_PREFIX}{}: this device may only type into agent panes",
                verb_label(*verb)
            ),
            Self::WaitRegex { verb } => write!(
                f,
                "{REFUSAL_PREFIX}{}: output_matches is refused; a device may not send a regex to the daemon",
                verb_label(*verb)
            ),
        }
    }
}

impl std::error::Error for DeviceRefusal {}

/// Check the capability and any input shape known to the transport.
///
/// For `SendInput`, the daemon/transport must pass `RequestShape::Input` so the
/// byte limit can be enforced. The bytes are the exact PTY bytes with Enter
/// already appended, so Enter counts toward the limit. An opaque body receives
/// only the capability check.
pub fn check(
    policy: &DevicePolicy,
    verb: Verb,
    shape: &RequestShape<'_>,
) -> Result<(), DeviceRefusal> {
    if !policy.allows(verb) {
        return Err(DeviceRefusal::Capability { verb });
    }

    if let (DeviceRule::Input, RequestShape::Input { bytes }) = (rule(verb), shape)
        && bytes.len() > policy.max_input_bytes
    {
        return Err(DeviceRefusal::InputTooLarge {
            verb,
            len: bytes.len(),
            max: policy.max_input_bytes,
        });
    }

    Ok(())
}

/// Check resolved facts for a session-targeted request.
///
/// Call this only for session-targeted verbs; the daemon handles worktree
/// filtering for list requests and does not call this for identity or overview.
pub fn check_target(policy: &DevicePolicy, facts: &TargetFacts<'_>) -> Result<(), DeviceRefusal> {
    let verb = facts.verb;
    let device_rule = rule(verb);
    if !policy.allows(verb) {
        return Err(DeviceRefusal::Capability { verb });
    }
    if device_rule == DeviceRule::Wait && facts.wait_uses_regex {
        return Err(DeviceRefusal::WaitRegex { verb });
    }
    let Some(worktree) = facts
        .worktree
        .filter(|worktree| !worktree.trim().is_empty())
    else {
        return Err(DeviceRefusal::NoWorktree { verb });
    };
    if !allows_worktree(policy, worktree) {
        return Err(DeviceRefusal::WorktreeNotAllowed { verb });
    }
    if device_rule == DeviceRule::Input && policy.input_agent_panes_only && !facts.is_agent_pane {
        return Err(DeviceRefusal::NotAgentPane { verb });
    }
    Ok(())
}

/// Return whether `path` exactly matches a registered worktree after removing
/// trailing slashes. This does not canonicalize paths or match prefixes.
pub fn allows_worktree(policy: &DevicePolicy, path: &str) -> bool {
    if path.trim().is_empty() {
        return false;
    }
    let path = norm(path);
    policy
        .worktrees
        .iter()
        .any(|worktree| norm(worktree) == path)
}

fn norm(path: &str) -> &str {
    if !path.is_empty() && path.chars().all(|character| character == '/') {
        "/"
    } else {
        path.trim_end_matches('/')
    }
}

/// What a device event stream does with one broadcast frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceFrameVerdict<'a> {
    /// Deliver the frame: it carries nothing worktree-specific.
    Pass,
    /// Never deliver the frame to a device.
    Drop,
    /// Deliver only when this session belongs to an allowed worktree.
    IfSessionAllowed(Cow<'a, str>),
}

/// Decide how a device event stream treats `frame`, before any worktree lookup.
///
/// The match has no catch-all arm, so a new [`EventFrame`] variant does not
/// compile until someone decides whether devices may see it. Pane bytes,
/// layout and focus frames, pairing lifecycle frames and Lead notices are
/// always dropped. Session-keyed frames pass only for allowed sessions; an
/// activity frame whose JSON names no session is dropped.
pub fn device_frame_verdict(frame: &EventFrame) -> DeviceFrameVerdict<'_> {
    match frame {
        EventFrame::Hello(_) | EventFrame::Lagged { .. } | EventFrame::Sessions => {
            DeviceFrameVerdict::Pass
        }
        EventFrame::PaneSnapshot { .. }
        | EventFrame::PaneDelta { .. }
        | EventFrame::SessionModel(_)
        | EventFrame::LayoutDelta(_)
        | EventFrame::FocusChanged(_)
        | EventFrame::Pairing { .. }
        | EventFrame::Notice { .. } => DeviceFrameVerdict::Drop,
        EventFrame::Lease { session, .. } | EventFrame::SessionExit { session, .. } => {
            DeviceFrameVerdict::IfSessionAllowed(Cow::Borrowed(session))
        }
        EventFrame::Activity { json } => serde_json::from_str::<serde_json::Value>(json)
            .ok()
            .and_then(|value| value.get("session")?.as_str().map(str::to_owned))
            .filter(|session| !session.is_empty())
            .map_or(DeviceFrameVerdict::Drop, |session| {
                DeviceFrameVerdict::IfSessionAllowed(Cow::Owned(session))
            }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capability::lookup;

    fn phone() -> DevicePolicy {
        DevicePolicy::phone_default(["/home/u/wt-a", "/home/u/wt-b/"])
    }

    fn target(verb: Verb, worktree: Option<&str>) -> TargetFacts<'_> {
        TargetFacts {
            verb,
            worktree,
            is_agent_pane: true,
            wait_uses_regex: false,
        }
    }

    #[test]
    fn phone_default_allows_exactly_six_capabilities() {
        let policy = phone();
        assert_eq!(policy.capabilities.len(), 6);
        assert_eq!(
            policy.capabilities,
            PHONE_CAPABILITIES
                .iter()
                .map(|id| (*id).to_owned())
                .collect()
        );
        for id in PHONE_CAPABILITIES {
            assert!(lookup(id).is_some(), "{id}");
        }
        assert_eq!(policy.max_input_bytes, 4096);
        assert!(policy.input_agent_panes_only);
    }

    #[test]
    fn every_verb_has_an_explicit_decision() {
        const ALLOWED: &[Verb] = &[
            Verb::Me,
            Verb::OverviewGet,
            Verb::ListSessions,
            Verb::Snapshot,
            Verb::Wait,
            Verb::SendInput,
        ];
        let policy = phone();
        assert_eq!(ALLOWED.len(), 6);
        for verb in Verb::ALL {
            assert_eq!(
                check(&policy, *verb, &RequestShape::Opaque).is_ok(),
                ALLOWED.contains(verb),
                "{verb:?}"
            );
        }
    }

    #[test]
    fn input_over_cap_is_refused() {
        let bytes = vec![b'x'; 4097];
        assert_eq!(
            check(
                &phone(),
                Verb::SendInput,
                &RequestShape::Input { bytes: &bytes }
            ),
            Err(DeviceRefusal::InputTooLarge {
                verb: Verb::SendInput,
                len: 4097,
                max: 4096,
            })
        );
    }

    #[test]
    fn input_at_cap_is_allowed() {
        let bytes = vec![b'x'; 4096];
        assert_eq!(
            check(
                &phone(),
                Verb::SendInput,
                &RequestShape::Input { bytes: &bytes }
            ),
            Ok(())
        );
    }

    #[test]
    fn unknown_worktree_is_refused() {
        let refusal =
            check_target(&phone(), &target(Verb::Snapshot, Some("/home/u/wt-c"))).unwrap_err();
        assert_eq!(
            refusal,
            DeviceRefusal::WorktreeNotAllowed {
                verb: Verb::Snapshot
            }
        );
        let message = refusal.to_string();
        assert!(message.starts_with(REFUSAL_PREFIX), "{message}");
        assert!(message.contains("snapshot"), "{message}");
        assert!(!message.contains("/home/u/wt-c"), "{message}");
    }

    #[test]
    fn removing_a_permitted_verb_capability_refuses_it() {
        let mut policy = phone();
        policy.capabilities.remove("sessions.snapshot");
        assert_eq!(
            check(&policy, Verb::Snapshot, &RequestShape::Opaque),
            Err(DeviceRefusal::Capability {
                verb: Verb::Snapshot
            })
        );
    }

    #[test]
    fn worktree_prefix_does_not_match() {
        let policy = phone();
        for path in ["/home/u/wt", "/home/u/wt-a2", "/home/u/wt-a/sub"] {
            assert!(!allows_worktree(&policy, path), "{path}");
        }
        assert!(allows_worktree(&policy, "/home/u/wt-a/"));
        assert!(allows_worktree(&policy, "/home/u/wt-b"));
    }

    #[test]
    fn session_without_worktree_is_refused() {
        for worktree in [None, Some("  ")] {
            assert_eq!(
                check_target(&phone(), &target(Verb::Snapshot, worktree)),
                Err(DeviceRefusal::NoWorktree {
                    verb: Verb::Snapshot,
                })
            );
        }
    }

    #[test]
    fn input_to_shell_pane_is_refused_when_agent_only() {
        let mut facts = target(Verb::SendInput, Some("/home/u/wt-a"));
        facts.is_agent_pane = false;
        assert_eq!(
            check_target(&phone(), &facts),
            Err(DeviceRefusal::NotAgentPane {
                verb: Verb::SendInput,
            })
        );

        let mut policy = phone();
        policy.input_agent_panes_only = false;
        assert_eq!(check_target(&policy, &facts), Ok(()));
    }

    #[test]
    fn snapshot_of_shell_pane_is_allowed() {
        let mut facts = target(Verb::Snapshot, Some("/home/u/wt-a"));
        facts.is_agent_pane = false;
        assert_eq!(check_target(&phone(), &facts), Ok(()));
    }

    #[test]
    fn wait_output_matches_is_refused() {
        let mut facts = target(Verb::Wait, Some("/home/u/wt-a"));
        facts.wait_uses_regex = true;
        assert_eq!(
            check_target(&phone(), &facts),
            Err(DeviceRefusal::WaitRegex { verb: Verb::Wait })
        );
        facts.wait_uses_regex = false;
        assert_eq!(check_target(&phone(), &facts), Ok(()));
    }

    /// One sample per [`EventFrame`] variant. The inner match has no
    /// catch-all, so a new variant breaks this test's build until it is added
    /// here with an expected verdict.
    fn frame_samples() -> Vec<(EventFrame, DeviceFrameVerdict<'static>)> {
        use crate::control_wire::{
            FocusChanged, Hello, LayoutDelta, LeaseEventKind, NoticeKind, PairingState,
            SessionModel,
        };
        let samples = vec![
            (
                EventFrame::Hello(Hello {
                    proto: 1,
                    server: "build-host-1".into(),
                    scopes: Vec::new(),
                }),
                DeviceFrameVerdict::Pass,
            ),
            (
                EventFrame::SessionModel(SessionModel {
                    session_id: "s1".into(),
                    revision: 1,
                    model: serde_json::json!({}),
                }),
                DeviceFrameVerdict::Drop,
            ),
            (
                EventFrame::LayoutDelta(LayoutDelta {
                    session_id: "s1".into(),
                    base_revision: 1,
                    revision: 2,
                    operations: Vec::new(),
                }),
                DeviceFrameVerdict::Drop,
            ),
            (
                EventFrame::FocusChanged(FocusChanged {
                    session_id: "s1".into(),
                    pane: Some(1),
                }),
                DeviceFrameVerdict::Drop,
            ),
            (
                EventFrame::PaneSnapshot {
                    session: "s1".into(),
                    seq: 1,
                    cols: 80,
                    rows: 24,
                    bytes: b"screen".to_vec(),
                },
                DeviceFrameVerdict::Drop,
            ),
            (
                EventFrame::PaneDelta {
                    session: "s1".into(),
                    seq: 2,
                    bytes: b"out".to_vec(),
                },
                DeviceFrameVerdict::Drop,
            ),
            (
                EventFrame::Activity {
                    json: r#"{"session":"s1","kind":"idle"}"#.into(),
                },
                DeviceFrameVerdict::IfSessionAllowed(Cow::Borrowed("s1")),
            ),
            (
                EventFrame::Lease {
                    session: "s1".into(),
                    kind: LeaseEventKind::Opened,
                    expires_at: None,
                },
                DeviceFrameVerdict::IfSessionAllowed(Cow::Borrowed("s1")),
            ),
            (
                EventFrame::Pairing {
                    pairing_id: "p1".into(),
                    label: "phone".into(),
                    scope: "read".into(),
                    state: PairingState::Approved,
                },
                DeviceFrameVerdict::Drop,
            ),
            (EventFrame::Sessions, DeviceFrameVerdict::Pass),
            (
                EventFrame::SessionExit {
                    session: "s1".into(),
                    code: Some(0),
                },
                DeviceFrameVerdict::IfSessionAllowed(Cow::Borrowed("s1")),
            ),
            (EventFrame::Lagged { missed: 3 }, DeviceFrameVerdict::Pass),
            (
                EventFrame::Notice {
                    kind: NoticeKind::Notification,
                    json: r#"{"session":"s1"}"#.into(),
                },
                DeviceFrameVerdict::Drop,
            ),
        ];
        let mut seen = BTreeSet::new();
        for (frame, _) in &samples {
            let variant = match frame {
                EventFrame::Hello(_) => 0,
                EventFrame::SessionModel(_) => 1,
                EventFrame::LayoutDelta(_) => 2,
                EventFrame::FocusChanged(_) => 3,
                EventFrame::PaneSnapshot { .. } => 4,
                EventFrame::PaneDelta { .. } => 5,
                EventFrame::Activity { .. } => 6,
                EventFrame::Lease { .. } => 7,
                EventFrame::Pairing { .. } => 8,
                EventFrame::Sessions => 9,
                EventFrame::SessionExit { .. } => 10,
                EventFrame::Lagged { .. } => 11,
                EventFrame::Notice { .. } => 12,
            };
            seen.insert(variant);
        }
        assert_eq!(seen.len(), 13, "every EventFrame variant needs a sample");
        samples
    }

    #[test]
    fn device_frame_verdict_table_covers_every_variant() {
        for (frame, expected) in frame_samples() {
            assert_eq!(device_frame_verdict(&frame), expected, "{}", frame.kind());
        }
    }

    #[test]
    fn device_frame_verdict_activity_without_session_drops() {
        for json in ["not json{", "{}", r#"{"session":7}"#, r#"{"session":""}"#] {
            let frame = EventFrame::Activity { json: json.into() };
            assert_eq!(
                device_frame_verdict(&frame),
                DeviceFrameVerdict::Drop,
                "{json}"
            );
        }
    }

    #[test]
    fn policy_json_round_trips() {
        let policy = phone();
        let json = policy.to_json().unwrap();
        assert!(!json.contains('\n'));
        assert_eq!(DevicePolicy::from_json(&json).unwrap(), policy);
        assert!(DevicePolicy::from_json(
            r#"{"capabilities":[],"worktrees":[],"max_input_bytes":0,"input_agent_panes_only":false,"extra":true}"#
        )
        .is_err());
    }

    #[test]
    fn refusal_text_names_the_verb() {
        let refusals = [
            DeviceRefusal::Capability {
                verb: Verb::OpenSession,
            },
            DeviceRefusal::InputTooLarge {
                verb: Verb::SendInput,
                len: 5000,
                max: 4096,
            },
            DeviceRefusal::NoWorktree {
                verb: Verb::Snapshot,
            },
            DeviceRefusal::WorktreeNotAllowed {
                verb: Verb::SendInput,
            },
            DeviceRefusal::NotAgentPane {
                verb: Verb::SendInput,
            },
            DeviceRefusal::WaitRegex { verb: Verb::Wait },
        ];
        for refusal in refusals {
            let message = refusal.to_string();
            assert!(message.starts_with(REFUSAL_PREFIX), "{message}");
            assert!(
                message.contains(verb_label(refusal.verb()).as_str()),
                "{message}"
            );
        }
        let open = DeviceRefusal::Capability {
            verb: Verb::OpenSession,
        }
        .to_string();
        assert!(open.contains("sessions.open"), "{open}");
    }
}
