//! Pure per-device policy for paired phone tokens.
//!
//! A phone token is held to a small explicit capability allowlist, regardless
//! of the scopes on the token. The daemon resolves session worktree and pane
//! facts before asking this module to check a session-targeted request.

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
        | Verb::ApprovalsAnswer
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
        | Verb::WorkersApprove
        // The native-client verbs: held to the device capability allowlist.
        | Verb::LaunchCatalog
        | Verb::LaunchOpen
        | Verb::ViewsSubscribe
        | Verb::ViewsGet
        | Verb::Hello
        | Verb::ActionsList
        | Verb::ActionsInvoke
        | Verb::WsTicket
        | Verb::PrQueueList
        | Verb::CiRerun
        | Verb::CiCancel
        | Verb::CiTrigger
        | Verb::PlacementInspect
        | Verb::GitSync
        | Verb::GitDiff
        | Verb::GitUnstage
        | Verb::GitDiscard
        | Verb::GitStageLines
        | Verb::BindingsList
        | Verb::BindingsSet
        | Verb::ConnectionsAct
        | Verb::WorkspacesList
        | Verb::WorkspacesAdd
        | Verb::WorkspacesRemove
        | Verb::WorktreeRemove
        | Verb::WorktreeRename
        | Verb::SidebarReorder
        | Verb::PoolTargetAdjust
        | Verb::NotifyMarkRead
        | Verb::NotifyMarkAllRead
        | Verb::InfoGet
        | Verb::PrQueueAdd
        | Verb::PrQueueRefresh
        | Verb::SharesStart
        | Verb::SharesStop
        | Verb::ForwardsAdd
        | Verb::ForwardsRemove => DeviceRule::CapabilityOnly,
    }
}

/// Prefix used for every device-policy refusal.
pub const REFUSAL_PREFIX: &str = "device-policy: ";

/// Maximum PTY input size for the default phone policy.
pub const PHONE_MAX_INPUT_BYTES: usize = 4096;

/// Maximum timeout for a device's `sessions.wait` request, in milliseconds.
pub const DEVICE_MAX_WAIT_MS: i64 = 30_000;

/// Capability ids allowed by the default phone policy (decision D8).
pub const PHONE_CAPABILITIES: &[&str] = &[
    "me",
    "hello",
    "overview.get",
    "sessions.list",
    "sessions.snapshot",
    "sessions.wait",
    "sessions.input",
];

/// Additional capability ids for phone approval access.
pub const PHONE_APPROVAL_CAPABILITIES: &[&str] = &["approvals.list", "approvals.answer"];

/// Additional capability ids for phone inbox access (THE-4321).
pub const PHONE_INBOX_CAPABILITIES: &[&str] = &[
    "notifications.list",
    "notify.mark_read",
    "notify.mark_all_read",
];

/// A device's explicit capability, worktree, and input policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DevicePolicy {
    /// Capability ids permitted for this device.
    pub capabilities: BTreeSet<String>,
    /// Registered worktree paths, stored as given.
    pub worktrees: Vec<String>,
    /// Workspace (repo root) paths. Registered worktrees with these roots are
    /// allowed too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspaces: Vec<String>,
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
            workspaces: Vec::new(),
            max_input_bytes: PHONE_MAX_INPUT_BYTES,
            input_agent_panes_only: true,
        }
    }

    /// Return whether this policy includes the canonical capability for `verb`.
    pub fn allows(&self, verb: Verb) -> bool {
        for_verb(verb).is_some_and(|capability| self.capabilities.contains(capability.id.as_str()))
    }

    /// Add approval listing and device answering to this phone policy.
    #[must_use]
    pub fn with_approvals(mut self) -> Self {
        self.capabilities.extend(
            PHONE_APPROVAL_CAPABILITIES
                .iter()
                .map(|id| (*id).to_owned()),
        );
        self
    }

    /// Add listing and marking read the notifications of this phone's worktrees.
    #[must_use]
    pub fn with_inbox(mut self) -> Self {
        self.capabilities
            .extend(PHONE_INBOX_CAPABILITIES.iter().map(|id| (*id).to_owned()));
        self
    }

    /// Add repository roots whose registered worktrees are also allowed.
    #[must_use]
    pub fn with_workspaces<I, S>(mut self, workspaces: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.workspaces = workspaces.into_iter().map(Into::into).collect();
        self
    }

    /// Serialize this policy as compact JSON.
    pub fn to_json(&self) -> serde_json::Result<String> {
        serde_json::to_string(self)
    }

    /// Parse a policy from JSON, rejecting fields this version does not know.
    ///
    /// A policy that may read its identity (`me`) also gets `hello`, so
    /// phones paired before `hello` joined the default can read the daemon's
    /// protocol version.
    pub fn from_json(json: &str) -> serde_json::Result<Self> {
        let mut policy: Self = serde_json::from_str(json)?;
        if policy.capabilities.contains("me") {
            policy.capabilities.insert("hello".to_owned());
        }
        Ok(policy)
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
    /// A device wait request did not specify a timeout.
    WaitNeedsTimeout { verb: Verb },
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
            | Self::WaitRegex { verb }
            | Self::WaitNeedsTimeout { verb } => *verb,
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
            Self::WaitNeedsTimeout { verb } => write!(
                f,
                "{REFUSAL_PREFIX}{}: a device must give timeout_ms (at most 30000)",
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
/// Call this only for session-targeted verbs; the HTTP adapter filters list
/// replies (THE-3147) and does not call this for identity or overview.
pub fn check_target(policy: &DevicePolicy, facts: &TargetFacts<'_>) -> Result<(), DeviceRefusal> {
    let verb = facts.verb;
    let device_rule = rule(verb);
    if !policy.allows(verb) {
        return Err(DeviceRefusal::Capability { verb });
    }
    let Some(worktree) = facts
        .worktree
        .filter(|worktree| !worktree.trim().is_empty())
    else {
        return Err(DeviceRefusal::WorktreeNotAllowed { verb });
    };
    if !allows_worktree(policy, worktree) {
        return Err(DeviceRefusal::WorktreeNotAllowed { verb });
    }
    if device_rule == DeviceRule::Wait && facts.wait_uses_regex {
        return Err(DeviceRefusal::WaitRegex { verb });
    }
    if device_rule == DeviceRule::Input && policy.input_agent_panes_only && !facts.is_agent_pane {
        return Err(DeviceRefusal::NotAgentPane { verb });
    }
    Ok(())
}

/// The worktree fence for verbs that are not session-targeted.
///
/// `git.*` verbs name their worktree directly: a device may use them only on
/// a worktree registered in its policy (`target` is that path). The view and
/// event feeds carry rows for every worktree and cannot be filtered per
/// worktree, so a device is refused them outright even if its capability list
/// names them. Every other verb passes (its capability was already checked by
/// [`check`], and session verbs are fenced by [`check_target`]).
pub fn check_worktree_fence(
    policy: &DevicePolicy,
    verb: Verb,
    target: &str,
) -> Result<(), DeviceRefusal> {
    match verb {
        Verb::GitStatus
        | Verb::GitStage
        | Verb::GitCommit
        | Verb::GitSync
        | Verb::GitDiff
        | Verb::GitUnstage
        | Verb::GitDiscard
        | Verb::GitStageLines => {
            if allows_worktree(policy, target) {
                Ok(())
            } else {
                Err(DeviceRefusal::WorktreeNotAllowed { verb })
            }
        }
        Verb::ViewsSubscribe | Verb::ViewsGet | Verb::Events => {
            Err(DeviceRefusal::Capability { verb })
        }
        _ => Ok(()),
    }
}

/// Return whether `path` exactly matches an allowed worktree after removing
/// trailing slashes. Workspace roots are resolved into `worktrees` at
/// authentication. This does not canonicalize paths or match prefixes.
pub fn allows_worktree(policy: &DevicePolicy, path: &str) -> bool {
    worktree_listed(&policy.worktrees, path)
}

/// The one path rule for an allowed-worktree list, for callers that hold the
/// list without its [`DevicePolicy`]. Same matching as [`allows_worktree`]:
/// trailing slashes are ignored, and a blank `path` never matches.
pub fn worktree_listed(worktrees: &[String], path: &str) -> bool {
    if path.trim().is_empty() {
        return false;
    }
    let path = norm(path);
    worktrees.iter().any(|worktree| norm(worktree) == path)
}

/// Append registered worktrees whose repo root exactly matches a policy workspace.
/// Trailing slashes are ignored; paths are not canonicalized or prefix matched.
/// Empty worktrees and roots, and worktrees already allowed, are skipped.
pub fn admit_workspace_worktrees<'a, I>(policy: &mut DevicePolicy, registry: I)
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    if policy.workspaces.is_empty() {
        return;
    }
    for (worktree, root) in registry {
        if worktree.trim().is_empty() || root.trim().is_empty() {
            continue;
        }
        let root = norm(root);
        if policy
            .workspaces
            .iter()
            .any(|workspace| norm(workspace) == root)
            && !allows_worktree(policy, worktree)
        {
            policy.worktrees.push(worktree.to_owned());
        }
    }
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
        }
    }

    #[test]
    fn phone_default_allows_exactly_seven_capabilities() {
        let policy = phone();
        assert_eq!(policy.capabilities.len(), 7);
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
            Verb::Hello,
            Verb::OverviewGet,
            Verb::ListSessions,
            Verb::Snapshot,
            Verb::Wait,
            Verb::SendInput,
        ];
        let policy = phone();
        assert_eq!(ALLOWED.len(), 7);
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
    fn worktree_listed_ignores_trailing_slashes_but_not_siblings() {
        let listed = ["/work/".to_string()];
        assert!(worktree_listed(&listed, "/work"));
        assert!(!worktree_listed(&listed, "/work2"));
        assert!(!worktree_listed(&listed, ""));
    }

    #[test]
    fn workspace_admits_registered_worktree_not_in_list() {
        let mut policy = DevicePolicy::phone_default(["/w/a"]).with_workspaces(["/r/app/"]);
        admit_workspace_worktrees(&mut policy, [("/w/new", "/r/app"), ("/w/x", "/r/other")]);
        assert!(allows_worktree(&policy, "/w/new"));
        assert!(!allows_worktree(&policy, "/w/x"));
        assert!(allows_worktree(&policy, "/w/a"));
        assert_eq!(
            check_target(&policy, &target(Verb::Snapshot, Some("/w/new"))),
            Ok(())
        );
    }

    #[test]
    fn workspace_match_is_exact_never_prefix() {
        let mut policy =
            DevicePolicy::phone_default(std::iter::empty::<&str>()).with_workspaces(["/r/app"]);
        admit_workspace_worktrees(
            &mut policy,
            [
                ("/r/app2/wt", "/r/app2"),
                ("/r/app/sub", "/r/app/sub"),
                ("/r/app/wt", "/r/other"),
            ],
        );
        assert!(policy.worktrees.is_empty());
    }

    #[test]
    fn no_workspaces_ignores_registry() {
        let mut policy = DevicePolicy::phone_default(["/w/a"]);
        admit_workspace_worktrees(&mut policy, [("/w/new", "/r/app")]);
        assert_eq!(policy.worktrees, ["/w/a"]);
    }

    #[test]
    fn session_without_worktree_uses_the_forbidden_target_refusal() {
        for worktree in [None, Some("  ")] {
            assert_eq!(
                check_target(&phone(), &target(Verb::Snapshot, worktree)),
                Err(DeviceRefusal::WorktreeNotAllowed {
                    verb: Verb::Snapshot,
                })
            );
        }
    }

    #[test]
    fn worktree_authorization_precedes_regex_wait_refusal() {
        let mut facts = target(Verb::Wait, None);
        facts.wait_uses_regex = true;
        assert_eq!(
            check_target(&phone(), &facts),
            Err(DeviceRefusal::WorktreeNotAllowed { verb: Verb::Wait })
        );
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
    fn policy_json_without_workspaces_parses() {
        let legacy = r#"{"capabilities":[],"worktrees":["/w"],"max_input_bytes":0,"input_agent_panes_only":false}"#;
        let parsed = DevicePolicy::from_json(legacy).unwrap();
        assert_eq!(parsed.workspaces, Vec::<String>::new());
        assert!(
            !DevicePolicy::phone_default(["/w"])
                .to_json()
                .unwrap()
                .contains("workspaces")
        );
        let policy = DevicePolicy::phone_default(["/w"]).with_workspaces(["/r"]);
        assert_eq!(
            DevicePolicy::from_json(&policy.to_json().unwrap()).unwrap(),
            policy
        );
    }

    #[test]
    fn stored_policy_from_before_hello_gains_it() {
        let stored = r#"{"capabilities":["me","overview.get","sessions.list","sessions.snapshot","sessions.wait","sessions.input"],"worktrees":["/w"],"max_input_bytes":4096,"input_agent_panes_only":true}"#;
        let parsed = DevicePolicy::from_json(stored).unwrap();
        assert_eq!(parsed, DevicePolicy::phone_default(["/w"]));
        assert!(parsed.allows(Verb::Hello));

        let without_me = r#"{"capabilities":["sessions.list"],"worktrees":[],"max_input_bytes":0,"input_agent_panes_only":true}"#;
        let parsed = DevicePolicy::from_json(without_me).unwrap();
        assert!(!parsed.allows(Verb::Hello));
    }

    #[test]
    fn with_approvals_adds_list_and_answer_only() {
        let policy = DevicePolicy::phone_default(["/work"]).with_approvals();
        assert_eq!(policy.capabilities.len(), 9);
        assert!(policy.capabilities.contains("approvals.list"));
        assert!(policy.capabilities.contains("approvals.answer"));
        assert!(!policy.capabilities.contains("approvals.redeem"));
        assert!(!policy.capabilities.contains("approvals.resolve"));
        for id in &policy.capabilities {
            assert!(crate::capability::lookup(id).is_some(), "{id}");
        }
    }

    #[test]
    fn with_inbox_adds_list_and_mark_read_only() {
        let policy = phone().with_inbox();
        assert_eq!(policy.capabilities.len(), 9);
        for id in PHONE_INBOX_CAPABILITIES {
            assert!(policy.capabilities.contains(*id), "{id}");
            assert!(lookup(id).is_some(), "{id}");
        }
        assert!(!policy.capabilities.contains("notifications.ack"));
        for verb in [
            Verb::NotificationsList,
            Verb::NotifyMarkRead,
            Verb::NotifyMarkAllRead,
        ] {
            assert!(!phone().allows(verb), "{verb:?}");
            assert!(policy.allows(verb), "{verb:?}");
        }
    }

    #[test]
    fn answer_outside_allowlist_is_refused_by_check_target() {
        let policy = DevicePolicy::phone_default(["/work"]).with_approvals();
        let facts = |worktree| TargetFacts {
            verb: Verb::ApprovalsAnswer,
            worktree,
            is_agent_pane: false,
            wait_uses_regex: false,
        };
        assert_eq!(
            check_target(&policy, &facts(Some("/other"))),
            Err(DeviceRefusal::WorktreeNotAllowed {
                verb: Verb::ApprovalsAnswer
            })
        );
        assert_eq!(check_target(&policy, &facts(Some("/work/"))), Ok(()));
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
            DeviceRefusal::WaitNeedsTimeout { verb: Verb::Wait },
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

    /// fint-16 review (C): git verbs are fenced to the device's worktrees, and
    /// the cross-worktree view/event feeds are refused to devices outright.
    #[test]
    fn worktree_fence_covers_git_verbs_and_refuses_feeds() {
        let policy = phone();
        for verb in [
            Verb::GitStatus,
            Verb::GitStage,
            Verb::GitCommit,
            Verb::GitSync,
            Verb::GitDiff,
            Verb::GitUnstage,
            Verb::GitDiscard,
            Verb::GitStageLines,
        ] {
            assert_eq!(check_worktree_fence(&policy, verb, "/home/u/wt-a/"), Ok(()));
            assert_eq!(
                check_worktree_fence(&policy, verb, "/home/u/other"),
                Err(DeviceRefusal::WorktreeNotAllowed { verb })
            );
            assert_eq!(
                check_worktree_fence(&policy, verb, ""),
                Err(DeviceRefusal::WorktreeNotAllowed { verb })
            );
        }
        for verb in [Verb::ViewsSubscribe, Verb::ViewsGet, Verb::Events] {
            assert_eq!(
                check_worktree_fence(&policy, verb, "/home/u/wt-a"),
                Err(DeviceRefusal::Capability { verb })
            );
        }
        assert_eq!(check_worktree_fence(&policy, Verb::Me, ""), Ok(()));
        assert_eq!(check_worktree_fence(&policy, Verb::Snapshot, ""), Ok(()));
    }
}
