//! The **isolation floor** — a demandable minimum on the honest boundary a
//! launch may enter, and its miss policy. Pure comparison logic over the honest
//! [`IsolationClass`]: the resolver decides
//! *what* a launch enters, this decides *whether that is allowed to run*.
//!
//! Two doctrines meet here (see the change's Security section):
//! - **Fail-safe** (`degrade`) is right when the user is present and a missed
//!   promise is availability-adjacent — the default, matching every other
//!   interactive degrade (it warns, flags, and proceeds).
//! - **Fail-closed** (`fail`) is right when the security boundary itself is the
//!   promise and nobody is watching — the VPN `on_error = "fail"` precedent. A
//!   fail-closed miss MUST abort before any process spawns on the host.
//!
//! The comparison is over the class of what the launch *actually* enters (after
//! backend-chain selection and any runtime degrade), so a `krun` that fell back
//! to the daemon default compares as `shared-kernel`, and a macOS local OCI
//! container compares as `guest-kernel`. A [`IsolationClass::ProviderManaged`]
//! placement is
//! **outside** the order — the user chose to trust the provider — so it bypasses
//! the floor and is reported as `provider-managed`, never counted as a tier.

use crate::capabilities::IsolationClass;
use crate::config::{
    FileAccess, IsolationFloor, Network, OnFloorMiss, SandboxBackend, SandboxConfig, SandboxProfile,
};
use crate::sandbox::{Backend, BackendFamily};

/// Default minimum for enabled sandbox launches that have not opted into a
/// deliberate host execution choice.
pub const DEFAULT_ISOLATION_FLOOR: IsolationFloor = IsolationFloor::SharedKernel;

/// Stable machine-readable spelling for a requested filesystem scope.
pub fn file_access_str(file_access: FileAccess) -> &'static str {
    match file_access {
        FileAccess::Worktree => "worktree",
        FileAccess::WorktreePlusCaches => "worktree_plus_caches",
        FileAccess::Custom => "custom",
        FileAccess::All => "all",
        FileAccess::Host => "host",
        FileAccess::None => "none",
    }
}

/// Resolve the floor that governs this launch. An explicit configured floor
/// always wins, including over deliberate host choices.
pub fn floor_in_force(sb: &SandboxConfig, host_pinned: bool) -> IsolationFloor {
    if let Some(floor) = sb.isolation_floor {
        return floor;
    }
    if !sb.enabled || sb.backend == SandboxBackend::None || host_pinned {
        IsolationFloor::Off
    } else {
        DEFAULT_ISOLATION_FLOOR
    }
}

/// Default-floor misses always refuse; only an explicitly configured floor
/// may opt into its configured miss policy.
pub fn miss_policy_in_force(sb: &SandboxConfig) -> OnFloorMiss {
    if sb.isolation_floor.is_some() {
        sb.on_floor_miss
    } else {
        OnFloorMiss::Fail
    }
}

/// The outcome of comparing a resolved launch's honest class against the floor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FloorDecision {
    /// No floor set, or the launch meets it — proceed unchanged.
    Ok,
    /// A provider placement: the floor is out of scope (trusted, unranked). Not a
    /// pass and not a miss — reported as `provider-managed`.
    BypassProvider,
    /// The floor is missed and policy is `degrade`: launch, but flag it and warn.
    Degrade(FloorMiss),
    /// The floor is missed and policy is `fail`: refuse before any host spawn.
    Fail(FloorMiss),
}

/// The specifics of a floor miss, for the warning / error / notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FloorMiss {
    /// The demanded floor.
    pub floor: IsolationFloor,
    /// The class the launch actually provides.
    pub actual: IsolationClass,
    /// The best class actually available on this host (the resolver's honest
    /// ceiling), so the remedy can be concrete. Equals `actual` when the caller
    /// has nothing better to offer.
    pub best_available: IsolationClass,
}

impl FloorMiss {
    /// A one-line, actionable message: the floor, what was actually available,
    /// and how to satisfy it.
    pub fn message(&self) -> String {
        self.message_for(cfg!(target_os = "macos"))
    }

    /// `message` with explicit platform selection for deterministic advice tests.
    pub fn message_for(&self, macos: bool) -> String {
        format!(
            "isolation floor `{}` not met — this launch is `{}` (best available here: `{}`); {}",
            self.floor.as_str(),
            self.actual.as_str(),
            self.best_available.as_str(),
            self.floor.remedy_for(macos),
        )
    }

    /// An actionable refusal that names the supported floor opt-outs.
    /// `message()` remains the concise warning used by degrade paths.
    pub fn refusal(&self) -> String {
        self.refusal_for(cfg!(target_os = "macos"))
    }

    /// `refusal` with explicit platform selection for deterministic advice tests.
    pub fn refusal_for(&self, macos: bool) -> String {
        format!(
            "{}; to launch on the host set [sandbox] isolation_floor = \"off\"; with no explicit floor, enabled = false, backend = \"none\", or \"run on host\" also opts out; for an explicit floor, on_floor_miss = \"degrade\" permits a warned launch",
            self.message_for(macos)
        )
    }
}

/// Whether the backend enforces the requested filesystem scope. Host-root
/// execution and Windows process scoping do not hide narrower file scopes.
pub fn file_access_enforced(backend: Backend, file_access: FileAccess) -> bool {
    if matches!(file_access, FileAccess::All | FileAccess::Host) {
        return true;
    }
    !matches!(
        backend.profile().family,
        BackendFamily::Systemd
            | BackendFamily::Host
            | BackendFamily::WinJobObject
            | BackendFamily::WinAppContainer
    )
}

/// What the enabled launch actually says about its containment boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Containment {
    Disabled,
    Uncontained,
    Contained(IsolationClass),
    ProviderManaged,
}

impl Containment {
    /// Stable machine-readable spelling, including the honest class when
    /// contained.
    pub fn as_str(self) -> String {
        match self {
            Self::Disabled => "disabled".to_string(),
            Self::Uncontained => "not-contained".to_string(),
            Self::Contained(class) => format!("contained:{}", class.as_str()),
            Self::ProviderManaged => "provider-managed".to_string(),
        }
    }
}

/// Leading phrase of [`no_backend_fix`]. The launch path appends that fix to a
/// local no-backend halt reason, and the halt modal keys its one-key "run on
/// host" offer on this phrase, so both must use the constant.
pub const NO_BACKEND_MARKER: &str = "no sandbox backend is ready";

/// The fix to show when no sandbox backend is usable on this host: names the
/// backends thegn can use and the install/start command per backend. Pure so
/// the doctor row, the launch refusal text and the tests share one wording.
pub fn no_backend_fix(macos: bool) -> String {
    if macos {
        format!(
            "{NO_BACKEND_MARKER} (Apple `container`, podman or docker): install or start one, \
             e.g. `brew install podman && podman machine init && podman machine start`, or \
             Apple `container` (`brew install container && container system start`)"
        )
    } else {
        format!(
            "{NO_BACKEND_MARKER} (podman, docker or bwrap): install or start one, e.g. \
             bubblewrap (`bwrap`) or podman from your distribution's packages"
        )
    }
}

/// [`no_backend_fix`] for the OS this binary runs on.
pub fn no_backend_fix_here() -> String {
    no_backend_fix(cfg!(target_os = "macos"))
}

/// Summarize whether the selected class is a genuine boundary.
pub fn containment_summary(enabled: bool, actual: IsolationClass) -> Containment {
    if !enabled {
        return Containment::Disabled;
    }
    match actual {
        IsolationClass::HostProcess => Containment::Uncontained,
        IsolationClass::ProviderManaged => Containment::ProviderManaged,
        class => Containment::Contained(class),
    }
}

/// Whether `actual` satisfies `floor`. A [`IsolationClass::ProviderManaged`]
/// class is unranked
/// and never "satisfies" a floor (it bypasses the check entirely — callers use
/// [`decide`], which distinguishes bypass from a genuine pass/miss). An unset
/// floor is met by everything.
pub fn class_meets(actual: IsolationClass, floor: IsolationFloor) -> bool {
    let Some(required) = floor.required_rank() else {
        return true; // Off: no floor.
    };
    match actual.rank() {
        Some(have) => have >= required,
        None => false, // ProviderManaged — unranked; see `decide` for the bypass.
    }
}

/// The floor decision for a resolved launch. `best_available` is the strongest
/// honest class the host could offer (for the remedy); pass `actual` when there
/// is nothing better to name.
pub fn decide(
    floor: IsolationFloor,
    on_miss: OnFloorMiss,
    actual: IsolationClass,
    best_available: IsolationClass,
) -> FloorDecision {
    // No floor: today's behavior, unchanged.
    if floor.required_rank().is_none() {
        return FloorDecision::Ok;
    }
    // A provider placement is outside the order — trusted, not ranked. The floor
    // is out of scope; we neither pass nor fail it.
    if actual == IsolationClass::ProviderManaged {
        return FloorDecision::BypassProvider;
    }
    if class_meets(actual, floor) {
        return FloorDecision::Ok;
    }
    let miss = FloorMiss {
        floor,
        actual,
        best_available,
    };
    match on_miss {
        OnFloorMiss::Degrade => FloorDecision::Degrade(miss),
        OnFloorMiss::Fail => FloorDecision::Fail(miss),
    }
}

/// How the configured or default isolation floor is enforced for a launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FloorEnforcement {
    NoFloor,
    Met,
    ProviderUnverified,
    MissedDegrade,
    MissedRefuse,
}

impl FloorEnforcement {
    /// Stable machine-readable spelling for a floor enforcement result.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoFloor => "no-floor",
            Self::Met => "met",
            Self::ProviderUnverified => PROVIDER_UNVERIFIED,
            Self::MissedDegrade => "missed-degrade",
            Self::MissedRefuse => "missed-refuse",
        }
    }
}

/// Convert the floor and its decision into the enforcement outcome shown to users.
pub fn floor_enforcement(floor: IsolationFloor, decision: &FloorDecision) -> FloorEnforcement {
    if floor.required_rank().is_none() {
        return FloorEnforcement::NoFloor;
    }
    match decision {
        FloorDecision::Ok => FloorEnforcement::Met,
        FloorDecision::BypassProvider => FloorEnforcement::ProviderUnverified,
        FloorDecision::Degrade(_) => FloorEnforcement::MissedDegrade,
        FloorDecision::Fail(_) => FloorEnforcement::MissedRefuse,
    }
}

/// Isolation properties the user or effective configuration requested.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsolationRequest {
    pub profile: SandboxProfile,
    pub network: Network,
    pub floor: IsolationFloor,
    pub floor_configured: bool,
    pub on_floor_miss: OnFloorMiss,
    pub file_access: FileAccess,
}

/// Isolation properties selected by the backend resolver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsolationResolved {
    pub backend: Backend,
    pub class: IsolationClass,
}

/// Isolation properties that are actually enforced at launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsolationEnforced {
    pub floor: FloorEnforcement,
    pub containment: Containment,
    pub file_access: bool,
}

/// A pure report that keeps requested, resolved, and enforced isolation distinct.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsolationReport {
    pub requested: IsolationRequest,
    pub resolved: IsolationResolved,
    pub enforced: IsolationEnforced,
}

/// Build the shared isolation report from the existing pure policy functions.
pub fn isolation_report(
    sb: &SandboxConfig,
    backend: Backend,
    actual: IsolationClass,
    best: IsolationClass,
) -> IsolationReport {
    let floor = floor_in_force(sb, false);
    let on_floor_miss = miss_policy_in_force(sb);
    let decision = decide(floor, on_floor_miss, actual, best);
    IsolationReport {
        requested: IsolationRequest {
            profile: sb.profile,
            network: sb.network,
            floor,
            floor_configured: sb.isolation_floor.is_some(),
            on_floor_miss,
            file_access: sb.file_access,
        },
        resolved: IsolationResolved {
            backend,
            class: actual,
        },
        enforced: IsolationEnforced {
            floor: floor_enforcement(floor, &decision),
            containment: containment_summary(sb.enabled, actual),
            file_access: file_access_enforced(backend, sb.file_access),
        },
    }
}

/// Explicit isolation promise that a provider-managed pane cannot enforce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExplicitIsolation {
    SealedProfile(SandboxProfile),
    NetworkNone,
    HostnameRules,
    FailClosedFloor(IsolationFloor),
}

impl ExplicitIsolation {
    /// Human-readable spelling of the effective isolation request.
    pub fn describe(self) -> String {
        match self {
            Self::SealedProfile(profile) => format!("profile `{}`", profile.as_str()),
            Self::NetworkNone => "`network = \"none\"`".to_string(),
            Self::HostnameRules => "`network_allow`/`network_block` hostname rules".to_string(),
            Self::FailClosedFloor(floor) => format!(
                "`isolation_floor = \"{}\"` with `on_floor_miss = \"fail\"`",
                floor.as_str()
            ),
        }
    }
}

/// Identify an explicit isolation request in an effective sandbox config.
/// A default floor and a degradable explicit floor do not refuse provider use.
pub fn provider_explicit_request(sb: &SandboxConfig) -> Option<ExplicitIsolation> {
    if sb.profile.forces_no_network() {
        return Some(ExplicitIsolation::SealedProfile(sb.profile));
    }
    if crate::sandbox::lower_universal_deny(sb.network, &sb.network_block) == Network::None {
        return Some(ExplicitIsolation::NetworkNone);
    }
    // Native exec has no launch-time policy attestation. Even providers with an
    // egress API may have a stale or absent policy on the selected sandbox, so
    // do not delegate a hostname-constrained request on this route.
    if crate::sandbox::hostname_rules_active(sb.network, &sb.network_allow, &sb.network_block) {
        return Some(ExplicitIsolation::HostnameRules);
    }
    if let Some(floor) = sb.isolation_floor
        && floor.required_rank().is_some()
        && sb.on_floor_miss == OnFloorMiss::Fail
    {
        return Some(ExplicitIsolation::FailClosedFloor(floor));
    }
    None
}

/// Stable label for provider placement whose isolation is outside thegn's control.
pub const PROVIDER_UNVERIFIED: &str = "provider-managed (unverified)";

/// A user-facing route to the `standard` compatibility sandbox profile.
pub fn standard_switch_hint(worktree: Option<&str>) -> String {
    let target = match worktree {
        Some(path) => {
            let quoted = path.replace('\'', "'\\''");
            format!(" --worktree '{quoted}'")
        }
        None => String::new(),
    };
    format!(
        "To run this worktree with the `standard` compatibility profile (network and explicitly configured credentials may be available): `thegn sandbox profile set standard{target}`, or the palette action Isolation profile; for every worktree set `profile = \"standard\"` under [sandbox] in your own config."
    )
}

/// Recovery route for an unreadable worktree profile pin.
pub fn clear_profile_hint(worktree: &str) -> String {
    let quoted = worktree.replace('\'', "'\\''");
    format!(
        "Run `thegn sandbox profile clear --worktree '{quoted}'` to inherit the configured profile"
    )
}

/// Typed refusal for an explicit isolation promise on an unattested provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRefusal {
    pub env: String,
    pub request: ExplicitIsolation,
    pub worktree: Option<String>,
}

impl std::fmt::Display for ProviderRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let request = self.request.describe();
        if let ExplicitIsolation::SealedProfile(profile) = &self.request {
            write!(
                formatter,
                "env `{}` runs on a {} placement: profile `{}` is a local-sandbox feature; this is a remote placement, so thegn cannot enforce hiding $HOME or removing the network there. The launch is refused before any provisioning, credential or upload. {} Or use a local sandbox env for this worktree.",
                self.env,
                PROVIDER_UNVERIFIED,
                profile.as_str(),
                standard_switch_hint(self.worktree.as_deref())
            )
        } else {
            write!(
                formatter,
                "env `{}` runs on a {} placement: thegn cannot enforce {} there, so the launch is refused before any provisioning, credential or upload; use a local sandbox env for this worktree, or remove {} from this env",
                self.env, PROVIDER_UNVERIFIED, request, request
            )
        }
    }
}

impl std::error::Error for ProviderRefusal {}

/// Refuse an explicit isolation request only when execution is provider-managed.
pub fn provider_refusal(
    is_provider: bool,
    sb: &SandboxConfig,
    env: &str,
) -> Option<ProviderRefusal> {
    provider_refusal_for(is_provider, sb, env, None)
}

/// Refuse provider-managed execution and include a worktree-specific recovery route when known.
pub fn provider_refusal_for(
    is_provider: bool,
    sb: &SandboxConfig,
    env: &str,
    worktree: Option<&str>,
) -> Option<ProviderRefusal> {
    if !is_provider {
        return None;
    }
    provider_explicit_request(sb).map(|request| ProviderRefusal {
        env: env.to_string(),
        request,
        worktree: worktree.map(str::to_string),
    })
}

/// The `$HOME` confidentiality gate (THE-215). A sealed profile promises the host
/// `$HOME` is not readable; a launch whose resolved spec would expose it — a
/// backend with no filesystem boundary (host process, Windows), `file_access =
/// "all"`/`"host"`, or a `[sandbox] mounts` entry covering `$HOME` — must be
/// **refused**, never run with a quietly weaker `sealed`. Returns the miss
/// message, or `None` when the spec is not sealed or hides `$HOME`.
pub fn home_gate(spec: &crate::sandbox::SandboxSpec) -> Option<String> {
    use crate::sandbox::BackendFamily;
    use crate::sandbox_mounts::{HomeView, home_view};
    let home = spec.seal_home.as_deref()?;
    // THE-2148: the object-store verdict recorded at spec-build time.
    if let Some(miss) = &spec.git_integrity_refusal {
        return Some(miss.clone());
    }
    // An unset/empty/relative/unresolvable `$HOME` cannot be hidden or checked:
    // refuse rather than silently disable sealing.
    let home_path = std::path::Path::new(home);
    if home.is_empty() || !home_path.is_absolute() || home_path.canonicalize().is_err() {
        return Some(format!(
            "sealed profile requires a resolvable absolute $HOME to hide, but $HOME is \
                 unset, empty, relative or does not exist. {}",
            standard_switch_hint(None)
        ));
    }
    // systemd takes mounts as `BindPaths=host:dest` property strings with no
    // quoting: a path containing whitespace or `:` would be parsed as extra
    // fields (or a different destination). Refuse the sealed launch instead.
    if spec.backend.profile().family == BackendFamily::Systemd {
        let bad = crate::sandbox_mounts::mount_path_unsafe;
        if let Some(m) = spec
            .mounts
            .iter()
            .find(|m| home_path_under(&m.dest, home_path) && (bad(&m.host) || bad(&m.dest)))
        {
            return Some(format!(
                "sealed systemd launch refused: mount `{}` contains whitespace, a quote, a \
                 backslash or ':' which systemd BindPaths cannot express safely. {}",
                m.dest,
                standard_switch_hint(None)
            ));
        }
    }
    // A mount whose host path is (or contains) a protected path — the worktree
    // being `$HOME` itself, a `~` mount — would expose the secrets inside it.
    if let Some(m) = spec.mounts.iter().find(|m| {
        crate::sandbox_mounts::sealed_mount_covers_deny_for(m, home_path, Some(&spec.worktree))
    }) {
        return Some(format!(
            "sealed profile refused: mount `{}` contains protected $HOME paths (credentials, \
             keys, thegn state); mount something narrower or use a non-sealed profile. {}",
            m.host,
            standard_switch_hint(None)
        ));
    }
    let view = home_view(spec, home_path);
    (view != HomeView::Hidden).then(|| {
        format!(
            "sealed profile requires a hidden $HOME, but the `{}` launch would leave it {} — \
             use a bwrap/systemd/OCI backend, `file_access = \"worktree\"`, and no `[sandbox] \
             mounts` entry covering $HOME (see `thegn doctor`). {}",
            spec.backend.label(),
            view.as_str(),
            standard_switch_hint(None),
        )
    })
}

/// Sealed refusal when the object store borrows objects through alternates.
pub const GIT_ALTERNATES_REFUSAL: &str = "sealed refused: this repository's object store borrows \
     objects from elsewhere (objects/info/alternates); use a private copy";
/// Sealed refusal when `objects/` holds a symlink.
pub const GIT_OBJECTS_SYMLINK_REFUSAL: &str = "sealed refused: this repository's object store \
     contains a symlink under objects/ (objects can be redirected); use a private copy";
/// Sealed refusal when the worktree's `commondir` leaves the common dir.
pub const GIT_COMMONDIR_REFUSAL: &str = "sealed refused: this worktree's commondir points \
     outside its git common dir (the object store is not this repository's own); use a private copy";
/// Warning when `objects/` holds a symlink (non-sealed profiles).
pub const GIT_OBJECTS_SYMLINK_WARNING: &str =
    "objects symlink present: an entry under objects/ is a symlink, so objects can be redirected";
/// Warning when `commondir` leaves the common dir (non-sealed profiles).
pub const GIT_COMMONDIR_WARNING: &str =
    "commondir outside: this worktree's commondir points outside its git common dir";

/// The git object-store integrity gate (THE-2148). `None` when the probe finds
/// no alternates, no symlink in `objects/` and a contained `commondir`;
/// otherwise the message for the first failing check. Sealed specs
/// (`seal_home` set: `sealed` and `sealed-tunnel`) get the refusal wording
/// (the caller refuses the launch); every other profile gets the warning
/// wording (the caller posts it and launches).
pub(crate) fn git_integrity_gate(
    spec: &crate::sandbox::SandboxSpec,
    probe: &crate::sandbox::GitProbe,
) -> Option<String> {
    let sealed = spec.seal_home.is_some();
    if probe.alternates_nonempty {
        return Some(if sealed {
            GIT_ALTERNATES_REFUSAL.to_string()
        } else {
            format!(
                "alternates present: objects from {} are shared with this sandbox",
                probe.alternates.join(", ")
            )
        });
    }
    if probe.objects_symlinks {
        return Some(
            if sealed {
                GIT_OBJECTS_SYMLINK_REFUSAL
            } else {
                GIT_OBJECTS_SYMLINK_WARNING
            }
            .to_string(),
        );
    }
    if probe.commondir_outside {
        return Some(
            if sealed {
                GIT_COMMONDIR_REFUSAL
            } else {
                GIT_COMMONDIR_WARNING
            }
            .to_string(),
        );
    }
    None
}

fn home_path_under(dest: &str, home: &std::path::Path) -> bool {
    std::path::Path::new(dest).starts_with(home)
}

/// Refuse a sealed spec when its backend cannot apply a requested hardening
/// control or enforce its file scope. Explicit hostname rules are also refused:
/// sealed forces `network = none`, but that does not make DNS-only rules an
/// egress control. Tunnel-only requests are refused by `tunnel_admission`, and
/// provider-native requests are refused before provisioning by the separate
/// THE-801a admission gate.
pub fn strict_gate(spec: &crate::sandbox::SandboxSpec) -> Option<String> {
    spec.seal_home.as_ref()?;
    let mut unsupported = crate::sandbox::unsupported_hardening(spec)
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    // A sealed profile is the fail-closed security profile. Its forced
    // `network = none` must not make an explicitly configured hostname policy
    // disappear from admission: hostname rules are DNS-only and cannot enforce
    // egress, even when the backend can enforce offline networking.
    let has_hostname_rules =
        !spec.network_allow.is_empty() || spec.network_block.iter().any(|rule| rule.trim() != "*");
    if has_hostname_rules {
        unsupported.push("hostname rules (DNS-only; not egress enforcement)".to_string());
    }
    if !file_access_enforced(spec.backend, spec.file_access) {
        let scope = match spec.file_access {
            FileAccess::Worktree => "worktree",
            FileAccess::WorktreePlusCaches => "worktree_plus_caches",
            FileAccess::Custom => "custom",
            FileAccess::All => "all",
            FileAccess::Host => "host",
            FileAccess::None => "none",
        };
        unsupported.push(format!("file_access `{scope}`"));
    }
    (!unsupported.is_empty()).then(|| {
        let remedy = if has_hostname_rules {
            "remove the hostname rules: they are DNS-only and no backend can enforce them"
        } else {
            "use a backend that can (bwrap or an OCI runtime)"
        };
        format!(
            "sealed profiles are strict: the `{}` backend cannot enforce {} — {remedy}, or use a non-sealed profile. {}",
            spec.backend.label(),
            unsupported.join(", "),
            standard_switch_hint(None)
        )
    })
}

/// How an opt-in agent/queue task's floor decision maps onto queue-entry state.
/// The load-bearing rule (the merge-guard doctrine): a fail-closed floor miss or
/// a sandbox setup failure is an **infrastructure** failure — the entry is
/// held/retried — and is never recorded as a failure of the branch or the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentGate {
    /// Run the task under the resolved sandbox (or host, if `sandbox` is off).
    Run,
    /// Run, but the floor was missed under `degrade` — carry the warning.
    RunDegraded(String),
    /// Do not run: an infrastructure failure (fail-closed miss, or the sandbox
    /// could not be set up). Hold the queue entry; NEVER blame the branch.
    InfraHold(String),
}

/// Gate an opt-in agent/queue task. `resolved` is the honest class of the
/// sandbox the task would enter, or `None` when the sandbox could not be
/// resolved / set up at all (a broken boundary). With the sandbox opt-in off the
/// task runs host-side as before (the default posture is unchanged).
pub fn agent_task_gate(
    sandbox_on: bool,
    floor: IsolationFloor,
    on_miss: OnFloorMiss,
    resolved: Option<IsolationClass>,
    best_available: IsolationClass,
) -> AgentGate {
    if !sandbox_on {
        return AgentGate::Run; // host + slice, the unchanged default.
    }
    let Some(actual) = resolved else {
        // The sandbox itself could not be established. Under a demanded floor
        // that is a broken boundary → infra hold; with no floor, it degrades to
        // the host like any other launch (fail-safe).
        return if floor.required_rank().is_some() {
            match on_miss {
                OnFloorMiss::Fail => AgentGate::InfraHold(
                    "sandbox could not be established for the queue task (infrastructure failure); \
                     the branch is not at fault"
                        .to_string(),
                ),
                OnFloorMiss::Degrade => AgentGate::RunDegraded(
                    "sandbox could not be established; running the queue task on the host".to_string(),
                ),
            }
        } else {
            AgentGate::Run
        };
    };
    match decide(floor, on_miss, actual, best_available) {
        FloorDecision::Ok | FloorDecision::BypassProvider => AgentGate::Run,
        FloorDecision::Degrade(m) => AgentGate::RunDegraded(m.message()),
        FloorDecision::Fail(m) => AgentGate::InfraHold(format!(
            "{} — held as an infrastructure failure; the branch is not marked failed",
            m.message()
        )),
    }
}

/// Gate an opted-in queue agent against both its queue floor and the `[sandbox]`
/// floor in force. The stricter decision wins (ties keep the queue decision), so
/// queue policy can raise the boundary but cannot weaken the sandbox default.
/// Disabling the sandbox, selecting backend `none`, or explicitly setting the
/// sandbox floor to `off` opts out of the inherited floor.
pub fn queue_agent_gate(
    sb: &SandboxConfig,
    floor: IsolationFloor,
    on_miss: OnFloorMiss,
    resolved: Option<IsolationClass>,
    best_available: IsolationClass,
) -> AgentGate {
    let queue_gate = agent_task_gate(true, floor, on_miss, resolved, best_available);
    let sandbox_gate = agent_task_gate(
        true,
        floor_in_force(sb, false),
        miss_policy_in_force(sb),
        resolved,
        best_available,
    );
    let severity = |gate: &AgentGate| match gate {
        AgentGate::Run => 0,
        AgentGate::RunDegraded(_) => 1,
        AgentGate::InfraHold(_) => 2,
    };
    if severity(&sandbox_gate) > severity(&queue_gate) {
        match sandbox_gate {
            AgentGate::InfraHold(reason) => AgentGate::InfraHold(format!(
                "{reason}; inherited from the [sandbox] isolation floor in force — set \
                 [sandbox] isolation_floor = \"off\" to run queue agents uncontained"
            )),
            other => other,
        }
    } else {
        queue_gate
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_backend_fix_names_backends_and_install_commands_per_os() {
        let mac = no_backend_fix(true);
        assert!(mac.starts_with(NO_BACKEND_MARKER), "{mac}");
        assert!(mac.contains("Apple `container`") && mac.contains("brew install podman"));
        assert!(mac.contains("podman machine init") && mac.contains("podman machine start"));
        assert!(mac.contains("container system start"), "{mac}");
        let linux = no_backend_fix(false);
        assert!(linux.starts_with(NO_BACKEND_MARKER), "{linux}");
        assert!(
            linux.contains("bwrap") && linux.contains("podman"),
            "{linux}"
        );
        assert!(!linux.contains("brew"), "{linux}");
    }

    fn strict_spec(backend: Backend, file_access: FileAccess) -> crate::sandbox::SandboxSpec {
        use crate::config::Network;
        use crate::sandbox::{Mount, SandboxSpec};
        SandboxSpec {
            backend,
            image: Some("img:latest".into()),
            worktree: std::path::PathBuf::from("/wt/feat"),
            mounts: vec![Mount {
                host: "/wt/feat".into(),
                dest: "/wt/feat".into(),
                ro: false,
                cache: false,
            }],
            network: Network::None,
            read_only_root: true,
            no_new_privileges: true,
            pids_limit: Some(256),
            file_access,
            name: "strict-test".into(),
            seal_home: Some("/home/u".into()),
            ..SandboxSpec::default()
        }
    }

    #[test]
    fn strict_gate_table_across_backends() {
        for backend in Backend::ALL {
            for file_access in [
                FileAccess::Worktree,
                FileAccess::WorktreePlusCaches,
                FileAccess::All,
            ] {
                let spec = strict_spec(backend, file_access);
                let expected_supported = crate::sandbox::unsupported_hardening(&spec).is_empty()
                    && file_access_enforced(spec.backend, spec.file_access);
                assert_eq!(
                    strict_gate(&spec).is_none(),
                    expected_supported,
                    "{backend:?} / {file_access:?}"
                );
            }
        }
        assert!(strict_gate(&strict_spec(Backend::Apple, FileAccess::Worktree)).is_some());
        assert!(strict_gate(&strict_spec(Backend::Systemd, FileAccess::Worktree)).is_some());
        assert!(strict_gate(&strict_spec(Backend::Bwrap, FileAccess::Worktree)).is_none());
    }

    #[test]
    fn sealed_profile_refuses_hostname_rules_for_every_backend() {
        for backend in Backend::ALL {
            for (allow, block) in [
                (vec!["allowed.example".to_string()], Vec::new()),
                (Vec::new(), vec!["blocked.example".to_string()]),
            ] {
                let mut spec = strict_spec(backend, FileAccess::All);
                spec.network_allow = allow;
                spec.network_block = block;
                let refusal = strict_gate(&spec).expect("hostname rules must not be admitted");
                assert!(refusal.contains("DNS-only"), "{backend:?}: {refusal}");
                assert!(
                    refusal.contains("not egress enforcement"),
                    "{backend:?}: {refusal}"
                );
                assert!(
                    refusal.contains("no backend can enforce"),
                    "{backend:?}: {refusal}"
                );
                assert!(
                    !refusal.contains("backend that can"),
                    "{backend:?}: {refusal}"
                );
            }
        }
    }

    #[test]
    fn sealed_profile_keeps_universal_deny_as_an_enforced_network_floor() {
        let mut spec = strict_spec(Backend::Bwrap, FileAccess::All);
        spec.network_block = vec!["*".into()];
        assert!(strict_gate(&spec).is_none());
    }

    fn integrity_probe(alt: bool, sym: bool, outside: bool) -> crate::sandbox::GitProbe {
        crate::sandbox::GitProbe {
            alternates_nonempty: alt,
            alternates: if alt {
                vec!["/shared/objects".into()]
            } else {
                vec![]
            },
            objects_symlinks: sym,
            commondir_outside: outside,
            ..Default::default()
        }
    }

    #[test]
    fn sealed_refuses_external_alternates() {
        let mut spec = crate::sandbox::SandboxSpec {
            seal_home: Some("/home/x".into()),
            ..Default::default()
        };
        let miss = git_integrity_gate(&spec, &integrity_probe(true, false, false));
        assert_eq!(miss.as_deref(), Some(GIT_ALTERNATES_REFUSAL));
        assert!(GIT_ALTERNATES_REFUSAL.contains("use a private copy"));
        spec.git_integrity_refusal = miss;
        assert_eq!(home_gate(&spec).as_deref(), Some(GIT_ALTERNATES_REFUSAL));
    }

    #[test]
    fn standard_warns_on_alternates() {
        let spec = crate::sandbox::SandboxSpec::default();
        let miss = git_integrity_gate(&spec, &integrity_probe(true, false, false)).unwrap();
        assert_eq!(
            miss,
            "alternates present: objects from /shared/objects are shared with this sandbox"
        );
        assert_eq!(home_gate(&spec), None, "a warning never refuses");
    }

    #[test]
    fn commondir_outside_refused_sealed() {
        let mut spec = crate::sandbox::SandboxSpec {
            seal_home: Some("/home/x".into()),
            ..Default::default()
        };
        let probe = integrity_probe(false, false, true);
        assert_eq!(
            git_integrity_gate(&spec, &probe).as_deref(),
            Some(GIT_COMMONDIR_REFUSAL)
        );
        let probe = integrity_probe(false, true, false);
        assert_eq!(
            git_integrity_gate(&spec, &probe).as_deref(),
            Some(GIT_OBJECTS_SYMLINK_REFUSAL)
        );
        spec.seal_home = None;
        assert_eq!(
            git_integrity_gate(&spec, &probe).as_deref(),
            Some(GIT_OBJECTS_SYMLINK_WARNING)
        );
        assert_eq!(
            git_integrity_gate(&spec, &integrity_probe(false, false, false)),
            None
        );
    }

    #[test]
    fn strict_gate_ignores_non_sealed_specs() {
        for backend in [Backend::Apple, Backend::Systemd] {
            let mut spec = strict_spec(backend, FileAccess::Worktree);
            spec.seal_home = None;
            assert_eq!(strict_gate(&spec), None, "{backend:?}");
        }
    }

    #[test]
    fn file_access_enforced_table_covers_each_backend_and_scope() {
        let scopes = [
            FileAccess::Worktree,
            FileAccess::WorktreePlusCaches,
            FileAccess::Custom,
            FileAccess::All,
            FileAccess::Host,
            FileAccess::None,
        ];
        for backend in Backend::ALL {
            for scope in scopes {
                let expected = match scope {
                    FileAccess::All | FileAccess::Host => true,
                    FileAccess::Worktree
                    | FileAccess::WorktreePlusCaches
                    | FileAccess::Custom
                    | FileAccess::None => !matches!(
                        backend,
                        Backend::Systemd
                            | Backend::None
                            | Backend::WinJobObject
                            | Backend::WinAppContainer
                    ),
                };
                assert_eq!(
                    file_access_enforced(backend, scope),
                    expected,
                    "{backend:?} / {scope:?}"
                );
            }
        }
        assert!(!file_access_enforced(
            Backend::Systemd,
            FileAccess::Worktree
        ));
        assert!(file_access_enforced(Backend::Bwrap, FileAccess::Worktree));
        assert!(!file_access_enforced(Backend::None, FileAccess::Worktree));
        assert!(file_access_enforced(Backend::Podman, FileAccess::None));
        assert!(!file_access_enforced(
            Backend::WinJobObject,
            FileAccess::Worktree
        ));
    }

    #[test]
    fn containment_summary_cases() {
        assert_eq!(
            containment_summary(false, IsolationClass::SharedKernel),
            Containment::Disabled
        );
        assert_eq!(Containment::Disabled.as_str(), "disabled");
        assert_eq!(
            containment_summary(true, IsolationClass::HostProcess),
            Containment::Uncontained
        );
        assert_eq!(Containment::Uncontained.as_str(), "not-contained");
        assert_eq!(
            containment_summary(true, IsolationClass::SharedKernel),
            Containment::Contained(IsolationClass::SharedKernel)
        );
        assert_eq!(
            containment_summary(true, IsolationClass::ProviderManaged),
            Containment::ProviderManaged
        );
        assert_eq!(Containment::ProviderManaged.as_str(), "provider-managed");
        assert_eq!(
            Containment::Contained(IsolationClass::GuestKernel).as_str(),
            "contained:guest-kernel"
        );
    }

    #[test]
    fn refusal_names_opt_outs_and_explicit_floor_degrade_and_preserves_message() {
        let FloorDecision::Fail(miss) = decide(
            IsolationFloor::SharedKernel,
            OnFloorMiss::Fail,
            IsolationClass::HostProcess,
            IsolationClass::HostProcess,
        ) else {
            panic!("expected floor miss");
        };
        let refusal = miss.refusal();
        let message = miss.message();
        assert!(refusal.contains(message.as_str()));
        assert!(refusal.contains("isolation_floor = \"off\""));
        assert!(refusal.contains("enabled = false"));
        assert!(refusal.contains("backend = \"none\""));
        assert!(refusal.contains("run on host"));
        assert!(refusal.contains("on_floor_miss = \"degrade\""));
    }

    #[test]
    fn no_floor_is_always_met() {
        for actual in [
            IsolationClass::HostProcess,
            IsolationClass::SharedKernel,
            IsolationClass::ProviderManaged,
        ] {
            assert!(class_meets(actual, IsolationFloor::Off));
            assert_eq!(
                decide(
                    IsolationFloor::Off,
                    OnFloorMiss::Fail,
                    actual,
                    IsolationClass::HostProcess
                ),
                FloorDecision::Ok
            );
        }
    }

    #[test]
    fn floor_met_by_a_stronger_runtime() {
        // guest-kernel floor, launch runs an OCI backend under krun → guest-kernel.
        assert_eq!(
            decide(
                IsolationFloor::GuestKernel,
                OnFloorMiss::Fail,
                IsolationClass::GuestKernel,
                IsolationClass::GuestKernel,
            ),
            FloorDecision::Ok
        );
        // userspace-kernel floor met by runsc.
        assert!(class_meets(
            IsolationClass::UserspaceKernel,
            IsolationFloor::UserspaceKernel
        ));
        // …and a stronger class over-satisfies a weaker floor.
        assert!(class_meets(
            IsolationClass::GuestKernel,
            IsolationFloor::SharedKernel
        ));
    }

    #[test]
    fn degraded_runtime_is_compared_as_what_it_became() {
        // Asked for userspace-kernel (runsc), but runsc was absent so the launch
        // is really shared-kernel. Missed, and `degrade` warns + proceeds.
        let d = decide(
            IsolationFloor::UserspaceKernel,
            OnFloorMiss::Degrade,
            IsolationClass::SharedKernel,
            IsolationClass::SharedKernel,
        );
        match d {
            FloorDecision::Degrade(m) => {
                assert_eq!(m.floor, IsolationFloor::UserspaceKernel);
                assert_eq!(m.actual, IsolationClass::SharedKernel);
                assert!(m.message().contains("userspace-kernel"));
                assert!(m.message().contains("shared-kernel"));
            }
            other => panic!("expected degrade, got {other:?}"),
        }
    }

    #[test]
    fn fail_closed_refuses() {
        let d = decide(
            IsolationFloor::GuestKernel,
            OnFloorMiss::Fail,
            IsolationClass::SharedKernel,
            IsolationClass::SharedKernel,
        );
        match d {
            FloorDecision::Fail(m) => {
                assert!(m.message().contains("guest-kernel"));
                // The remedy must name a way to satisfy the floor.
                assert!(!m.floor.remedy().is_empty());
            }
            other => panic!("expected fail, got {other:?}"),
        }
    }

    #[test]
    fn provider_placement_bypasses_the_floor() {
        // A managed provider is trusted, not ranked: neither counted as satisfying
        // nor as missing — reported as provider-managed, out of scope.
        for on_miss in [OnFloorMiss::Degrade, OnFloorMiss::Fail] {
            assert_eq!(
                decide(
                    IsolationFloor::GuestKernel,
                    on_miss,
                    IsolationClass::ProviderManaged,
                    IsolationClass::ProviderManaged,
                ),
                FloorDecision::BypassProvider
            );
        }
    }

    #[test]
    fn windows_jobobject_satisfies_no_floor_at_shared_kernel_or_above() {
        // A native Windows Job Object is host-process class; a container floor is
        // therefore a miss (governed by on_floor_miss).
        assert!(!class_meets(
            IsolationClass::HostProcess,
            IsolationFloor::SharedKernel
        ));
        assert!(matches!(
            decide(
                IsolationFloor::SharedKernel,
                OnFloorMiss::Fail,
                IsolationClass::HostProcess,
                IsolationClass::HostProcess,
            ),
            FloorDecision::Fail(_)
        ));
        assert!(matches!(
            decide(
                IsolationFloor::SharedKernel,
                OnFloorMiss::Degrade,
                IsolationClass::HostProcess,
                IsolationClass::HostProcess,
            ),
            FloorDecision::Degrade(_)
        ));
    }

    #[test]
    fn agent_gate_off_runs_on_the_host() {
        assert_eq!(
            agent_task_gate(
                false,
                IsolationFloor::GuestKernel,
                OnFloorMiss::Fail,
                None,
                IsolationClass::HostProcess
            ),
            AgentGate::Run
        );
    }

    #[test]
    fn agent_gate_holds_on_fail_closed_miss_and_never_blames_the_branch() {
        // A fail-closed floor the host cannot meet → the entry is held as an
        // infrastructure failure, not a branch/agent failure.
        let g = agent_task_gate(
            true,
            IsolationFloor::GuestKernel,
            OnFloorMiss::Fail,
            Some(IsolationClass::SharedKernel),
            IsolationClass::SharedKernel,
        );
        match g {
            AgentGate::InfraHold(reason) => {
                assert!(reason.contains("guest-kernel"));
                assert!(reason.to_lowercase().contains("infrastructure"));
                assert!(reason.contains("branch is not"));
            }
            other => panic!("expected infra hold, got {other:?}"),
        }
    }

    #[test]
    fn agent_gate_unresolvable_sandbox_is_infra_under_a_fail_floor() {
        // The boundary could not be established at all. With a demanded fail-closed
        // floor that is an infra hold; with degrade it runs on the host, warned;
        // with no floor it just runs.
        assert!(matches!(
            agent_task_gate(
                true,
                IsolationFloor::SharedKernel,
                OnFloorMiss::Fail,
                None,
                IsolationClass::HostProcess
            ),
            AgentGate::InfraHold(_)
        ));
        assert!(matches!(
            agent_task_gate(
                true,
                IsolationFloor::SharedKernel,
                OnFloorMiss::Degrade,
                None,
                IsolationClass::HostProcess
            ),
            AgentGate::RunDegraded(_)
        ));
        assert_eq!(
            agent_task_gate(
                true,
                IsolationFloor::Off,
                OnFloorMiss::Fail,
                None,
                IsolationClass::HostProcess
            ),
            AgentGate::Run
        );
    }

    #[test]
    fn agent_gate_runs_when_floor_is_met() {
        assert_eq!(
            agent_task_gate(
                true,
                IsolationFloor::SharedKernel,
                OnFloorMiss::Fail,
                Some(IsolationClass::SharedKernel),
                IsolationClass::SharedKernel,
            ),
            AgentGate::Run
        );
    }

    #[test]
    fn default_floor_applies_only_to_enabled_non_host_launches() {
        use crate::config::{SandboxBackend, SandboxConfig};

        let base = SandboxConfig::default();
        assert_eq!(floor_in_force(&base, false), IsolationFloor::SharedKernel);
        assert_eq!(miss_policy_in_force(&base), OnFloorMiss::Fail);
        let default_with_degrade = SandboxConfig {
            on_floor_miss: OnFloorMiss::Degrade,
            ..base.clone()
        };
        assert_eq!(
            miss_policy_in_force(&default_with_degrade),
            OnFloorMiss::Fail
        );

        let disabled = SandboxConfig {
            enabled: false,
            ..base.clone()
        };
        assert_eq!(floor_in_force(&disabled, false), IsolationFloor::Off);

        let no_backend = SandboxConfig {
            backend: SandboxBackend::None,
            ..base.clone()
        };
        assert_eq!(floor_in_force(&no_backend, false), IsolationFloor::Off);
        assert_eq!(floor_in_force(&base, true), IsolationFloor::Off);

        let explicit = SandboxConfig {
            enabled: false,
            isolation_floor: Some(IsolationFloor::GuestKernel),
            on_floor_miss: OnFloorMiss::Degrade,
            ..base.clone()
        };
        assert_eq!(floor_in_force(&explicit, true), IsolationFloor::GuestKernel);
        assert_eq!(miss_policy_in_force(&explicit), OnFloorMiss::Degrade);
        let explicit_off = SandboxConfig {
            isolation_floor: Some(IsolationFloor::Off),
            ..base
        };
        assert_eq!(floor_in_force(&explicit_off, false), IsolationFloor::Off);
    }

    #[test]
    fn isolation_report_separates_request_resolution_and_enforcement() {
        let sealed = SandboxConfig {
            profile: SandboxProfile::Sealed,
            ..SandboxConfig::default()
        };
        let contained = isolation_report(
            &sealed,
            Backend::Bwrap,
            IsolationClass::SharedKernel,
            IsolationClass::SharedKernel,
        );
        assert_eq!(contained.requested.profile, SandboxProfile::Sealed);
        assert_eq!(contained.resolved.class, IsolationClass::SharedKernel);
        assert_eq!(contained.enforced.floor, FloorEnforcement::Met);

        let uncontained = isolation_report(
            &SandboxConfig::default(),
            Backend::None,
            IsolationClass::HostProcess,
            IsolationClass::HostProcess,
        );
        assert_eq!(uncontained.enforced.floor, FloorEnforcement::MissedRefuse);
        assert_eq!(uncontained.enforced.containment, Containment::Uncontained);

        let provider = isolation_report(
            &SandboxConfig::default(),
            Backend::None,
            IsolationClass::ProviderManaged,
            IsolationClass::ProviderManaged,
        );
        assert_eq!(
            provider.enforced.floor,
            FloorEnforcement::ProviderUnverified
        );
        assert_eq!(
            provider.enforced.floor.as_str(),
            "provider-managed (unverified)"
        );

        let no_floor = SandboxConfig {
            isolation_floor: Some(IsolationFloor::Off),
            ..SandboxConfig::default()
        };
        let report = isolation_report(
            &no_floor,
            Backend::None,
            IsolationClass::HostProcess,
            IsolationClass::HostProcess,
        );
        assert_eq!(report.enforced.floor, FloorEnforcement::NoFloor);
    }

    #[test]
    fn isolation_report_file_access_spellings_cover_every_variant() {
        assert_eq!(file_access_str(FileAccess::Worktree), "worktree");
        assert_eq!(
            file_access_str(FileAccess::WorktreePlusCaches),
            "worktree_plus_caches"
        );
        assert_eq!(file_access_str(FileAccess::Custom), "custom");
        assert_eq!(file_access_str(FileAccess::All), "all");
        assert_eq!(file_access_str(FileAccess::Host), "host");
        assert_eq!(file_access_str(FileAccess::None), "none");
    }

    #[test]
    fn isolation_report_floor_enforcement_covers_every_decision() {
        let miss = FloorMiss {
            floor: IsolationFloor::GuestKernel,
            actual: IsolationClass::HostProcess,
            best_available: IsolationClass::SharedKernel,
        };
        assert_eq!(
            floor_enforcement(IsolationFloor::Off, &FloorDecision::Ok),
            FloorEnforcement::NoFloor
        );
        assert_eq!(
            floor_enforcement(IsolationFloor::SharedKernel, &FloorDecision::Ok),
            FloorEnforcement::Met
        );
        assert_eq!(
            floor_enforcement(IsolationFloor::SharedKernel, &FloorDecision::BypassProvider),
            FloorEnforcement::ProviderUnverified
        );
        assert_eq!(
            floor_enforcement(
                IsolationFloor::GuestKernel,
                &FloorDecision::Degrade(miss.clone())
            ),
            FloorEnforcement::MissedDegrade
        );
        assert_eq!(
            floor_enforcement(IsolationFloor::GuestKernel, &FloorDecision::Fail(miss)),
            FloorEnforcement::MissedRefuse
        );
        assert_eq!(FloorEnforcement::NoFloor.as_str(), "no-floor");
        assert_eq!(FloorEnforcement::Met.as_str(), "met");
        assert_eq!(
            FloorEnforcement::ProviderUnverified.as_str(),
            "provider-managed (unverified)"
        );
        assert_eq!(FloorEnforcement::MissedDegrade.as_str(), "missed-degrade");
        assert_eq!(FloorEnforcement::MissedRefuse.as_str(), "missed-refuse");
    }

    #[test]
    fn queue_agent_inherits_default_floor_when_sandbox_unresolvable() {
        let sb = SandboxConfig::default();
        match queue_agent_gate(
            &sb,
            IsolationFloor::Off,
            OnFloorMiss::Degrade,
            None,
            IsolationClass::HostProcess,
        ) {
            AgentGate::InfraHold(reason) => {
                assert!(reason.to_lowercase().contains("infrastructure"));
                assert!(reason.contains("isolation_floor"));
            }
            other => panic!("expected infra hold, got {other:?}"),
        }
    }

    #[test]
    fn queue_agent_inherits_default_floor_on_host_process_class() {
        let sb = SandboxConfig::default();
        assert!(matches!(
            queue_agent_gate(
                &sb,
                IsolationFloor::Off,
                OnFloorMiss::Degrade,
                Some(IsolationClass::HostProcess),
                IsolationClass::HostProcess,
            ),
            AgentGate::InfraHold(_)
        ));
    }

    #[test]
    fn queue_agent_degrade_cannot_weaken_default_floor() {
        let sb = SandboxConfig::default();
        assert!(matches!(
            queue_agent_gate(
                &sb,
                IsolationFloor::SharedKernel,
                OnFloorMiss::Degrade,
                None,
                IsolationClass::HostProcess,
            ),
            AgentGate::InfraHold(_)
        ));
    }

    #[test]
    fn queue_agent_stricter_queue_floor_wins() {
        let sb = SandboxConfig::default();
        match queue_agent_gate(
            &sb,
            IsolationFloor::GuestKernel,
            OnFloorMiss::Fail,
            Some(IsolationClass::SharedKernel),
            IsolationClass::SharedKernel,
        ) {
            AgentGate::InfraHold(reason) => assert!(reason.contains("guest-kernel")),
            other => panic!("expected guest-kernel hold, got {other:?}"),
        }
    }

    #[test]
    fn queue_agent_explicit_sandbox_off_and_disabled_opt_out() {
        let base = SandboxConfig::default();
        let explicit_off = SandboxConfig {
            isolation_floor: Some(IsolationFloor::Off),
            ..base.clone()
        };
        assert_eq!(
            queue_agent_gate(
                &explicit_off,
                IsolationFloor::Off,
                OnFloorMiss::Degrade,
                None,
                IsolationClass::HostProcess,
            ),
            AgentGate::Run
        );
        let disabled = SandboxConfig {
            enabled: false,
            ..base
        };
        assert_eq!(
            queue_agent_gate(
                &disabled,
                IsolationFloor::Off,
                OnFloorMiss::Degrade,
                None,
                IsolationClass::HostProcess,
            ),
            AgentGate::Run
        );
    }

    #[test]
    fn queue_agent_explicit_sandbox_degrade_degrades() {
        let sb = SandboxConfig {
            isolation_floor: Some(IsolationFloor::SharedKernel),
            on_floor_miss: OnFloorMiss::Degrade,
            ..SandboxConfig::default()
        };
        assert!(matches!(
            queue_agent_gate(
                &sb,
                IsolationFloor::Off,
                OnFloorMiss::Degrade,
                None,
                IsolationClass::HostProcess,
            ),
            AgentGate::RunDegraded(_)
        ));
    }

    #[test]
    fn queue_agent_met_floor_runs() {
        let sb = SandboxConfig::default();
        assert_eq!(
            queue_agent_gate(
                &sb,
                IsolationFloor::Off,
                OnFloorMiss::Degrade,
                Some(IsolationClass::SharedKernel),
                IsolationClass::SharedKernel,
            ),
            AgentGate::Run
        );
    }

    #[test]
    fn provider_explicit_request_table() {
        let profiles = [
            SandboxProfile::Open,
            SandboxProfile::Hardened,
            SandboxProfile::Sealed,
            SandboxProfile::SealedTunnel,
        ];
        let networks = [Network::Nat, Network::None];
        let floors = [None, Some(IsolationFloor::SharedKernel)];
        let misses = [OnFloorMiss::Degrade, OnFloorMiss::Fail];

        for profile in profiles {
            for network in networks {
                for floor in floors {
                    for miss in misses {
                        let sb = SandboxConfig {
                            profile,
                            network,
                            isolation_floor: floor,
                            on_floor_miss: miss,
                            ..SandboxConfig::default()
                        };
                        let expected = if matches!(
                            profile,
                            SandboxProfile::Sealed | SandboxProfile::SealedTunnel
                        ) {
                            Some(ExplicitIsolation::SealedProfile(profile))
                        } else if network == Network::None {
                            Some(ExplicitIsolation::NetworkNone)
                        } else if floor == Some(IsolationFloor::SharedKernel)
                            && miss == OnFloorMiss::Fail
                        {
                            Some(ExplicitIsolation::FailClosedFloor(
                                IsolationFloor::SharedKernel,
                            ))
                        } else {
                            None
                        };
                        assert_eq!(provider_explicit_request(&sb), expected);
                    }
                }
            }
        }
    }

    #[test]
    fn provider_universal_block_is_network_none() {
        let sb = SandboxConfig {
            network: Network::Nat,
            network_block: vec!["*".into()],
            profile: SandboxProfile::Hardened,
            ..SandboxConfig::default()
        };
        assert_eq!(
            provider_explicit_request(&sb),
            Some(ExplicitIsolation::NetworkNone)
        );
    }

    #[test]
    fn provider_hostname_rules_refuse_native_execution() {
        for (network_allow, network_block) in [
            (vec!["github.com".into()], vec![]),
            (vec![], vec!["example.com".into()]),
        ] {
            let sb = SandboxConfig {
                network: Network::Nat,
                network_allow,
                network_block,
                profile: SandboxProfile::Hardened,
                ..SandboxConfig::default()
            };
            assert_eq!(
                provider_explicit_request(&sb),
                Some(ExplicitIsolation::HostnameRules)
            );
        }
    }

    #[test]
    fn provider_refusal_only_for_provider_placements() {
        let sealed = SandboxConfig {
            profile: SandboxProfile::Sealed,
            ..SandboxConfig::default()
        };
        assert_eq!(provider_refusal(false, &sealed, "e"), None);
        let refusal =
            provider_refusal(true, &sealed, "e").expect("sealed provider request refuses");
        let message = refusal.to_string();
        assert!(message.contains("provider-managed (unverified)"));
        assert!(message.contains("sealed"));
        assert!(message.contains("env `e`"));
    }

    #[test]
    fn provider_default_config_is_not_refused() {
        assert_eq!(provider_refusal(true, &SandboxConfig::default(), "e"), None);
    }

    #[test]
    fn sealed_hint_home_gate_messages_name_standard() {
        let temp = tempfile::tempdir().expect("temporary HOME");
        let missing_home = temp.path().join("missing-home");
        let mut invalid_home = strict_spec(Backend::None, FileAccess::Worktree);
        invalid_home.seal_home = Some(missing_home.display().to_string());
        let invalid = home_gate(&invalid_home).expect("invalid HOME refuses");
        assert!(
            invalid.contains("thegn sandbox profile set standard"),
            "{invalid}"
        );

        let home = temp.path().to_string_lossy().into_owned();

        let mut mount = strict_spec(Backend::Bwrap, FileAccess::Worktree);
        mount.seal_home = Some(home.clone());
        mount.mounts[0].host = home.clone();
        mount.mounts[0].dest = home.clone();
        let mounted = home_gate(&mount).expect("protected HOME mount refuses");
        assert!(
            mounted.contains("thegn sandbox profile set standard"),
            "{mounted}"
        );

        let mut unsafe_systemd_mount = strict_spec(Backend::Systemd, FileAccess::Worktree);
        unsafe_systemd_mount.seal_home = Some(home.clone());
        unsafe_systemd_mount.mounts[0].host = format!("{home}/unsafe path");
        unsafe_systemd_mount.mounts[0].dest = home.clone();
        let unsafe_mount =
            home_gate(&unsafe_systemd_mount).expect("unsafe systemd mount under HOME refuses");
        assert!(
            unsafe_mount.contains("thegn sandbox profile set standard"),
            "{unsafe_mount}"
        );

        let mut visible = strict_spec(Backend::None, FileAccess::Worktree);
        visible.seal_home = Some(home);
        let visible = home_gate(&visible).expect("host backend leaves HOME visible");
        assert!(
            visible.contains("thegn sandbox profile set standard"),
            "{visible}"
        );

        let mut strict = strict_spec(Backend::Systemd, FileAccess::Worktree);
        strict.seal_home = Some(temp.path().to_string_lossy().into_owned());
        let strict = strict_gate(&strict).expect("systemd strict gate refuses");
        assert!(
            strict.contains("thegn sandbox profile set standard"),
            "{strict}"
        );
    }

    #[test]
    fn sealed_hint_refusal_classes_name_the_switch() {
        let targeted = standard_switch_hint(Some("/work/a tree/$(touch nope)'s"));
        assert!(
            targeted.contains(
                "thegn sandbox profile set standard --worktree '/work/a tree/$(touch nope)'\\''s'"
            ),
            "{targeted}"
        );
        assert!(!targeted.contains("--worktree `/work"), "{targeted}");
        assert!(standard_switch_hint(None).contains("thegn sandbox profile set standard"));

        for class in [
            crate::sandbox::RefusalClass::SealedHome,
            crate::sandbox::RefusalClass::StrictUnsupported,
        ] {
            assert!(
                class
                    .remediation()
                    .contains("thegn sandbox profile set standard"),
                "{}",
                class.remediation()
            );
        }
    }

    #[test]
    fn clear_profile_hint_quotes_registered_worktree_paths() {
        let hint = clear_profile_hint("/work/a tree/$(touch nope)'s");
        assert_eq!(
            hint,
            "Run `thegn sandbox profile clear --worktree '/work/a tree/$(touch nope)'\\''s'` to inherit the configured profile"
        );
    }

    #[test]
    fn sealed_hint_provider_refusal_for_sealed_names_the_switch() {
        let sealed = SandboxConfig {
            profile: SandboxProfile::Sealed,
            ..SandboxConfig::default()
        };
        let message = provider_refusal(true, &sealed, "e")
            .expect("sealed provider request refuses")
            .to_string();
        assert!(
            message.contains("thegn sandbox profile set standard"),
            "{message}"
        );
        assert!(message.contains("remote placement"), "{message}");
        assert!(!message.contains("remove profile"), "{message}");

        let tunnel = SandboxConfig {
            profile: SandboxProfile::SealedTunnel,
            ..SandboxConfig::default()
        };
        let tunnel_message = provider_refusal(true, &tunnel, "e")
            .expect("sealed-tunnel provider request refuses")
            .to_string();
        assert!(
            tunnel_message.contains("profile `sealed-tunnel` is a local-sandbox feature"),
            "{tunnel_message}"
        );
    }

    #[test]
    fn sealed_hint_provider_refusal_other_requests_unchanged() {
        let network_none = SandboxConfig {
            network: Network::None,
            profile: SandboxProfile::Hardened,
            ..SandboxConfig::default()
        };
        let network_message = provider_refusal(true, &network_none, "e")
            .expect("network none refuses")
            .to_string();
        assert_eq!(
            network_message,
            format!(
                "env `e` runs on a provider-managed (unverified) placement: thegn cannot enforce {} there, so the launch is refused before any provisioning, credential or upload; use a local sandbox env for this worktree, or remove {} from this env",
                ExplicitIsolation::NetworkNone.describe(),
                ExplicitIsolation::NetworkNone.describe()
            )
        );

        let floor = SandboxConfig {
            isolation_floor: Some(IsolationFloor::SharedKernel),
            on_floor_miss: OnFloorMiss::Fail,
            profile: SandboxProfile::Hardened,
            network: Network::Nat,
            ..SandboxConfig::default()
        };
        let floor_message = provider_refusal(true, &floor, "e")
            .expect("fail-closed floor refuses")
            .to_string();
        let request = ExplicitIsolation::FailClosedFloor(IsolationFloor::SharedKernel).describe();
        assert_eq!(
            floor_message,
            format!(
                "env `e` runs on a provider-managed (unverified) placement: thegn cannot enforce {request} there, so the launch is refused before any provisioning, credential or upload; use a local sandbox env for this worktree, or remove {request} from this env"
            )
        );
    }
}
