//! `[placement]` — the placement engine's config surface: whether the broker
//! runs at all, the requested placement class and its constraint floor, the
//! packing strategy, overcommit ratios, per-env resource declarations, and the
//! autoscale template lanes. Extracted as a `config.rs` sibling (the pinned
//! file carries only the `Config.placement` field + re-exports).
//!
//! Key classes follow the config-resolution doctrine
//! ([`crate::config_resolve`]): `mode`/`pack_strategy`/`on_exhaustion` are
//! preferences (most-specific wins); `strictest_allowed_mode`, `overcommit`,
//! and the autoscale table are constraints owned by trusted layers — the repo
//! overlay schema carries none of them, so a `.thegn.*` file structurally
//! cannot loosen fleet policy (the `[host.*]` precedent).

use serde::{Deserialize, Serialize};

use crate::capacity::{HostSpec, ResourceReq, overcommit_pct, parse_cpu_milli, parse_mem_mb};
use crate::config::{Config, EnvConfig, config_enum, config_warn};

fn de_placement_mode_opt<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<PlacementModePref>, D::Error> {
    let Some(raw) = Option::<String>::deserialize(d)? else {
        return Ok(None);
    };
    Ok(PlacementModePref::from_str_validated(&raw)
        .map(Some)
        .unwrap_or_else(|e| {
            config_warn(&e);
            None
        }))
}

fn de_pack_strategy_opt<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<PackStrategy>, D::Error> {
    let Some(raw) = Option::<String>::deserialize(d)? else {
        return Ok(None);
    };
    Ok(PackStrategy::from_str_validated(&raw)
        .map(Some)
        .unwrap_or_else(|e| {
            config_warn(&e);
            None
        }))
}

fn de_on_exhaustion_opt<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<OnExhaustion>, D::Error> {
    let Some(raw) = Option::<String>::deserialize(d)? else {
        return Ok(None);
    };
    Ok(OnExhaustion::from_str_validated(&raw)
        .map(Some)
        .unwrap_or_else(|e| {
            config_warn(&e);
            None
        }))
}

config_enum! {
    /// What thegn does when a *selected* non-local env (provider/ssh/k8s) can't be
    /// brought up. `halt` blocks the pane with a retry modal (never a silent host
    /// drop); `ask` blocks with a retry / run-on-host choice, surfacing the real
    /// cause; `auto` is kept for compatibility but no longer authorizes a host
    /// shell (THE-418) — it halts like `halt`. Legacy booleans still parse:
    /// `true` ⇒ `auto`, `false` ⇒ `halt` (see `de_failover`).
    pub enum FailoverMode: "failover mode" {
        Halt = "halt" | "off" | "false",
        Ask = "ask" | "prompt",
        Auto = "auto" | "host" | "on" | "true",
    } default = Halt;
}

config_enum! {
    /// Explicit headless agent launch fallback after a selected remote env
    /// cannot be brought up. `local` retries inside the configured local
    /// sandbox; unset keeps the normal halt behavior.
    pub enum AgentFailover: "agent failover" {
        Local = "local",
    } default = Local;
}

config_enum! {
    /// What thegn does when a launch would degrade to the host **because a
    /// container runtime is installed but not running** — a stopped `dockerd`, a
    /// `podman machine` that was never started, colima down. Distinct from
    /// [`FailoverMode`], which is about a selected *env* failing to come up:
    /// this is about a runtime that is one command from working.
    ///
    /// `ask` (default) puts the choice to the user — start it, run on the host,
    /// or cancel; `start` runs the start command unattended and re-resolves;
    /// `host` keeps the old silent degrade (now at least truthfully labelled);
    /// `cancel` refuses to launch uncontained.
    pub enum OnDormant: "dormant-runtime policy" {
        Ask = "ask" | "prompt",
        Start = "start" | "auto",
        Host = "host" | "ignore",
        Cancel = "cancel" | "halt",
    } default = Ask;
}

impl FailoverMode {
    /// A bring-up failure blocks the pane (raising a modal) rather than silently
    /// degrading to the host. True for every mode: `auto` is a compatibility
    /// alias that no longer authorizes a host shell (THE-418), so it halts like
    /// `halt`; only `ask` adds the run-on-host choice to the modal.
    pub fn blocks(self) -> bool {
        match self {
            FailoverMode::Halt | FailoverMode::Ask | FailoverMode::Auto => true,
        }
    }
    /// Legacy bool mapping: `true` allowed a host fallback (`auto`), `false`
    /// halted.
    fn from_bool(b: bool) -> Self {
        if b {
            FailoverMode::Auto
        } else {
            FailoverMode::Halt
        }
    }
}

/// Deserialize `failover` accepting BOTH the modern string form (`halt`/`ask`/
/// `auto`) and a legacy boolean (`true` ⇒ [`FailoverMode::Auto`], `false` ⇒
/// [`FailoverMode::Halt`]), so existing `failover = true/false` configs still
/// parse. Used via `#[serde(deserialize_with)]` on the two `failover` fields.
pub(crate) fn de_failover<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<FailoverMode, D::Error> {
    struct V;
    impl serde::de::Visitor<'_> for V {
        type Value = FailoverMode;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a failover mode (\"halt\"/\"ask\"/\"auto\") or a boolean")
        }
        fn visit_bool<E>(self, b: bool) -> Result<FailoverMode, E> {
            Ok(FailoverMode::from_bool(b))
        }
        fn visit_str<E>(self, s: &str) -> Result<FailoverMode, E> {
            Ok(FailoverMode::from_str_validated(s).unwrap_or_else(|e| {
                config_warn(&e);
                FailoverMode::default()
            }))
        }
    }
    d.deserialize_any(V)
}

/// The per-env `Option<FailoverMode>` variant: only invoked when the key is
/// present (struct `#[serde(default)]` covers absence ⇒ `None`), so it always
/// yields `Some`.
pub(crate) fn de_failover_opt<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<FailoverMode>, D::Error> {
    de_failover(d).map(Some)
}

config_enum! {
    /// `placement.mode` / `[env.<n>] placement_mode` — the *requested*
    /// placement class. `auto` lets the broker choose (packed when trust and
    /// capacity allow, dedicated otherwise); clamped by the resolved
    /// `strictest_allowed_mode` floor as the final resolution step.
    pub enum PlacementModePref: "placement mode" {
        Auto = "auto",
        Packed = "packed" | "pack",
        Dedicated = "dedicated" | "exclusive",
    } default = Auto;
}

/// Deserialize a placement-mode CONSTRAINT floor (`[placement]
/// strictest_allowed_mode`, `[zone.<n>] placement_floor`). Unlike a preference,
/// a typo here must not fall back to the enum default `auto` — that means "no
/// floor" and would silently let every env pack onto shared hosts. Production
/// admission rejects unknown values before Serde; a tolerant direct load warns
/// and fails closed to the strictest class, `dedicated`.
pub(crate) fn de_mode_floor<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<PlacementModePref, D::Error> {
    let s = String::deserialize(d)?;
    Ok(
        PlacementModePref::from_str_validated(&s).unwrap_or_else(|e| {
            config_warn(&format!(
                "{e}; placement mode floor fails closed to \"dedicated\""
            ));
            PlacementModePref::Dedicated
        }),
    )
}

/// The `Option` form of `de_mode_floor` for the per-zone floor: only invoked
/// when the key is present (absence ⇒ `None` via `#[serde(default)]`).
pub(crate) fn de_mode_floor_opt<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<PlacementModePref>, D::Error> {
    de_mode_floor(d).map(Some)
}

config_enum! {
    /// `placement.pack_strategy` — how eligible hosts are ranked for packing:
    /// `bin-pack` consolidates (most-utilized first, lets idle hosts drain and
    /// scale down); `spread` load-balances (least-utilized first, smaller
    /// blast radius / latency headroom).
    pub enum PackStrategy: "pack strategy" {
        BinPack = "bin-pack" | "bin_pack" | "binpack",
        Spread = "spread",
    } default = BinPack;
}

config_enum! {
    /// `placement.preset` — a named bundle of PREFERENCE defaults (never
    /// constraints). Expansion fills only keys still at their built-in
    /// defaults, so any explicitly-set key wins; everything still flows
    /// through zone clamps + the mode floor.
    pub enum PlacementPreset: "placement preset" {
        None = "none" | "",
        Balanced = "balanced",
        CostOptimized = "cost_optimized" | "cost-optimized",
        LatencyOptimized = "latency_optimized" | "latency-optimized",
        Isolated = "isolated",
    } default = None;
}

config_enum! {
    /// `placement.on_exhaustion` — what happens when every lane is exhausted:
    /// `queue` falls through once and nudges when capacity frees (re-open to
    /// place), `reject` silently falls back to the env's non-engine path,
    /// `error` halts loudly.
    pub enum OnExhaustion: "on exhaustion" {
        Queue = "queue" | "wait",
        Reject = "reject" | "fallback",
        Error = "error" | "halt",
    } default = Queue;
}

/// The strictness lattice for the mode floor (higher = stricter): a floor of
/// `dedicated` collapses `auto`'s choice set to dedicated-only.
fn mode_rank(m: PlacementModePref) -> u8 {
    match m {
        PlacementModePref::Auto => 0,
        PlacementModePref::Packed => 1,
        PlacementModePref::Dedicated => 2,
    }
}

/// Clamp a requested mode by a constraint floor: the request may be stricter,
/// never looser.
pub fn clamp_mode(pref: PlacementModePref, floor: PlacementModePref) -> PlacementModePref {
    if mode_rank(pref) < mode_rank(floor) {
        floor
    } else {
        pref
    }
}

/// A declared resource ask (`[env.<n>.resources]` /
/// `[placement.default_resources]`). String quantities share the container
/// `--cpus`/`--memory` grammar (`"2"`, `"0.5"`, `"500m"` cpus; `"4g"`,
/// `"512m"`, bare-MiB memory); empty = unset.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ResourcesDecl {
    /// CPU floor the scheduler reserves.
    pub cpu: String,
    /// Memory floor the scheduler reserves.
    pub memory: String,
    /// Optional cpu ceiling — feeds the container `--cpus` limit when the
    /// resolved sandbox declares none of its own. Not part of the fits math.
    pub cpu_max: String,
    /// Optional memory ceiling (same contract as `cpu_max`).
    pub memory_max: String,
}

impl ResourcesDecl {
    pub fn is_empty(&self) -> bool {
        self.cpu.is_empty()
            && self.memory.is_empty()
            && self.cpu_max.is_empty()
            && self.memory_max.is_empty()
    }

    /// Lower to the integer [`ResourceReq`], falling back per-field to
    /// `fallback` (the `[placement.default_resources]` lowering, itself backed
    /// by [`ResourceReq::default`]). Unparseable values warn and fall back —
    /// a typo'd floor must never silently become "no reservation".
    pub fn to_req(&self, fallback: &ResourceReq, ctx: &str) -> ResourceReq {
        let parse = |raw: &str, what: &str, parsed: Option<u64>, fb: u64| -> u64 {
            if raw.trim().is_empty() {
                return fb;
            }
            match parsed {
                Some(v) => v,
                None => {
                    config_warn(&format!("{ctx} {what}: unparseable quantity {raw:?}"));
                    fb
                }
            }
        };
        let cpu = parse(
            &self.cpu,
            "cpu",
            parse_cpu_milli(&self.cpu).map(u64::from),
            u64::from(fallback.cpu_floor_milli),
        ) as u32;
        let mem = parse(
            &self.memory,
            "memory",
            parse_mem_mb(&self.memory),
            fallback.mem_floor_mb,
        );
        let opt = |raw: &str, what: &str, parsed: Option<u64>, fb: Option<u64>| -> Option<u64> {
            if raw.trim().is_empty() {
                return fb;
            }
            match parsed {
                Some(v) => Some(v),
                None => {
                    config_warn(&format!("{ctx} {what}: unparseable quantity {raw:?}"));
                    fb
                }
            }
        };
        ResourceReq {
            cpu_floor_milli: cpu,
            mem_floor_mb: mem,
            cpu_ceiling_milli: opt(
                &self.cpu_max,
                "cpu_max",
                parse_cpu_milli(&self.cpu_max).map(u64::from),
                fallback.cpu_ceiling_milli.map(u64::from),
            )
            .map(|v| v as u32),
            mem_ceiling_mb: opt(
                &self.memory_max,
                "memory_max",
                parse_mem_mb(&self.memory_max),
                fallback.mem_ceiling_mb,
            ),
        }
    }
}

/// One `[[placement.autoscale.managed]]` entry — an ordered failover lane the
/// engine may create a Managed host from when the pool is exhausted.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ManagedTemplate {
    /// VPS provider kind (`"hetzner"` today — must be create-sizable; cloud
    /// sandbox providers are spillover, not managed hosts).
    pub provider: String,
    /// Vendor region/location (empty ⇒ provider default).
    pub region: String,
    /// Vendor size/plan (e.g. Hetzner `cx32`). Empty or `"auto"` selects the
    /// provider's default plan; set it explicitly so capacity and price
    /// accounting name a concrete plan.
    pub size: String,
    /// Declared machine size of this plan — authoritative for the capacity
    /// index from create time.
    pub cpu: String,
    pub memory: String,
    /// Max concurrent hosts from this lane (`0` ⇒ 1).
    pub max: u32,
}

impl ManagedTemplate {
    /// The lane's declared spec; `None` (with a warn) when cpu/memory are
    /// missing or unparseable — a spec-less lane can never satisfy `fits`.
    pub fn spec(&self) -> Option<HostSpec> {
        let cpu = parse_cpu_milli(&self.cpu);
        let mem = parse_mem_mb(&self.memory);
        match (cpu, mem) {
            (Some(c), Some(m)) => Some(HostSpec {
                cpu_milli: c,
                mem_mb: m,
            }),
            _ => {
                config_warn(&format!(
                    "[[placement.autoscale.managed]] {}/{}: needs parseable cpu + memory",
                    self.provider, self.size
                ));
                None
            }
        }
    }

    /// Stable lane key for cooldown markers (`tpl:<provider>/<size>`).
    pub fn lane_key(&self) -> String {
        format!("tpl:{}/{}", self.provider.trim(), self.size.trim())
    }

    pub fn effective_max(&self) -> u32 {
        if self.max == 0 { 1 } else { self.max }
    }
}

/// `[placement.autoscale]` — creating (and destroying) Managed hosts on
/// demand.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct AutoscaleConfig {
    /// Master switch. Enabling it IS the install/create consent for hosts the
    /// engine provisions — thegn created the box, so `install_runtime`
    /// lowers to `auto` on those hosts.
    pub enabled: bool,
    /// Ceiling on engine-created hosts across all lanes (`0` ⇒ unlimited is
    /// NOT allowed for a paid resource — 0 means the built-in default 3).
    pub max_hosts: u32,
    /// Floor kept alive by scale-down (warm capacity).
    pub min_hosts: u32,
    /// A Managed host with zero tenants for longer than this is destroyed.
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub scale_down_idle_secs: u64,
    /// Base cooldown after a lane's create failure (escalates per consecutive
    /// failure, capped).
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub cooldown_secs: u64,
    /// Ordered failover lanes.
    pub managed: Vec<ManagedTemplate>,
}

impl Default for AutoscaleConfig {
    fn default() -> Self {
        AutoscaleConfig {
            enabled: false,
            max_hosts: 0,
            min_hosts: 0,
            scale_down_idle_secs: 900,
            cooldown_secs: 60,
            managed: Vec::new(),
        }
    }
}

impl AutoscaleConfig {
    pub fn effective_max_hosts(&self) -> u32 {
        if self.max_hosts == 0 {
            3
        } else {
            self.max_hosts
        }
    }
}

/// One `[placement.fleet_budget.<provider>]` entry: hourly USD burn limits
/// for one provider's sandboxes (`0` = off). `warn_hourly` turns the masthead
/// fleet badge amber; `max_hourly` refuses NEW provider sandboxes while the
/// provider's burn is at or above it (resume/reuse is never refused).
#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct FleetBudget {
    /// Hourly burn (USD/h) at which the fleet badge warns. `0` = off.
    pub warn_hourly: f64,
    /// Hourly burn (USD/h) at which a new sandbox is refused. `0` = off.
    pub max_hourly: f64,
}

/// `[placement]` — the engine's global/profile-layer table. Off by default:
/// with `enabled = false` every existing spawn path is byte-identical.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct PlacementConfig {
    /// Master switch for the broker. Off ⇒ inert (no decisions, no tenancy).
    pub enabled: bool,
    /// Named preference bundle (see [`PlacementPreset`]).
    pub preset: PlacementPreset,
    /// Requested placement class (preference; `[env.<n>] placement_mode`
    /// overrides per env). Unset ⇒ the preset's value, else `auto`.
    ///
    /// The three preference keys are `Option` so "unset" is distinguishable
    /// from "explicitly set to the built-in default": a preset fills only the
    /// unset ones, so an explicit `mode = "auto"` beats `preset = "isolated"`.
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "de_placement_mode_opt"
    )]
    pub mode: Option<PlacementModePref>,
    /// Constraint floor on the mode (trusted layers only): requests may be
    /// stricter, never looser. `auto` = no floor. Production admission rejects
    /// unknown values; tolerant direct loads fail closed to `dedicated` (see
    /// `de_mode_floor`).
    #[serde(deserialize_with = "de_mode_floor")]
    pub strictest_allowed_mode: PlacementModePref,
    /// Unset ⇒ the preset's value, else `bin-pack`.
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "de_pack_strategy_opt"
    )]
    pub pack_strategy: Option<PackStrategy>,
    /// Unset ⇒ the preset's value, else `queue`.
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "de_on_exhaustion_opt"
    )]
    pub on_exhaustion: Option<OnExhaustion>,
    /// CPU overcommit ratio for packing ceilings (floors are declared asks,
    /// not real usage — 2.0 is conservative for dev workloads).
    pub overcommit: f64,
    /// Memory overcommit ratio (1.0: memory is not compressible).
    pub mem_overcommit: f64,
    /// Fallback resource ask when an env declares none.
    pub default_resources: ResourcesDecl,
    /// Compounding-uncertainty haircut for INDEPENDENT hosts (percent,
    /// clamped 1..=100): their packing ceiling is
    /// `min(declared, probed) × overcommit × this` — an uncontrolled box
    /// carries invisible co-workloads and thegn has no eviction lever.
    pub independent_safety_pct: u32,
    /// Max age of a host's measured headroom sample before a placement
    /// decision refreshes it (lazily — never the idle ticker).
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub headroom_ttl_secs: u64,
    /// Ordered SPILLOVER lane: `[env.<name>]` entries with a provider
    /// placement, tried (health- and budget-gated) when the owned pool and
    /// autoscale are exhausted. Empty ⇒ no spillover.
    pub spillover_envs: Vec<String>,
    /// `[placement.price]` — hourly USD rates for the compute ledger, keyed
    /// `"<provider>:<size>"` (autoscaled hosts) or `"<provider>"`. Unpriced
    /// resources meter at 0 with a one-time warning.
    pub price: std::collections::BTreeMap<String, f64>,
    /// Monthly compute spend cap in USD for the `global` ledger scope
    /// (`0` ⇒ uncapped). Breach refuses/queues PAID lanes (autoscale,
    /// spillover) while packing onto already-paid hosts keeps serving.
    pub max_monthly_spend: f64,
    /// `[placement.fleet_budget.<provider>]` — hourly burn budgets keyed by
    /// the env provider name (`fly`, `digitalocean`, …), compared against the
    /// `thegn fleet cost` per-provider estimate.
    pub fleet_budget: std::collections::BTreeMap<String, FleetBudget>,
    pub autoscale: AutoscaleConfig,
}

impl Default for PlacementConfig {
    fn default() -> Self {
        PlacementConfig {
            enabled: false,
            preset: PlacementPreset::None,
            mode: None,
            strictest_allowed_mode: PlacementModePref::Auto,
            pack_strategy: None,
            on_exhaustion: None,
            overcommit: 2.0,
            mem_overcommit: 1.0,
            default_resources: ResourcesDecl::default(),
            independent_safety_pct: 85,
            headroom_ttl_secs: 60,
            spillover_envs: Vec::new(),
            price: std::collections::BTreeMap::new(),
            max_monthly_spend: 0.0,
            fleet_budget: std::collections::BTreeMap::new(),
            autoscale: AutoscaleConfig::default(),
        }
    }
}

impl PlacementConfig {
    /// `config validate` refusals for `[placement.fleet_budget]`: a negative
    /// or non-finite limit is never a usable budget.
    pub fn fleet_budget_errors(&self) -> Vec<String> {
        let mut errs = Vec::new();
        for (provider, budget) in &self.fleet_budget {
            for (key, value) in [
                ("warn_hourly", budget.warn_hourly),
                ("max_hourly", budget.max_hourly),
            ] {
                if !value.is_finite() || value < 0.0 {
                    errs.push(format!(
                        "placement.fleet_budget.{provider}.{key} must be a finite non-negative USD/h amount (0 = off)"
                    ));
                }
            }
        }
        errs
    }

    /// Config validation/admission refusals for the spend keys
    /// (`max_monthly_spend`, `[placement.price]`): a negative or non-finite
    /// amount is never a usable cap or rate. Unrefused, a negative or `nan`
    /// cap reads as "uncapped" and a negative or `nan` rate meters at $0
    /// without the unpriced warning.
    pub fn spend_errors(&self) -> Vec<String> {
        let mut errs = Vec::new();
        if !self.max_monthly_spend.is_finite() || self.max_monthly_spend < 0.0 {
            errs.push(
                "placement.max_monthly_spend: must be a finite non-negative USD amount (0 = uncapped)"
                    .to_string(),
            );
        }
        for (key, rate) in &self.price {
            if !rate.is_finite() || *rate < 0.0 {
                errs.push(format!(
                    "{}: must be a finite non-negative USD/h rate",
                    crate::config_validate::join_key("placement.price", key)
                ));
            }
        }
        errs
    }

    /// Config validation warnings for `[[placement.autoscale.managed]]`: a
    /// lane the engine can never create a host from (an invalid size slug, no
    /// parseable spec, a provider that is not a sizable VPS kind), a lane that
    /// relies on the provider's default plan (omitted or `auto` size), and two
    /// entries that collapse to one lane key. None of these stop the engine;
    /// each is found out only when the pool is exhausted or a host is metered.
    pub fn autoscale_warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        let lanes = &self.autoscale.managed;
        let mut first_by_key: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for (i, t) in lanes.iter().enumerate() {
            let label = format!("placement.autoscale.managed[{i}]");
            if !crate::config::vps_provider_kind(&t.provider) {
                warnings.push(format!(
                    "{label}.provider: {:?} is not a sizable VPS provider — this lane can never create a host",
                    t.provider.trim()
                ));
            }
            if t.size.is_empty() || t.size == "auto" {
                warnings.push(format!(
                    "{label}.size: no explicit plan — provisioning falls back to the provider's default size, capacity accounting uses the declared cpu/memory, and [placement.price] looks up `{}:{}` rather than a concrete plan rate; set size explicitly",
                    t.provider.trim(),
                    t.size.trim()
                ));
            } else if !crate::provider_admission::vps_size_is_admitted(&t.size) {
                warnings.push(format!(
                    "{label}.size: {:?} is not a valid plan slug — this lane can never create a host",
                    t.size
                ));
            }
            if parse_cpu_milli(&t.cpu).is_none() || parse_mem_mb(&t.memory).is_none() {
                warnings.push(format!(
                    "{label}: needs parseable cpu + memory — a lane without a declared spec never fits a request"
                ));
            }
            let key = t.lane_key();
            if let Some(k) = first_by_key.get(&key).copied() {
                warnings.push(format!(
                    "{label}: same provider and size as managed[{k}] — both entries share one host count and one create-failure cooldown ({key}), so this is not an independent failover lane"
                ));
            } else {
                first_by_key.insert(key, i);
            }
        }
        warnings
    }

    /// `config validate` warnings for `[placement.fleet_budget]`: a key that
    /// is not a known API provider never matches a fleet row, and a warn
    /// limit above the max limit can never show before the refusal.
    pub fn fleet_budget_warnings(&self) -> Vec<String> {
        use crate::config::EnvProviderKind;
        let mut warnings = Vec::new();
        for (provider, budget) in &self.fleet_budget {
            if !matches!(
                EnvProviderKind::from_str_validated(provider),
                Ok(kind)
                    if kind != EnvProviderKind::Custom
                        && kind != EnvProviderKind::ClaudeManaged
                        && kind.as_str() == provider
            ) {
                warnings.push(format!(
                    "placement.fleet_budget.{provider}: unknown provider {provider:?} — no fleet row will match it"
                ));
            }
            if budget.max_hourly > 0.0 && budget.warn_hourly > budget.max_hourly {
                warnings.push(format!(
                    "placement.fleet_budget.{provider}: warn_hourly {} is above max_hourly {} — the warning can never show before the cap",
                    budget.warn_hourly, budget.max_hourly
                ));
            }
        }
        warnings
    }
}

impl PlacementPreset {
    /// Expand into the still-unset preference keys of `pl`. A key the config
    /// set explicitly — even to its built-in default — is left alone. Presets
    /// are structurally unable to touch constraint keys (they only ever assign
    /// the preference fields below).
    pub fn expand_into(self, pl: &mut PlacementConfig) {
        let mut set = |mode: PlacementModePref, pack: PackStrategy, on: OnExhaustion| {
            pl.mode.get_or_insert(mode);
            pl.pack_strategy.get_or_insert(pack);
            pl.on_exhaustion.get_or_insert(on);
        };
        match self {
            PlacementPreset::None | PlacementPreset::Balanced => {}
            PlacementPreset::CostOptimized => set(
                PlacementModePref::Packed,
                PackStrategy::BinPack,
                OnExhaustion::Queue,
            ),
            PlacementPreset::LatencyOptimized => set(
                PlacementModePref::Auto,
                PackStrategy::Spread,
                OnExhaustion::Reject,
            ),
            PlacementPreset::Isolated => set(
                PlacementModePref::Dedicated,
                PackStrategy::Spread,
                OnExhaustion::Error,
            ),
        }
    }
}

/// The fully-resolved placement policy for one spawn — the broker's ONLY
/// config input (it never re-derives trust or re-reads raw layers).
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedPlacement {
    pub enabled: bool,
    /// The clamped mode (request vs. the max of the global + zone floors).
    pub mode: PlacementModePref,
    pub pack_strategy: PackStrategy,
    pub on_exhaustion: OnExhaustion,
    pub overcommit_cpu_pct: u32,
    pub overcommit_mem_pct: u32,
    pub req: ResourceReq,
    /// The floor collapsed a looser request (surfaced by `placement explain`).
    pub floor_applied: bool,
}

/// Resolve the placement policy for one env: global `[placement]` → env
/// `placement_mode`/`resources` → the terminal mode-floor clamp (the max of
/// `strictest_allowed_mode` and the zone's `placement_floor`). Pure.
pub fn resolve_placement(
    cfg: &Config,
    env: Option<&EnvConfig>,
    zone_floor: Option<PlacementModePref>,
) -> ResolvedPlacement {
    let mut expanded = cfg.placement.clone();
    expanded.preset.expand_into(&mut expanded);
    let pl = &expanded;
    let requested = env
        .and_then(|e| e.placement_mode)
        .unwrap_or(pl.mode.unwrap_or_default());
    let floor = match zone_floor {
        Some(zf) if mode_rank(zf) > mode_rank(pl.strictest_allowed_mode) => zf,
        _ => pl.strictest_allowed_mode,
    };
    let mode = clamp_mode(requested, floor);
    let defaults = pl
        .default_resources
        .to_req(&ResourceReq::default(), "[placement.default_resources]");
    let req = match env {
        Some(e) if !e.resources.is_empty() => e.resources.to_req(&defaults, "[env.*.resources]"),
        _ => defaults,
    };
    ResolvedPlacement {
        enabled: pl.enabled,
        mode,
        pack_strategy: pl.pack_strategy.unwrap_or_default(),
        on_exhaustion: pl.on_exhaustion.unwrap_or_default(),
        overcommit_cpu_pct: overcommit_pct(pl.overcommit),
        overcommit_mem_pct: overcommit_pct(pl.mem_overcommit),
        req,
        floor_applied: mode != requested,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_from(toml: &str) -> Config {
        toml::from_str(toml).unwrap()
    }

    #[test]
    fn spend_cap_and_price_rates_must_be_finite_and_non_negative() {
        assert!(PlacementConfig::default().spend_errors().is_empty());
        // `max_monthly_spend > 0.0` is the "capped" test, so each of these
        // used to validate clean and mean "uncapped".
        for bad in [-1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let pl = PlacementConfig {
                max_monthly_spend: bad,
                ..PlacementConfig::default()
            };
            let errs = pl.spend_errors();
            assert_eq!(errs.len(), 1, "{bad}: {errs:?}");
            assert!(errs[0].contains("placement.max_monthly_spend"), "{errs:?}");
        }
        // A negative rate is clamped to zero by the ledger, so the host runs
        // unpriced and its spend never reaches the cap.
        let cfg = cfg_from(
            r#"
            [placement]
            max_monthly_spend = 20.0
            [placement.price]
            "hetzner:cx32" = -0.5
            hetzner = 0.02
            "#,
        );
        let errs = cfg.placement.spend_errors();
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(
            errs[0].starts_with("placement.price.\"hetzner:cx32\": "),
            "{errs:?}"
        );
    }

    #[test]
    fn config_validate_names_spend_cap_and_price_rate_by_key() {
        let errors =
            crate::config_validate::validate_str("[placement]\nmax_monthly_spend = -1.0\n");
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].starts_with("placement.max_monthly_spend: "),
            "{errors:?}"
        );
        assert!(errors[0].contains("finite non-negative"), "{errors:?}");
        assert!(errors[0].contains("(line 2,"), "{errors:?}");

        let errors =
            crate::config_validate::validate_str("[placement.price]\n\"hetzner:cx32\" = -0.5\n");
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].starts_with("placement.price.\"hetzner:cx32\": "),
            "{errors:?}"
        );
        assert!(errors[0].contains("finite non-negative"), "{errors:?}");
        assert!(errors[0].contains("(line 2,"), "{errors:?}");

        // Finite positive and explicit zero values are valid.
        assert!(
            crate::config_validate::validate_str(
                "[placement]\nmax_monthly_spend = 0.0\n\
                 [placement.price]\n\"hetzner:cx32\" = 0.0\nhetzner = 12.5\n"
            )
            .is_empty()
        );

        for body in [
            "[placement]\nmax_monthly_spend = nan\n",
            "[placement]\nmax_monthly_spend = inf\n",
            "[placement]\nmax_monthly_spend = -inf\n",
            "[placement.price]\n\"hetzner:cx32\" = nan\n",
            "[placement.price]\nhetzner = inf\n",
        ] {
            let errors = crate::config_validate::validate_str(body);
            assert!(
                errors.iter().any(|error| error.contains("placement.")),
                "{body:?}: {errors:?}"
            );
        }
    }

    #[test]
    fn unknown_mode_floor_fails_closed_to_dedicated() {
        // THE-3352: a typo in a constraint floor used to resolve to the enum
        // default `auto` ("no floor"), silently allowing packed placement.
        let cfg = cfg_from(
            r#"
            [placement]
            strictest_allowed_mode = "dedicate"
            "#,
        );
        assert_eq!(
            cfg.placement.strictest_allowed_mode,
            PlacementModePref::Dedicated
        );
        // A packed request is clamped up to the (fail-closed) floor.
        assert_eq!(
            clamp_mode(
                PlacementModePref::Packed,
                cfg.placement.strictest_allowed_mode
            ),
            PlacementModePref::Dedicated
        );
        // Valid values and aliases still parse as written.
        let cfg = cfg_from("[placement]\nstrictest_allowed_mode = \"pack\"\n");
        assert_eq!(
            cfg.placement.strictest_allowed_mode,
            PlacementModePref::Packed
        );
        // The per-zone floor is a constraint too and fails closed the same way.
        let z: crate::zone::ZoneConfig =
            toml::from_str("placement_floor = \"exclusve\"\n").unwrap();
        assert_eq!(z.placement_floor, Some(PlacementModePref::Dedicated));
        let z: crate::zone::ZoneConfig = toml::from_str("").unwrap();
        assert_eq!(z.placement_floor, None);
    }

    #[test]
    fn defaults_are_off_and_safe() {
        let pl = PlacementConfig::default();
        assert!(!pl.enabled);
        assert_eq!(pl.mode, None);
        assert_eq!(pl.strictest_allowed_mode, PlacementModePref::Auto);
        assert_eq!(pl.pack_strategy, None);
        assert_eq!(pl.on_exhaustion, None);
        let r = resolve_placement(&cfg_from(""), None, None);
        assert_eq!(r.mode, PlacementModePref::Auto);
        assert_eq!(r.pack_strategy, PackStrategy::BinPack);
        assert_eq!(r.on_exhaustion, OnExhaustion::Queue);
        assert_eq!(pl.overcommit, 2.0);
        assert_eq!(pl.mem_overcommit, 1.0);
        assert!(!pl.autoscale.enabled);
        assert_eq!(pl.autoscale.effective_max_hosts(), 3);
    }

    #[test]
    fn toml_round_trip_and_aliases() {
        let cfg = cfg_from(
            r#"
            [placement]
            enabled = true
            mode = "pack"
            strictest_allowed_mode = "packed"
            pack_strategy = "bin_pack"
            on_exhaustion = "halt"
            overcommit = 1.5
            [placement.default_resources]
            cpu = "0.5"
            memory = "1g"
            [placement.autoscale]
            enabled = true
            max_hosts = 2
            [[placement.autoscale.managed]]
            provider = "hetzner"
            size = "cx32"
            cpu = "4"
            memory = "8g"
            max = 2
            "#,
        );
        let pl = &cfg.placement;
        assert!(pl.enabled);
        assert_eq!(pl.mode, Some(PlacementModePref::Packed), "alias `pack`");
        assert_eq!(pl.on_exhaustion, Some(OnExhaustion::Error), "alias `halt`");
        assert_eq!(pl.overcommit, 1.5);
        assert_eq!(pl.autoscale.managed.len(), 1);
        let t = &pl.autoscale.managed[0];
        assert_eq!(t.lane_key(), "tpl:hetzner/cx32");
        assert_eq!(
            t.spec(),
            Some(HostSpec {
                cpu_milli: 4000,
                mem_mb: 8192
            })
        );
        assert_eq!(t.effective_max(), 2);
    }

    #[test]
    fn template_without_spec_is_none_and_zero_max_is_one() {
        let t = ManagedTemplate {
            provider: "hetzner".into(),
            size: "cx22".into(),
            ..Default::default()
        };
        assert_eq!(t.spec(), None);
        assert_eq!(t.effective_max(), 1);
        let bad = ManagedTemplate {
            cpu: "lots".into(),
            memory: "8g".into(),
            ..Default::default()
        };
        assert_eq!(bad.spec(), None);
    }

    #[test]
    fn mode_floor_lattice() {
        use PlacementModePref::*;
        // request × floor → clamped
        for (req, floor, want) in [
            (Auto, Auto, Auto),
            (Auto, Packed, Packed),
            (Auto, Dedicated, Dedicated),
            (Packed, Auto, Packed),
            (Packed, Dedicated, Dedicated),
            (Dedicated, Auto, Dedicated),
            (Dedicated, Packed, Dedicated),
            (Dedicated, Dedicated, Dedicated),
        ] {
            assert_eq!(clamp_mode(req, floor), want, "{req:?} under {floor:?}");
        }
    }

    #[test]
    fn resolve_applies_env_pref_and_the_stricter_floor() {
        let cfg = cfg_from(
            r#"
            [placement]
            enabled = true
            mode = "packed"
            strictest_allowed_mode = "packed"
            [env.iso]
            placement_mode = "auto"
            "#,
        );
        // Zone floor (dedicated) is stricter than the global floor (packed).
        let r = resolve_placement(&cfg, cfg.env.get("iso"), Some(PlacementModePref::Dedicated));
        assert_eq!(r.mode, PlacementModePref::Dedicated);
        assert!(r.floor_applied);

        // No zone floor: env `auto` clamps to the global `packed` floor.
        let r2 = resolve_placement(&cfg, cfg.env.get("iso"), None);
        assert_eq!(r2.mode, PlacementModePref::Packed);
        assert!(r2.floor_applied);

        // Env absent ⇒ global mode, already at the floor ⇒ not flagged.
        let r3 = resolve_placement(&cfg, None, None);
        assert_eq!(r3.mode, PlacementModePref::Packed);
        assert!(!r3.floor_applied);
    }

    #[test]
    fn resolve_resources_env_over_default_over_builtin() {
        let cfg = cfg_from(
            r#"
            [placement]
            [placement.default_resources]
            cpu = "0.5"
            memory = "1g"
            [env.big]
            [env.big.resources]
            cpu = "4"
            memory = "8g"
            cpu_max = "8"
            [env.plain]
            "#,
        );
        let big = resolve_placement(&cfg, cfg.env.get("big"), None);
        assert_eq!(big.req.cpu_floor_milli, 4000);
        assert_eq!(big.req.mem_floor_mb, 8192);
        assert_eq!(big.req.cpu_ceiling_milli, Some(8000));
        assert_eq!(big.req.mem_ceiling_mb, None);

        // Env without resources ⇒ the configured defaults.
        let plain = resolve_placement(&cfg, cfg.env.get("plain"), None);
        assert_eq!(plain.req.cpu_floor_milli, 500);
        assert_eq!(plain.req.mem_floor_mb, 1024);

        // No config defaults either ⇒ the builtin 1 core / 2 GiB.
        let bare = cfg_from("");
        let b = resolve_placement(&bare, None, None);
        assert_eq!(b.req, ResourceReq::default());
    }

    #[test]
    fn partial_env_resources_fall_back_per_field() {
        let cfg = cfg_from(
            r#"
            [placement.default_resources]
            cpu = "2"
            memory = "4g"
            [env.memonly]
            [env.memonly.resources]
            memory = "512m"
            "#,
        );
        let r = resolve_placement(&cfg, cfg.env.get("memonly"), None);
        assert_eq!(r.req.cpu_floor_milli, 2000, "cpu falls back to default");
        assert_eq!(r.req.mem_floor_mb, 512);
    }

    #[test]
    fn junk_quantities_warn_and_fall_back() {
        let d = ResourcesDecl {
            cpu: "banana".into(),
            memory: "3g".into(),
            cpu_max: "also-junk".into(),
            memory_max: String::new(),
        };
        let r = d.to_req(&ResourceReq::default(), "test");
        assert_eq!(r.cpu_floor_milli, 1000, "junk cpu ⇒ fallback");
        assert_eq!(r.mem_floor_mb, 3072);
        assert_eq!(r.cpu_ceiling_milli, None, "junk ceiling ⇒ fallback (none)");
    }

    #[test]
    fn overcommit_lowered_to_pct() {
        let mut cfg = cfg_from("[placement]\novercommit = 3.0\nmem_overcommit = 1.5\n");
        let r = resolve_placement(&cfg, None, None);
        assert_eq!(r.overcommit_cpu_pct, 300);
        assert_eq!(r.overcommit_mem_pct, 150);
        cfg.placement.overcommit = 0.25;
        assert_eq!(resolve_placement(&cfg, None, None).overcommit_cpu_pct, 100);
    }

    #[test]
    fn zone_placement_floor_parses() {
        let cfg = cfg_from("[zone.clientA]\nplacement_floor = \"dedicated\"\n");
        assert_eq!(
            cfg.zone["clientA"].placement_floor,
            Some(PlacementModePref::Dedicated)
        );
    }

    #[test]
    fn fleet_budget_parses_pretty_and_minified() {
        let pretty = cfg_from(
            r#"
            [placement.fleet_budget.fly]
            warn_hourly = 3.0
            max_hourly = 5.5
            [placement.fleet_budget.digitalocean]
            max_hourly = 1
            "#,
        );
        let fly = pretty.placement.fleet_budget["fly"];
        assert!((fly.warn_hourly - 3.0).abs() < 1e-9);
        assert!((fly.max_hourly - 5.5).abs() < 1e-9);
        let d = pretty.placement.fleet_budget["digitalocean"];
        assert!(d.warn_hourly.abs() < 1e-9, "absent key ⇒ 0 (off)");
        assert!((d.max_hourly - 1.0).abs() < 1e-9);

        let minified = cfg_from(
            "[placement]\nfleet_budget = { fly = { warn_hourly = 3.0, max_hourly = 5.5 } }\n",
        );
        assert_eq!(minified.placement.fleet_budget["fly"], fly);
        assert!(cfg_from("").placement.fleet_budget.is_empty());
    }

    #[test]
    fn fleet_budget_validate_errors_and_warnings() {
        let mut pl = PlacementConfig::default();
        assert!(pl.fleet_budget_errors().is_empty());
        assert!(pl.fleet_budget_warnings().is_empty());
        pl.fleet_budget.insert(
            "fly".into(),
            FleetBudget {
                warn_hourly: 2.0,
                max_hourly: 3.0,
            },
        );
        pl.fleet_budget.insert(
            "hetzner".into(),
            FleetBudget {
                warn_hourly: 2.0,
                max_hourly: 0.0,
            },
        );
        assert!(pl.fleet_budget_errors().is_empty());
        assert!(
            pl.fleet_budget_warnings().is_empty(),
            "warn with max off is fine"
        );

        pl.fleet_budget.insert(
            "digitalocean".into(),
            FleetBudget {
                warn_hourly: 4.0,
                max_hourly: 3.0,
            },
        );
        pl.fleet_budget
            .insert("flyy".into(), FleetBudget::default());
        pl.fleet_budget
            .insert("custom".into(), FleetBudget::default());
        pl.fleet_budget.insert("FLY".into(), FleetBudget::default());
        let warnings = pl.fleet_budget_warnings();
        assert_eq!(warnings.len(), 4, "{warnings:?}");
        assert!(
            warnings.iter().any(|w| w.contains("\"FLY\"")),
            "keys match fleet rows exactly, so a non-canonical spelling warns"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("digitalocean") && w.contains("above max_hourly"))
        );
        assert!(warnings.iter().any(|w| w.contains("\"flyy\"")));
        assert!(warnings.iter().any(|w| w.contains("\"custom\"")));

        pl.fleet_budget.insert(
            "sprites".into(),
            FleetBudget {
                warn_hourly: -1.0,
                max_hourly: f64::NAN,
            },
        );
        pl.fleet_budget.insert(
            "machine0".into(),
            FleetBudget {
                warn_hourly: f64::INFINITY,
                max_hourly: 1.0,
            },
        );
        let errs = pl.fleet_budget_errors();
        assert_eq!(errs.len(), 3, "{errs:?}");
        assert!(errs.iter().any(|e| e.contains("sprites.warn_hourly")));
        assert!(errs.iter().any(|e| e.contains("sprites.max_hourly")));
        assert!(errs.iter().any(|e| e.contains("machine0.warn_hourly")));
    }

    #[test]
    fn managed_agents_budget_key_warns_because_it_has_no_sandbox_row() {
        let mut pl = PlacementConfig::default();
        pl.fleet_budget
            .insert("claude-managed".into(), FleetBudget::default());
        let warnings = pl.fleet_budget_warnings();
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("claude-managed")),
            "{warnings:?}"
        );
    }

    #[test]
    fn config_validate_reports_fleet_budget_errors_and_warnings() {
        use crate::config_validate::{ValidationSeverity, validate_diagnostics};
        let diags = validate_diagnostics(
            "[placement.fleet_budget.fly]\nwarn_hourly = 4.0\nmax_hourly = 3.0\n\
             [placement.fleet_budget.flyy]\nmax_hourly = 1.0\n\
             [placement.fleet_budget.sprites]\nmax_hourly = -1.0\n",
        );
        let has = |severity: fn(&ValidationSeverity) -> bool, needle: &str| {
            diags
                .iter()
                .any(|d| severity(&d.severity) && d.message.contains(needle))
        };
        let warning = |s: &ValidationSeverity| matches!(s, ValidationSeverity::Warning);
        let error = |s: &ValidationSeverity| matches!(s, ValidationSeverity::Error);
        assert!(has(warning, "fleet_budget.fly: warn_hourly"), "{diags:?}");
        assert!(has(warning, "\"flyy\""), "{diags:?}");
        assert!(has(error, "fleet_budget.sprites.max_hourly"), "{diags:?}");
        let clean = validate_diagnostics("[placement.fleet_budget.fly]\nmax_hourly = 3.0\n");
        assert!(
            !clean.iter().any(|d| d.message.contains("fleet_budget")),
            "{clean:?}"
        );
    }

    #[test]
    fn spend_keys_refuse_negative_and_non_finite_amounts() {
        let mut pl = PlacementConfig::default();
        assert!(pl.spend_errors().is_empty());
        pl.max_monthly_spend = 250.0;
        pl.price.insert("hetzner:cx32".into(), 0.02);
        pl.price.insert("sprites".into(), 0.0);
        assert!(pl.spend_errors().is_empty(), "{:?}", pl.spend_errors());

        // A negative or `nan` cap reads as "uncapped" at use.
        for bad in [-1.0, f64::NAN, f64::INFINITY] {
            pl.max_monthly_spend = bad;
            let errs = pl.spend_errors();
            assert_eq!(errs.len(), 1, "{bad}: {errs:?}");
            assert!(errs[0].contains("placement.max_monthly_spend"), "{errs:?}");
        }
        pl.max_monthly_spend = 0.0;

        // A negative or `nan` rate meters a paid host at $0.
        pl.price.insert("hetzner".into(), -0.5);
        pl.price.insert("fly".into(), f64::NAN);
        pl.price.insert("hetzner:cx32".into(), -0.5);
        let errs = pl.spend_errors();
        assert_eq!(errs.len(), 3, "{errs:?}");
        assert!(errs.iter().any(|e| e.contains("placement.price.hetzner:")));
        assert!(errs.iter().any(|e| e.contains("placement.price.fly:")));
        assert!(
            errs.iter()
                .any(|e| e.contains("placement.price.\"hetzner:cx32\":")),
            "{errs:?}"
        );
    }

    #[test]
    fn config_validate_reports_spend_errors() {
        use crate::config_validate::{ValidationSeverity, validate_diagnostics};
        let diags = validate_diagnostics(
            "[placement]\nmax_monthly_spend = -5.0\n[placement.price]\nhetzner = nan\n\"hetzner:cx32\" = -0.5\n",
        );
        let located = |path: &str, location: &str| {
            diags.iter().any(|d| {
                matches!(d.severity, ValidationSeverity::Error)
                    && d.message.contains(path)
                    && d.message.contains(location)
            })
        };
        assert!(
            located("placement.max_monthly_spend: must", "(line 2"),
            "{diags:?}"
        );
        assert!(
            located("placement.price.hetzner: must", "(line 4"),
            "{diags:?}"
        );
        assert!(
            located("placement.price.\"hetzner:cx32\": must", "(line 5"),
            "{diags:?}"
        );
        let clean = validate_diagnostics(
            "[placement]\nmax_monthly_spend = 50\n[placement.price]\nhetzner = 0.02\n",
        );
        assert!(
            !clean.iter().any(|d| d.message.contains("placement.")),
            "{clean:?}"
        );
    }

    #[test]
    fn autoscale_lanes_that_can_never_create_a_host_warn() {
        let lane =
            |provider: &str, size: &str, region: &str, cpu: &str, memory: &str| ManagedTemplate {
                provider: provider.into(),
                size: size.into(),
                region: region.into(),
                cpu: cpu.into(),
                memory: memory.into(),
                max: 1,
            };
        let mut pl = PlacementConfig::default();
        assert!(pl.autoscale_warnings().is_empty());
        pl.autoscale.managed = vec![
            lane("hetzner", "cx32", "fsn1", "4", "8g"),
            lane("hetzner", "cx42", "fsn1", "8", "16g"),
        ];
        assert!(
            pl.autoscale_warnings().is_empty(),
            "{:?}",
            pl.autoscale_warnings()
        );

        pl.autoscale.managed = vec![
            // Not a sizable VPS kind: the create is refused every time.
            lane("fly", "cx32", "", "4", "8g"),
            // Whitespace is not a valid slug, so admission refuses the create.
            lane("hetzner", " ", "", "4", "8g"),
            // No spec: the lane never fits a request.
            lane("hetzner", "cx22", "", "lots", "8g"),
            lane("hetzner", "cx23", "", "2", ""),
        ];
        let warnings = pl.autoscale_warnings();
        assert_eq!(warnings.len(), 4, "{warnings:?}");
        assert!(warnings[0].contains("managed[0].provider") && warnings[0].contains("\"fly\""));
        assert!(
            warnings[1].contains("managed[1].size") && warnings[1].contains("never create a host"),
            "{warnings:?}"
        );
        assert!(warnings[2].contains("managed[2]") && warnings[2].contains("cpu + memory"));
        assert!(warnings[3].contains("managed[3]") && warnings[3].contains("cpu + memory"));

        // An omitted size and the `auto` sentinel resolve to the provider's
        // default plan: warn about the implicit plan, not an inert lane.
        pl.autoscale.managed = vec![
            lane("hetzner", "", "", "2", "4g"),
            lane("hetzner", "auto", "", "2", "4g"),
        ];
        let warnings = pl.autoscale_warnings();
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings[0].contains("managed[0].size")
                && warnings[0].contains("default")
                && !warnings[0].contains("never create a host"),
            "{warnings:?}"
        );
        assert!(
            warnings[1].contains("managed[1].size")
                && warnings[1].contains("hetzner:auto")
                && !warnings[1].contains("never create a host"),
            "{warnings:?}"
        );

        // Two regions of one plan are ONE lane: the key carries no region, so
        // they share a host count and a create-failure cooldown.
        pl.autoscale.managed = vec![
            lane("hetzner", "cx32", "fsn1", "4", "8g"),
            lane("hetzner", "cx32", "nbg1", "4", "8g"),
        ];
        let warnings = pl.autoscale_warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("managed[1]")
                && warnings[0].contains("managed[0]")
                && warnings[0].contains("tpl:hetzner/cx32"),
            "{warnings:?}"
        );

        use crate::config_validate::{ValidationSeverity, validate_diagnostics};
        let diags = validate_diagnostics(
            "[[placement.autoscale.managed]]\nprovider = \"hetzner\"\nsize = \"cx32\"\n",
        );
        assert!(
            diags.iter().any(|d| {
                matches!(d.severity, ValidationSeverity::Warning)
                    && d.message.contains("placement.autoscale.managed[0]")
            }),
            "{diags:?}"
        );
    }

    #[test]
    fn explicit_preference_equal_to_the_builtin_default_beats_the_preset() {
        // Spec: "an explicitly-set key always wins". Writing the built-in
        // default value explicitly is still an explicit choice — the preset
        // must not overwrite it just because it equals the default.
        let cfg = cfg_from(
            r#"
            [placement]
            preset = "isolated"
            mode = "auto"
            pack_strategy = "bin-pack"
            on_exhaustion = "queue"
            "#,
        );
        let r = resolve_placement(&cfg, None, None);
        assert_eq!(r.mode, PlacementModePref::Auto);
        assert_eq!(r.pack_strategy, PackStrategy::BinPack);
        assert_eq!(r.on_exhaustion, OnExhaustion::Queue);

        // An invalid explicit spelling is ignored by tolerant loading, so it
        // cannot mask the corresponding value supplied by a preset.
        let cfg = cfg_from(
            "[placement]\npreset = \"isolated\"\nmode = \"dedciated\"\n\
             pack_strategy = \"binpak\"\non_exhaustion = \"queu\"\n",
        );
        let r = resolve_placement(&cfg, None, None);
        assert_eq!(r.mode, PlacementModePref::Dedicated);
        assert_eq!(r.pack_strategy, PackStrategy::Spread);
        assert_eq!(r.on_exhaustion, OnExhaustion::Error);

        let diagnostics = crate::config_validate::validate_diagnostics(
            "[placement]\npreset = \"isolated\"\nmode = \"dedciated\"\n",
        );
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic
                    .message
                    .contains("unknown placement mode \"dedciated\"")
            }),
            "{diagnostics:?}"
        );

        // Unset keys still come from the preset.
        let cfg = cfg_from("[placement]\npreset = \"isolated\"\npack_strategy = \"bin-pack\"\n");
        let r = resolve_placement(&cfg, None, None);
        assert_eq!(r.mode, PlacementModePref::Dedicated);
        assert_eq!(r.pack_strategy, PackStrategy::BinPack);
        assert_eq!(r.on_exhaustion, OnExhaustion::Error);

        // The spec scenario: cost_optimized + explicit spread.
        let cfg =
            cfg_from("[placement]\npreset = \"cost_optimized\"\npack_strategy = \"spread\"\n");
        let r = resolve_placement(&cfg, None, None);
        assert_eq!(r.pack_strategy, PackStrategy::Spread);
        assert_eq!(r.mode, PlacementModePref::Packed);
        assert_eq!(r.on_exhaustion, OnExhaustion::Queue);
    }

    #[test]
    fn resources_decl_is_empty() {
        assert!(ResourcesDecl::default().is_empty());
        assert!(
            !ResourcesDecl {
                cpu: "1".into(),
                ..Default::default()
            }
            .is_empty()
        );
    }
}
