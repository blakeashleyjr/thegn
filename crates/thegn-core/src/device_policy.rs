//! Pure per-device policy for paired phone tokens.
//!
//! A phone token is held to a small explicit capability allowlist, regardless
//! of the scopes on the token. The daemon resolves session worktree and pane
//! facts before asking this module to check a session-targeted request.
//!
//! # Interactive attach
//!
//! The Lead is refused `sessions.attach` outright (`lead_confine`): an attach
//! can type into any session, and the Lead reads screens with
//! `sessions.snapshot` instead. A device is a person's own phone, and it needs a
//! live terminal view to steer an agent. A device therefore gets a fenced
//! attach, never a blanket one. The fence only applies when its policy lists
//! [`ATTACH_CAPABILITY`] (`thegn pair phone --attach`):
//!
//! - Attach is refused for any session outside the device's worktrees, before
//!   the WebSocket upgrade.
//! - An interactive attach can type, so it follows the `sessions.input` rule:
//!   agent panes only unless the policy allows input to every pane. An observer
//!   attach only reads, so it follows the `sessions.snapshot` rule.
//! - Every input frame on a device attach is held to the policy's
//!   `max_input_bytes` and counted against an [`AttachInputBudget`]. A frame
//!   that breaks either limit closes the stream.
//! - A device attach resizes the pane only while it is the only attached
//!   client, so a phone never reflows a desktop client's view.
//! - Revoking the pairing closes the stream, as it does every pairing stream.

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::capability::for_verb;
use crate::control::Verb;
use crate::lead_confine::RequestShape;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeviceRule {
    CapabilityOnly,
    Input,
    Attach,
    Wait,
}

fn rule(verb: Verb) -> DeviceRule {
    match verb {
        Verb::SendInput => DeviceRule::Input,
        Verb::Wait => DeviceRule::Wait,
        Verb::Attach => DeviceRule::Attach,
        Verb::ListSessions
        | Verb::SearchSessions
        | Verb::FleetList
        | Verb::EnvStatus
        | Verb::MigrateSession
        | Verb::ListWorktrees
        | Verb::OpenSession
        | Verb::ForkSession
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

/// The capability id that lets a device attach to a session's terminal.
/// It is never part of the default phone policy; `thegn pair phone --attach`
/// adds it with [`DevicePolicy::with_attach`].
pub const ATTACH_CAPABILITY: &str = "sessions.attach";

/// Burst size of a device attach's input-frame budget.
pub const ATTACH_INPUT_BURST: u32 = 64;

/// Sustained input frames per second a device attach may send.
pub const ATTACH_INPUT_FRAMES_PER_SEC: u32 = 32;

/// A token bucket that counts every input frame on one device attach.
///
/// The caller passes a monotonic clock reading in milliseconds, so this type
/// stays pure and testable. The bucket starts full.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachInputBudget {
    /// Tokens left, in thousandths of a frame.
    milli_tokens: u64,
    last_ms: u64,
}

impl AttachInputBudget {
    const SCALE: u64 = 1000;

    /// A full budget whose clock starts at `now_ms`.
    pub fn new(now_ms: u64) -> Self {
        Self {
            milli_tokens: u64::from(ATTACH_INPUT_BURST) * Self::SCALE,
            last_ms: now_ms,
        }
    }

    /// Count one input frame at `now_ms`. Returns false when the frame is
    /// over budget; the frame is not counted then.
    pub fn admit(&mut self, now_ms: u64) -> bool {
        let elapsed = now_ms.saturating_sub(self.last_ms);
        self.last_ms = self.last_ms.max(now_ms);
        let cap = u64::from(ATTACH_INPUT_BURST) * Self::SCALE;
        // `elapsed` ms at N frames/s refills N * elapsed milli-frames.
        let refill = elapsed.saturating_mul(u64::from(ATTACH_INPUT_FRAMES_PER_SEC));
        self.milli_tokens = self.milli_tokens.saturating_add(refill).min(cap);
        if self.milli_tokens < Self::SCALE {
            return false;
        }
        self.milli_tokens -= Self::SCALE;
        true
    }
}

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

    /// Add [`ATTACH_CAPABILITY`] to this policy (`thegn pair phone --attach`).
    #[must_use]
    pub fn with_attach(mut self) -> Self {
        self.capabilities.insert(ATTACH_CAPABILITY.to_owned());
        self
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
    /// Whether a `sessions.attach` request is a read-only observer attach.
    pub attach_observer: bool,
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
    /// An interactive attach targeted a non-agent pane while the policy is
    /// agent-only.
    AttachNotAgentPane { verb: Verb },
    /// The wait request attempted to send a regex to the daemon.
    WaitRegex { verb: Verb },
    /// A device attach sent frames faster than its [`AttachInputBudget`].
    InputOverBudget { verb: Verb },
    /// A device attach asked to resize a pane other clients are attached to.
    SharedResize { verb: Verb },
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
            | Self::AttachNotAgentPane { verb }
            | Self::WaitRegex { verb }
            | Self::InputOverBudget { verb }
            | Self::SharedResize { verb } => *verb,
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
            Self::AttachNotAgentPane { verb } => write!(
                f,
                "{REFUSAL_PREFIX}{}: this device may only attach interactively to agent panes; attach as an observer instead",
                verb_label(*verb)
            ),
            Self::WaitRegex { verb } => write!(
                f,
                "{REFUSAL_PREFIX}{}: output_matches is refused; a device may not send a regex to the daemon",
                verb_label(*verb)
            ),
            Self::InputOverBudget { verb } => write!(
                f,
                "{REFUSAL_PREFIX}{}: input frames arrived faster than this device's rate limit",
                verb_label(*verb)
            ),
            Self::SharedResize { verb } => write!(
                f,
                "{REFUSAL_PREFIX}{}: other clients are attached; this device may not resize the pane",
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
    if device_rule == DeviceRule::Attach
        && !facts.attach_observer
        && policy.input_agent_panes_only
        && !facts.is_agent_pane
    {
        return Err(DeviceRefusal::AttachNotAgentPane { verb });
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
            attach_observer: false,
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

    #[test]
    fn attach_needs_the_attach_capability() {
        let facts = target(Verb::Attach, Some("/home/u/wt-a"));
        assert_eq!(
            check(&phone(), Verb::Attach, &RequestShape::Opaque),
            Err(DeviceRefusal::Capability { verb: Verb::Attach })
        );
        assert_eq!(
            check_target(&phone(), &facts),
            Err(DeviceRefusal::Capability { verb: Verb::Attach })
        );
        let policy = phone().with_attach();
        assert!(policy.capabilities.contains(ATTACH_CAPABILITY));
        assert_eq!(policy.capabilities.len(), PHONE_CAPABILITIES.len() + 1);
        assert_eq!(check(&policy, Verb::Attach, &RequestShape::Opaque), Ok(()));
        assert_eq!(check_target(&policy, &facts), Ok(()));
    }

    #[test]
    fn attach_outside_worktrees_is_refused_for_both_kinds() {
        let policy = phone().with_attach();
        for observer in [false, true] {
            let mut facts = target(Verb::Attach, Some("/home/u/wt-c"));
            facts.attach_observer = observer;
            assert_eq!(
                check_target(&policy, &facts),
                Err(DeviceRefusal::WorktreeNotAllowed { verb: Verb::Attach }),
                "observer={observer}"
            );
        }
    }

    #[test]
    fn interactive_attach_to_shell_is_refused_but_observer_is_allowed() {
        let policy = phone().with_attach();
        let mut facts = target(Verb::Attach, Some("/home/u/wt-a"));
        facts.is_agent_pane = false;
        assert_eq!(
            check_target(&policy, &facts),
            Err(DeviceRefusal::AttachNotAgentPane { verb: Verb::Attach })
        );
        facts.attach_observer = true;
        assert_eq!(check_target(&policy, &facts), Ok(()));

        let mut all_panes = policy;
        all_panes.input_agent_panes_only = false;
        facts.attach_observer = false;
        assert_eq!(check_target(&all_panes, &facts), Ok(()));
    }

    #[test]
    fn attach_input_budget_allows_a_burst_then_refills() {
        let mut budget = AttachInputBudget::new(10_000);
        for _ in 0..ATTACH_INPUT_BURST {
            assert!(budget.admit(10_000));
        }
        assert!(!budget.admit(10_000));
        // One frame refills after 1000 / ATTACH_INPUT_FRAMES_PER_SEC ms.
        let one_frame_ms = 1000_u64.div_ceil(u64::from(ATTACH_INPUT_FRAMES_PER_SEC));
        assert!(budget.admit(10_000 + one_frame_ms));
        assert!(!budget.admit(10_000 + one_frame_ms));
        // A long pause refills only up to the burst size.
        let later = 10_000 + 3_600_000;
        for _ in 0..ATTACH_INPUT_BURST {
            assert!(budget.admit(later));
        }
        assert!(!budget.admit(later));
        // A clock that steps backwards refills nothing.
        assert!(!budget.admit(0));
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
            DeviceRefusal::AttachNotAgentPane { verb: Verb::Attach },
            DeviceRefusal::WaitRegex { verb: Verb::Wait },
            DeviceRefusal::InputOverBudget { verb: Verb::Attach },
            DeviceRefusal::SharedResize { verb: Verb::Attach },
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
