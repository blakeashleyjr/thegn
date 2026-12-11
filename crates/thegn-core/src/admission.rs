//! The launch-admission vocabulary (THE-791 alignment T3, T7): what a launch
//! asks for, what an adapter actually enforces, and the verdict.
//!
//! The vocabulary was landed by WS00-P1-13. This module now also owns the pure
//! admission decision and the opaque handle minted from an admitted request.
//! Host-side truth gathering and launcher migration remain outside this slice.
//!
//! Rules this vocabulary serves (T3, T7):
//! - what an adapter enforces is computed, never claimed;
//! - an untrusted class missing a required control is refused before any
//!   process exists, and a secure refusal never falls back to the host;
//! - the effective-policy identity is sha256 over the resolved spec's policy
//!   fingerprint, the egress policy digest, the workspace generation, the
//!   backend definition digest + binary sha256 and the manifest revision; reuse
//!   of compute requires equality.
//!
//! The module name stays outside the frozen `sandbox*.rs` glob (B7).

use std::fmt;

use crate::launch_class::LaunchClass;

/// Who authored the command being launched. Stub (WS00-P1-13); semantics owned
/// by WS02-P5-08.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceTrust {
    /// The user at the TUI or a host terminal (may carry a recorded per-run
    /// override, T15).
    HostUser,
    /// Repo content: overlays, lifecycle scripts, agent-written code; it can
    /// only narrow a class default (B31).
    Repo,
}

/// The workspace a launch runs in, by identity, with no path. Stub
/// (WS00-P1-13); final owner WS11-P3-06a (private workspaces), read by
/// WS02-P5-07 for the [`EffectivePolicyId`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WorkspaceRef {
    /// The workspace's stable worktree key.
    pub worktree_key: String,
    /// The workspace generation (an input to [`EffectivePolicyId`]).
    pub generation: u64,
}

/// One launch asking to be admitted (T3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmissionRequest {
    /// The launch class (T1).
    pub class: LaunchClass,
    /// Who authored the command.
    pub source_trust: SourceTrust,
    /// Digest of the resolved policy ceiling the launch may not exceed.
    pub ceiling_digest: [u8; 32],
    /// The workspace, when the launch has one.
    pub workspace: Option<WorkspaceRef>,
    /// Digest of the command (host-trust exceptions are scoped to it).
    pub command_digest: [u8; 32],
}

/// One control an adapter can enforce (T7). The mapping from manifest columns
/// is owned by WS02-P5-07.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EnforcedControl {
    /// Filesystem scope limited to the workspace and declared mounts.
    FsScope,
    /// The host `$HOME` is hidden.
    HomeHidden,
    /// The sandbox has its own network namespace (or VM network).
    NetIsolated,
    /// Egress is enforced by a thegn datapath (`EgressKind::Enforce`).
    EgressEnforced,
    /// The workspace survives the sandbox (not ephemeral storage).
    DurableStorage,
    /// A refusal can never fall back to a host process.
    NoHostFallback,
    /// Linux capabilities are dropped.
    CapsDropped,
    /// Resource limits apply.
    Limits,
}

impl EnforcedControl {
    /// Every control, in bit order.
    pub const ALL: [EnforcedControl; 8] = [
        EnforcedControl::FsScope,
        EnforcedControl::HomeHidden,
        EnforcedControl::NetIsolated,
        EnforcedControl::EgressEnforced,
        EnforcedControl::DurableStorage,
        EnforcedControl::NoHostFallback,
        EnforcedControl::CapsDropped,
        EnforcedControl::Limits,
    ];

    const fn bit(self) -> u32 {
        match self {
            EnforcedControl::FsScope => 1 << 0,
            EnforcedControl::HomeHidden => 1 << 1,
            EnforcedControl::NetIsolated => 1 << 2,
            EnforcedControl::EgressEnforced => 1 << 3,
            EnforcedControl::DurableStorage => 1 << 4,
            EnforcedControl::NoHostFallback => 1 << 5,
            EnforcedControl::CapsDropped => 1 << 6,
            EnforcedControl::Limits => 1 << 7,
        }
    }
}

/// The controls an adapter actually enforces, with the evidence for them (T7).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnforcedControls {
    bits: u32,
    /// Human-readable evidence lines (manifest row, host report, attestation).
    pub evidence: Vec<String>,
}

impl EnforcedControls {
    /// No control is recorded as enforced.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record `control` as enforced and return the updated set.
    #[must_use]
    pub fn with(mut self, control: EnforcedControl) -> Self {
        self.bits |= control.bit();
        self
    }

    /// Whether `control` is enforced.
    pub fn has(&self, control: EnforcedControl) -> bool {
        self.bits & control.bit() != 0
    }
}

/// The immutable effective-policy identity of an admitted launch (T7): a
/// SHA-256, displayed as 64 lowercase hex digits. Computation and stamping as
/// the `thegn.policy` label are owned by WS02-P5-07.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EffectivePolicyId(pub [u8; 32]);

impl fmt::Display for EffectivePolicyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

/// Why an admission was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusalReason {
    /// The class requires a control the adapter does not enforce.
    UnsupportedControl(EnforcedControl),
    /// The adapter is not verified for a secure policy.
    Unverified,
    /// No backend on this host qualifies for the policy.
    NoQualifiedBackend,
    /// The only option left would run the launch on the host.
    HostFallbackForbidden,
    /// The launch command differs from the command admitted by the handle.
    CommandMismatch,
    /// The workspace identity or generation differs from the admitted request.
    WorkspaceMismatch,
}

/// The admission verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionVerdict {
    /// Admit the launch.
    Admit,
    /// Refuse it, before any process exists.
    Refuse(RefusalReason),
}

/// Evaluate a launch without touching the filesystem or starting a process.
///
/// Untrusted launches are secure requests: they need every boundary control
/// required by the default sealed/private-copy policy. A missing control is a
/// refusal, never a host fallback. Interactive and declared host-trust
/// launches are intentionally not made secure by this function; their route
/// owns any additional user-facing policy.
pub fn evaluate(request: &AdmissionRequest, controls: &EnforcedControls) -> AdmissionVerdict {
    if !request.class.is_secure() {
        return AdmissionVerdict::Admit;
    }

    for control in secure_controls() {
        if !controls.has(control) {
            return AdmissionVerdict::Refuse(RefusalReason::UnsupportedControl(control));
        }
    }
    AdmissionVerdict::Admit
}

const fn secure_controls() -> [EnforcedControl; 5] {
    [
        EnforcedControl::FsScope,
        EnforcedControl::HomeHidden,
        EnforcedControl::NetIsolated,
        EnforcedControl::DurableStorage,
        EnforcedControl::NoHostFallback,
    ]
}

/// The only value a future untrusted spawn helper should accept after
/// admission. Its fields are private so callers cannot manufacture a handle
/// that skips [`evaluate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchAdmission {
    class: LaunchClass,
    policy_id: EffectivePolicyId,
    controls: EnforcedControls,
    workspace_key: Option<String>,
    generation: Option<u64>,
    command_digest: [u8; 32],
}

impl LaunchAdmission {
    /// Mint a handle only when the adapter's observed controls satisfy the
    /// request. Backend truth collection and policy-id computation happen at
    /// the host boundary; this constructor remains pure.
    pub fn mint(
        request: &AdmissionRequest,
        controls: EnforcedControls,
        policy_id: EffectivePolicyId,
    ) -> Result<Self, RefusalReason> {
        match evaluate(request, &controls) {
            AdmissionVerdict::Admit => Ok(Self {
                class: request.class,
                policy_id,
                controls,
                workspace_key: request
                    .workspace
                    .as_ref()
                    .map(|workspace| workspace.worktree_key.clone()),
                generation: request
                    .workspace
                    .as_ref()
                    .map(|workspace| workspace.generation),
                command_digest: request.command_digest,
            }),
            AdmissionVerdict::Refuse(reason) => Err(reason),
        }
    }

    /// The class that was admitted.
    pub fn class(&self) -> LaunchClass {
        self.class
    }

    /// The immutable effective-policy identity for the admitted launch.
    pub fn policy_id(&self) -> EffectivePolicyId {
        self.policy_id
    }

    /// The controls observed at admission time.
    pub fn controls(&self) -> &EnforcedControls {
        &self.controls
    }

    /// The workspace generation used by the admitted launch, when it has a
    /// workspace.
    pub fn workspace_generation(&self) -> Option<u64> {
        self.generation
    }

    /// Check that a prospective spawn still names the command and workspace
    /// that were admitted. A generation change invalidates the handle even
    /// when the worktree key and command are unchanged.
    pub fn validate_binding(
        &self,
        workspace: Option<(&str, u64)>,
        command_digest: &[u8; 32],
    ) -> Result<(), RefusalReason> {
        if &self.command_digest != command_digest {
            return Err(RefusalReason::CommandMismatch);
        }
        let workspace_matches = match (&self.workspace_key, self.generation, workspace) {
            (None, None, None) => true,
            (Some(admitted_key), Some(admitted_generation), Some((key, generation))) => {
                admitted_key == key && admitted_generation == generation
            }
            _ => false,
        };
        if !workspace_matches {
            return Err(RefusalReason::WorkspaceMismatch);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch_class::{HostTrustKind, UntrustedKind};

    fn request(class: LaunchClass) -> AdmissionRequest {
        AdmissionRequest {
            class,
            source_trust: SourceTrust::Repo,
            ceiling_digest: [0; 32],
            workspace: Some(WorkspaceRef {
                worktree_key: "ws-1".into(),
                generation: 3,
            }),
            command_digest: [1; 32],
        }
    }

    #[test]
    fn effective_policy_id_hex_is_64_chars() {
        let id = EffectivePolicyId([0xab; 32]);
        let hex = id.to_string();
        assert_eq!(hex.len(), 64);
        assert_eq!(hex, "ab".repeat(32));
        let mut bytes = [0u8; 32];
        bytes[0] = 0x01;
        bytes[31] = 0xf0;
        let hex = EffectivePolicyId(bytes).to_string();
        assert!(hex.starts_with("01") && hex.ends_with("f0"));
        assert!(
            hex.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
    }

    #[test]
    fn enforced_controls_bitset_and_verdicts_construct() {
        assert!(
            EnforcedControl::ALL
                .iter()
                .all(|c| !EnforcedControls::new().has(*c)),
            "a fresh set enforces nothing"
        );
        let mut controls = EnforcedControls::new()
            .with(EnforcedControl::FsScope)
            .with(EnforcedControl::NoHostFallback);
        controls.evidence.push("manifest: bwrap".into());
        for control in EnforcedControl::ALL {
            assert_eq!(
                controls.has(control),
                matches!(
                    control,
                    EnforcedControl::FsScope | EnforcedControl::NoHostFallback
                ),
                "{control:?}"
            );
        }
        let mut seen = 0u32;
        for control in EnforcedControl::ALL {
            assert_eq!(seen & control.bit(), 0, "{control:?} shares a bit");
            seen |= control.bit();
        }

        let request = AdmissionRequest {
            class: LaunchClass::Untrusted(UntrustedKind::MergeGate),
            source_trust: SourceTrust::Repo,
            ceiling_digest: [0; 32],
            workspace: Some(WorkspaceRef {
                worktree_key: "ws-1".into(),
                generation: 3,
            }),
            command_digest: [1; 32],
        };
        assert_eq!(request.clone(), request);
        assert_ne!(SourceTrust::HostUser, SourceTrust::Repo);
        let verdicts = [
            AdmissionVerdict::Admit,
            AdmissionVerdict::Refuse(RefusalReason::UnsupportedControl(
                EnforcedControl::EgressEnforced,
            )),
            AdmissionVerdict::Refuse(RefusalReason::Unverified),
            AdmissionVerdict::Refuse(RefusalReason::NoQualifiedBackend),
            AdmissionVerdict::Refuse(RefusalReason::HostFallbackForbidden),
        ];
        for (i, a) in verdicts.iter().enumerate() {
            for (j, b) in verdicts.iter().enumerate() {
                assert_eq!(a == b, i == j);
            }
        }
    }

    #[test]
    fn secure_launch_refuses_at_first_missing_boundary_control() {
        let request = request(LaunchClass::Untrusted(UntrustedKind::TestRun));
        let controls = EnforcedControls::new().with(EnforcedControl::FsScope);

        assert_eq!(
            evaluate(&request, &controls),
            AdmissionVerdict::Refuse(RefusalReason::UnsupportedControl(
                EnforcedControl::HomeHidden
            ))
        );
    }

    #[test]
    fn secure_launch_is_admitted_only_with_all_boundary_controls() {
        let request = request(LaunchClass::Untrusted(UntrustedKind::MergeGate));
        // Keep this fixture independent of `secure_controls()`: otherwise the
        // test would continue to pass if the production requirement list
        // accidentally dropped a boundary control.
        let required = [
            EnforcedControl::FsScope,
            EnforcedControl::HomeHidden,
            EnforcedControl::NetIsolated,
            EnforcedControl::DurableStorage,
            EnforcedControl::NoHostFallback,
        ];
        let controls = required
            .into_iter()
            .fold(EnforcedControls::new(), EnforcedControls::with);

        assert_eq!(evaluate(&request, &controls), AdmissionVerdict::Admit);
        let handle = LaunchAdmission::mint(&request, controls, EffectivePolicyId([0x42; 32]))
            .expect("qualified controls mint an admission handle");
        assert_eq!(handle.class(), request.class);
        assert_eq!(handle.policy_id(), EffectivePolicyId([0x42; 32]));
        assert_eq!(handle.workspace_generation(), Some(3));
        assert!(handle.controls().has(EnforcedControl::NoHostFallback));
        for (workspace, digest, expected) in [
            (Some(("ws-1", 3)), [1; 32], Ok(())),
            (
                Some(("ws-1", 4)),
                [1; 32],
                Err(RefusalReason::WorkspaceMismatch),
            ),
            (
                Some(("ws-2", 3)),
                [1; 32],
                Err(RefusalReason::WorkspaceMismatch),
            ),
            (
                Some(("ws-1", 3)),
                [2; 32],
                Err(RefusalReason::CommandMismatch),
            ),
        ] {
            assert_eq!(handle.validate_binding(workspace, &digest), expected);
        }

        for (index, missing) in required.into_iter().enumerate() {
            let controls = required
                .into_iter()
                .enumerate()
                .filter_map(|(candidate_index, control)| {
                    (candidate_index != index).then_some(control)
                })
                .fold(EnforcedControls::new(), EnforcedControls::with);
            assert_eq!(
                evaluate(&request, &controls),
                AdmissionVerdict::Refuse(RefusalReason::UnsupportedControl(missing)),
                "missing {missing:?} must refuse admission"
            );
        }
    }

    #[test]
    fn non_secure_launches_do_not_gain_a_host_fallback_from_secure_evaluation() {
        let interactive = request(LaunchClass::InteractiveOwner);
        let host_trust = request(LaunchClass::HostTrust(HostTrustKind::Editor));
        let controls = EnforcedControls::new();

        assert_eq!(evaluate(&interactive, &controls), AdmissionVerdict::Admit);
        assert_eq!(evaluate(&host_trust, &controls), AdmissionVerdict::Admit);
    }

    #[test]
    fn refused_launch_cannot_mint_a_handle() {
        let request = request(LaunchClass::Untrusted(UntrustedKind::Plugin));

        assert_eq!(
            LaunchAdmission::mint(
                &request,
                EnforcedControls::new(),
                EffectivePolicyId([0; 32]),
            ),
            Err(RefusalReason::UnsupportedControl(EnforcedControl::FsScope))
        );
    }
}
