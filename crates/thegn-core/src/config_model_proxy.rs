//! The `[model_proxy]` config family — the resurrected model proxy's opt-in,
//! TOML-native provider registry and route/tier table.
//!
//! Kept in a sibling module (rather than the god-file `config.rs`), which
//! re-exports everything here. **Nothing runs unless `enabled = true`.** A stale
//! pre-alpha `[llm_proxy]` section is *not* this section — it keeps its
//! tolerated-and-warned behavior and never enables the resurrected proxy.
//!
//! This is the config surface: providers/routes/aliases/budget as schema'd,
//! validated, layered thegn config. The daemon (`thegn-proxy`) resolves this
//! into its runtime routing model; `api_key` SecretRefs travel by reference and
//! are resolved inside the proxy process, never here.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::config::{config_enum, config_warn};
use crate::seam::Kind;
use crate::secretref::{BareAs, SecretRef};

config_enum! {
    /// Which wire protocol a `[[model_proxy.providers]]` entry speaks. `anthropic`
    /// (`/v1/messages`), `openai` (`/v1/chat/completions`, covering
    /// openai-compatible local runtimes like Ollama/vLLM), and `azure-openai`
    /// (deployment-scoped Chat Completions) are implemented; the rest are reserved.
    pub enum ModelProviderKind : "model provider" {
        Anthropic = "anthropic",
        Openai    = "openai" | "openai-compat" | "oai",
        AzureOpenai = "azure-openai" | "azure_openai",
        // Reserved until a native adapter lands (openai-compat gateways can
        // often be reached today via kind = "openai" against their base URL).
        Gemini    = "gemini" | "google" reserved,
        Bedrock   = "bedrock" reserved,
        Vertex    = "vertex" reserved,
    } default = Openai;
}

config_enum! {
    /// How a route's backend lanes are ordered per request. `cost_aware` is the
    /// successor of the pre-alpha `speculative` (accepted as an alias).
    pub enum RoutingStrategy : "routing strategy" {
        Sequential   = "sequential",
        LoadBalanced = "load_balanced" | "loadbalanced" | "load-balanced",
        CostAware    = "cost_aware" | "cost-aware" | "speculative",
    } default = Sequential;
}

config_enum! {
    /// What a per-scope budget does when its ceiling is crossed.
    pub enum BudgetBreach : "budget on_breach" {
        Warn      = "warn",
        Refuse    = "refuse",
        Downgrade = "downgrade",
    } default = Warn;
}

/// A `[[model_proxy.providers]]` entry — one upstream, declared once. Both config
/// validation and runtime client construction derive from this single registry.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ProviderEntry {
    /// Stable provider id referenced by `[[model_proxy.routes]].backends`.
    pub name: String,
    /// Wire protocol (implemented or reserved).
    #[serde(deserialize_with = "de_provider_kind")]
    #[schemars(with = "ModelProviderKind")]
    pub kind: ModelProviderKind,
    /// Upstream base URL, e.g. `https://api.anthropic.com` or an Ollama endpoint.
    pub base_url: String,
    /// Azure OpenAI REST API version. Required for `kind = "azure-openai"`.
    pub api_version: String,
    /// API key as a SecretRef (`env:VAR` / `file:PATH`). A raw literal is
    /// rejected by `thegn config validate` and refuses proxy start.
    pub api_key: String,
    /// Optional multi-key lanes (each its own SecretRef), spread into rate- and
    /// health-isolated lanes sharing one rotation pool.
    pub api_keys: Vec<String>,
    /// Lane rotation strategy: `roundrobin` | `failover` | `random` | `weighted`.
    pub key_strategy: String,
    /// Per-lane weights aligned to the resolved key order (weighted strategy).
    /// An empty list with `weighted` selects uniform all-ones weights.
    pub key_weights: Vec<u32>,
    /// Requests per minute for this provider's shared-quota identity.
    pub rpm: f64,
    /// Token-bucket burst.
    pub burst: f64,
    /// In-flight concurrency cap per identity (0 = unlimited).
    pub inflight_cap: u32,
    /// Known context window in tokens (0 = unknown, never skipped).
    pub context_limit: usize,
    /// Price per 1M input tokens (USD). Required for hard cost caps on routed
    /// non-subscription lanes; without rates or `subscription = true`, cost is
    /// unknown and the lane sorts last under `cost_aware`.
    pub input_usd_per_mtok: f64,
    /// Price per 1M output tokens (USD).
    pub output_usd_per_mtok: f64,
    /// Flat-rate subscription/OAuth lane — accounts every request at $0 marginal.
    /// Without this or a usable price, cost is unknown and `cost_aware` sorts last.
    pub subscription: bool,
    /// Per-provider default request-body params merged for keys the caller left
    /// unset (caller values always win).
    pub defaults: BTreeMap<String, serde_json::Value>,
}

/// Deserialize a provider `kind`, keeping a reserved kind as itself so the
/// proxy can exclude it from routing. The generic `config_enum!` deserializer
/// maps a reserved value to the default (`openai`), which would route a
/// `kind = "gemini"` entry over the OpenAI wire protocol. Only an unknown value
/// still falls back to the default; both cases warn.
fn de_provider_kind<'de, D>(deserializer: D) -> Result<ModelProviderKind, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    Ok(match ModelProviderKind::from_str_validated(&raw) {
        Ok(kind) => kind,
        Err(error) => {
            config_warn(&error);
            ModelProviderKind::from_str_any(&raw).unwrap_or_default()
        }
    })
}

impl Default for ProviderEntry {
    fn default() -> Self {
        ProviderEntry {
            name: String::new(),
            kind: ModelProviderKind::Openai,
            base_url: String::new(),
            api_version: String::new(),
            api_key: String::new(),
            api_keys: Vec::new(),
            key_strategy: String::new(),
            key_weights: Vec::new(),
            rpm: 60.0,
            burst: 5.0,
            inflight_cap: 0,
            context_limit: 0,
            input_usd_per_mtok: 0.0,
            output_usd_per_mtok: 0.0,
            subscription: false,
            defaults: BTreeMap::new(),
        }
    }
}

impl ProviderEntry {
    /// Whether this provider is priced per-token (has a rate and isn't flat-rate).
    pub fn is_cost_bearing(&self) -> bool {
        !self.subscription && (self.input_usd_per_mtok > 0.0 || self.output_usd_per_mtok > 0.0)
    }

    /// The SecretRefs this provider declares (single `api_key` plus any
    /// `api_keys`), in order, skipping empty entries.
    pub fn secret_refs(&self) -> Vec<SecretRef> {
        let mut out = Vec::new();
        for raw in std::iter::once(&self.api_key).chain(self.api_keys.iter()) {
            if raw.trim().is_empty() {
                continue;
            }
            out.push(SecretRef::parse(raw, BareAs::Literal));
        }
        out
    }
}

/// One (provider, model) lane inside a route.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct RouteBackend {
    /// Provider name (must match a `[[model_proxy.providers]]` entry).
    pub provider: String,
    /// Upstream model id to send.
    pub model: String,
}

/// A `[[model_proxy.routes]]` entry — a named tier: an ordered priority list of
/// backends. The client selects it by `model-proxy/<name>` or an alias.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct RouteEntry {
    /// Tier name; client model id `model-proxy/<name>`.
    pub name: String,
    /// Prioritized backend lanes.
    pub backends: Vec<RouteBackend>,
    /// Per-route strategy override; unset ⇒ the global `routing`.
    pub strategy: Option<RoutingStrategy>,
    /// Borrow other routes' lanes as a final tier when this route is exhausted.
    pub last_resort: bool,
    /// Upper bound of estimated prompt tokens the `auto` classifier will send to
    /// this tier (`None` = unbounded catch-all).
    pub auto_max_tokens: Option<usize>,
}

/// A single scope's budget ceiling.
#[derive(Debug, Clone, PartialEq, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct BudgetLimit {
    /// Token ceiling for the rolling window (None = no token cap).
    pub tokens: Option<i64>,
    /// USD ceiling for the rolling window (None = no cost cap).
    pub cost_usd: Option<f64>,
}

/// `[model_proxy.budget]` — per-scope spend ceilings over a rolling window.
/// Absent/disabled ⇒ accounting only (spend is still recorded, never enforced).
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct BudgetConfig {
    /// Turn enforcement on. When false, budgets are accounting-only.
    pub enabled: bool,
    /// What a breach does: warn (default, never blocks) | refuse | downgrade.
    pub on_breach: BudgetBreach,
    /// Rolling-window length in seconds (0 = cumulative, never rolls over).
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub window_secs: u64,
    /// Per-scope ceilings, keyed by scope (`global`, `agent:<n>`,
    /// `worktree:<path>`, `workspace:<repo>`, `zone:<n>`).
    pub scopes: BTreeMap<String, BudgetLimit>,
}

impl Default for BudgetConfig {
    fn default() -> Self {
        BudgetConfig {
            enabled: false,
            on_breach: BudgetBreach::Warn,
            window_secs: 0,
            scopes: BTreeMap::new(),
        }
    }
}

impl BudgetConfig {
    /// The rolling-window length in millis (0 = cumulative).
    pub fn window_len_ms(&self) -> i64 {
        crate::time_policy::duration_millis(self.window_secs)
    }
}

/// The `[model_proxy]` section.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ModelProxyConfig {
    /// Opt-in switch. Nothing runs, spawns, writes, or renders when false.
    pub enabled: bool,
    /// Listen address. Loopback default; a non-loopback bind is refused unless
    /// `allow_non_loopback` is set.
    pub listen: String,
    /// Permit a non-loopback `listen`. Off by default: the proxy meters real spend
    /// and its auxiliary routes trust only the host token, so exposing it must be
    /// deliberate.
    pub allow_non_loopback: bool,
    /// Global lane-ordering strategy (per-route `strategy` overrides it).
    pub routing: RoutingStrategy,
    /// Factor `[usage]` account headroom into lane ordering.
    pub usage_aware: bool,
    /// Enable the cross-route last-resort tier globally.
    pub last_resort: bool,
    /// Streaming first-byte (peek/commit) budget, seconds.
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub first_byte_timeout_secs: u64,
    /// Committed-stream idle watchdog, seconds.
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub idle_timeout_secs: u64,
    /// Streaming keep-alive cadence, seconds.
    #[schemars(range(max = "crate::time_policy::MAX_CADENCE_SECS"))]
    pub heartbeat_secs: u64,
    /// The provider registry.
    pub providers: Vec<ProviderEntry>,
    /// The route/tier table.
    pub routes: Vec<RouteEntry>,
    /// Extra client model ids → route names (e.g. `"gpt-5" = "standard"`). The
    /// reserved value `"@auto"` selects the deterministic tier classifier.
    pub aliases: BTreeMap<String, String>,
    /// Optional per-scope budgets.
    pub budget: BudgetConfig,
}

impl Default for ModelProxyConfig {
    fn default() -> Self {
        ModelProxyConfig {
            enabled: false,
            listen: "127.0.0.1:8383".to_string(),
            allow_non_loopback: false,
            routing: RoutingStrategy::Sequential,
            usage_aware: false,
            last_resort: false,
            first_byte_timeout_secs: 45,
            idle_timeout_secs: 120,
            heartbeat_secs: 10,
            providers: Vec::new(),
            routes: Vec::new(),
            aliases: BTreeMap::new(),
            budget: BudgetConfig::default(),
        }
    }
}

/// The reserved alias value that selects the deterministic `auto` tier classifier.
pub const AUTO_ALIAS: &str = "@auto";

/// Maximum per-million-token price accepted for a model-proxy provider.
pub const MAX_PRICE_USD_PER_MTOK: f64 = 1_000_000.0;
/// Maximum USD ceiling accepted for a model-proxy budget scope.
pub const MAX_BUDGET_USD: f64 = 1_000_000_000.0;
/// Maximum individual key weight accepted for weighted key rotation.
pub const MAX_KEY_WEIGHT: u32 = 1_000_000;

/// Whether `base_url` uses the https scheme, ignoring surrounding whitespace
/// and scheme case (`HTTPS://` is as valid as `https://`).
fn base_url_is_https(base_url: &str) -> bool {
    base_url
        .trim()
        .get(..8)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
}

/// Whether `base_url` is an HTTP URL whose parsed host is loopback.
fn base_url_is_loopback_http(base_url: &str) -> bool {
    let Ok(url) = url::Url::parse(base_url.trim()) else {
        return false;
    };
    if url.scheme() != "http" {
        return false;
    }
    // The typed host, not `host_str`: that keeps an IPv6 literal's brackets.
    match url.host() {
        Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    }
}

/// Whether the proxy daemon can resolve this ref: it reads only `env:` and
/// `file:` refs (with a non-empty operand); it has no keyring access.
fn daemon_resolvable(secret: &SecretRef) -> bool {
    matches!(secret, SecretRef::Env { .. } | SecretRef::File { .. }) && secret.is_configured()
}

impl ModelProxyConfig {
    /// Whether `listen` binds a loopback address. An unspecified address
    /// (`0.0.0.0`, `[::]`) is not loopback.
    pub fn listen_is_loopback(&self) -> bool {
        match self.listen.parse::<std::net::SocketAddr>() {
            Ok(addr) => addr.ip().is_loopback(),
            // Unparseable is caught by `validate`; treat as non-loopback here so
            // the advisory still fires.
            Err(_) => false,
        }
    }

    /// Why `listen` must not be bound: it is unparseable, or it is not loopback
    /// and `allow_non_loopback` is unset. Ignores `enabled`, so the host and
    /// the daemon can enforce it wherever a listener is started or accepted.
    pub fn listen_error(&self) -> Option<String> {
        match self.listen.parse::<std::net::SocketAddr>() {
            Err(_) => Some(format!(
                "[model_proxy] listen = {:?} is not a valid host:port",
                self.listen
            )),
            Ok(addr) if !self.allow_non_loopback && !addr.ip().is_loopback() => Some(format!(
                "[model_proxy] listen = {:?} is not loopback; set allow_non_loopback = true \
                 to expose the metered proxy deliberately",
                self.listen
            )),
            Ok(_) => None,
        }
    }

    /// Hard validation errors (each fails `thegn config validate`).
    pub fn validate(&self) -> Vec<String> {
        let mut errs = Vec::new();
        if !self.enabled {
            // A disabled section is never validated further — it changes nothing.
            return errs;
        }
        if self.first_byte_timeout_secs == 0
            || self.first_byte_timeout_secs > crate::time_policy::MAX_DURATION_SECS
        {
            errs.push(format!(
                "[model_proxy] first_byte_timeout_secs = {} must be between 1 and {} seconds",
                self.first_byte_timeout_secs,
                crate::time_policy::MAX_DURATION_SECS
            ));
        }
        if self.idle_timeout_secs == 0
            || self.idle_timeout_secs > crate::time_policy::MAX_DURATION_SECS
        {
            errs.push(format!(
                "[model_proxy] idle_timeout_secs = {} must be between 1 and {} seconds",
                self.idle_timeout_secs,
                crate::time_policy::MAX_DURATION_SECS
            ));
        }
        if self.heartbeat_secs == 0
            || self.heartbeat_secs > crate::time_policy::MAX_CADENCE_SECS
            || self.heartbeat_secs > self.idle_timeout_secs
        {
            errs.push(format!(
                "[model_proxy] heartbeat_secs = {} must be between 1 and {} seconds and no greater than idle_timeout_secs",
                self.heartbeat_secs,
                crate::time_policy::MAX_CADENCE_SECS
            ));
        }
        for p in &self.providers {
            if p.name.contains('#') {
                errs.push(format!(
                    "[[model_proxy.providers]] name = {:?}: provider names must not contain '#' \
                     (it delimits keyed-lane identities and would break cost attribution)",
                    p.name
                ));
            }
            let has_key_reference = std::iter::once(&p.api_key)
                .chain(p.api_keys.iter())
                .any(|key| SecretRef::parse(key.trim(), BareAs::Literal).is_configured());
            if matches!(
                p.kind,
                ModelProviderKind::Openai | ModelProviderKind::Anthropic
            ) && has_key_reference
                && !base_url_is_https(&p.base_url)
                && !base_url_is_loopback_http(&p.base_url)
            {
                errs.push(format!(
                    "[[model_proxy.providers]] name = {:?}: keyed {} base_url must use https unless it is loopback HTTP",
                    p.name,
                    p.kind.as_str()
                ));
            }
            if p.kind == ModelProviderKind::AzureOpenai {
                if p.api_version.trim().is_empty() {
                    errs.push(format!(
                        "[[model_proxy.providers]] name = {:?}: api_version is required for azure-openai",
                        p.name
                    ));
                }
                if !base_url_is_https(&p.base_url) {
                    errs.push(format!(
                        "[[model_proxy.providers]] name = {:?}: azure-openai base_url must use https",
                        p.name
                    ));
                }
                if !std::iter::once(&p.api_key)
                    .chain(p.api_keys.iter())
                    .any(|key| daemon_resolvable(&SecretRef::parse(key.trim(), BareAs::Literal)))
                {
                    errs.push(format!(
                        "[[model_proxy.providers]] name = {:?}: azure-openai requires an API key SecretRef",
                        p.name
                    ));
                }
            }
            if !p.rpm.is_finite()
                || !(crate::proxy::ratelimit::MIN_RPM..=crate::proxy::ratelimit::MAX_RATE)
                    .contains(&p.rpm)
            {
                errs.push(format!(
                    "[[model_proxy.providers]] name = {:?}: rpm must be finite and between {} and {}",
                    p.name,
                    crate::proxy::ratelimit::MIN_RPM,
                    crate::proxy::ratelimit::MAX_RATE
                ));
            }
            if !p.burst.is_finite() || !(1.0..=crate::proxy::ratelimit::MAX_RATE).contains(&p.burst)
            {
                errs.push(format!(
                    "[[model_proxy.providers]] name = {:?}: burst must be finite and between 1 and {}",
                    p.name,
                    crate::proxy::ratelimit::MAX_RATE
                ));
            }
            for (field, price) in [
                ("input_usd_per_mtok", p.input_usd_per_mtok),
                ("output_usd_per_mtok", p.output_usd_per_mtok),
            ] {
                if !price.is_finite() || !(0.0..=MAX_PRICE_USD_PER_MTOK).contains(&price) {
                    errs.push(format!(
                        "[[model_proxy.providers]] name = {:?}: {field} must be finite and between 0 and {}",
                        p.name, MAX_PRICE_USD_PER_MTOK
                    ));
                }
            }
            if !p.key_weights.is_empty() {
                if crate::proxy::creds::KeyStrategy::parse(&p.key_strategy)
                    != crate::proxy::creds::KeyStrategy::Weighted
                {
                    errs.push(format!(
                        "[[model_proxy.providers]] name = {:?}: key_weights requires key_strategy = \"weighted\"",
                        p.name
                    ));
                }
                if p.key_weights.len() != p.secret_refs().len() {
                    errs.push(format!(
                        "[[model_proxy.providers]] name = {:?}: key_weights length must match the number of declared secret keys",
                        p.name
                    ));
                }
                if p.key_weights
                    .iter()
                    .any(|weight| !(1..=MAX_KEY_WEIGHT).contains(weight))
                {
                    errs.push(format!(
                        "[[model_proxy.providers]] name = {:?}: every key_weights value must be between 1 and {}",
                        p.name, MAX_KEY_WEIGHT
                    ));
                }
            }
        }
        errs.extend(self.listen_error());
        // SecretRef-only keys: a raw literal is refused, naming the provider.
        for p in &self.providers {
            for raw in std::iter::once(&p.api_key).chain(p.api_keys.iter()) {
                let raw = raw.trim();
                if raw.is_empty() {
                    continue;
                }
                let parsed = SecretRef::parse(raw, BareAs::Literal);
                if parsed.is_literal() {
                    errs.push(format!(
                        "[[model_proxy.providers]] name = {:?}: api_key must be a secret \
                         reference (env:VAR or file:PATH), not a raw literal",
                        p.name
                    ));
                } else if !parsed.is_configured() {
                    errs.push(format!(
                        "[[model_proxy.providers]] name = {:?}: api_key secret reference {raw:?} \
                         names no variable or file path (use env:VAR or file:PATH)",
                        p.name
                    ));
                } else if !daemon_resolvable(&parsed) {
                    // The proxy daemon resolves only env:/file: refs; a keyring
                    // ref would resolve to no key and run the provider keyless.
                    errs.push(format!(
                        "[[model_proxy.providers]] name = {:?}: api_key secret reference {raw:?} \
                         cannot be resolved by the proxy daemon (use env:VAR or file:PATH)",
                        p.name
                    ));
                }
            }
        }
        // Provider lookup keeps the last declaration, while route lookup uses
        // the first match; duplicate names would make lookup order-dependent.
        let mut known: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for p in &self.providers {
            if !known.insert(p.name.as_str()) {
                errs.push(format!(
                    "[[model_proxy.providers]] name = {:?} is declared more than once",
                    p.name
                ));
            }
        }
        let mut seen_routes: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for r in &self.routes {
            if !seen_routes.insert(r.name.as_str()) {
                errs.push(format!(
                    "[[model_proxy.routes]] name = {:?} is declared more than once",
                    r.name
                ));
            }
        }
        // Every route backend must reference a declared provider.
        for r in &self.routes {
            if r.auto_max_tokens == Some(0) {
                errs.push(format!(
                    "[[model_proxy.routes]] name = {:?}: auto_max_tokens must be at least 1 when set",
                    r.name
                ));
            }
            for b in &r.backends {
                if !known.contains(b.provider.as_str()) {
                    errs.push(format!(
                        "[[model_proxy.routes]] name = {:?}: backend references unknown \
                         provider {:?}",
                        r.name, b.provider
                    ));
                }
            }
        }
        for (scope, limit) in &self.budget.scopes {
            let section = format!("[model_proxy.budget.scopes.{scope:?}]");
            if limit.tokens.is_some_and(|tokens| tokens < 1) {
                errs.push(format!("{section}: tokens must be at least 1 when set"));
            }
            if limit
                .cost_usd
                .is_some_and(|cost| !cost.is_finite() || cost <= 0.0 || cost > MAX_BUDGET_USD)
            {
                errs.push(format!(
                    "{section}: cost_usd must be finite and in (0, {}] when set",
                    MAX_BUDGET_USD
                ));
            }
        }
        let hard_cost_cap = self.budget.enabled
            && matches!(
                self.budget.on_breach,
                BudgetBreach::Refuse | BudgetBreach::Downgrade
            )
            && self
                .budget
                .scopes
                .values()
                .any(|limit| limit.cost_usd.is_some());
        if hard_cost_cap {
            let mut reported = std::collections::HashSet::new();
            for route in &self.routes {
                for backend in &route.backends {
                    let Some(provider) = self
                        .providers
                        .iter()
                        .rev()
                        .find(|provider| provider.name == backend.provider)
                    else {
                        // The route validation above already reports unknown providers.
                        continue;
                    };
                    if !provider.kind.is_reserved()
                        && !provider.subscription
                        && provider.input_usd_per_mtok <= 0.0
                        && reported.insert((route.name.as_str(), provider.name.as_str()))
                    {
                        errs.push(format!(
                            "[model_proxy.budget] on_breach = {:?} with a cost_usd cap needs priced lanes: \
                             route {:?} backend provider {:?} has no input_usd_per_mtok \
                             (set its rates or mark it subscription = true)",
                            self.budget.on_breach.as_str(),
                            route.name,
                            provider.name
                        ));
                    }
                }
            }
        }
        // Aliases must target a real route (or the reserved @auto).
        let route_names: std::collections::HashSet<&str> =
            self.routes.iter().map(|r| r.name.as_str()).collect();
        for (alias, target) in &self.aliases {
            if target != AUTO_ALIAS && !route_names.contains(target.as_str()) {
                errs.push(format!(
                    "[model_proxy.aliases] {alias:?} → {target:?} names no route (or @auto)"
                ));
            }
        }
        errs
    }

    /// Soft advisories (surfaced by `thegn doctor` and at startup, never fatal).
    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        // A refused or unparseable listen is an error, not an exposure advisory.
        if self.enabled && !self.listen_is_loopback() && self.listen_error().is_none() {
            out.push(format!(
                "[model_proxy] listen = {:?} is not loopback (allow_non_loopback = true) — the \
                 endpoint meters real spend; inference needs attribution keys and /metrics, \
                 /resolved, /stats need the host token",
                self.listen
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::ModelProxyStore;

    fn provider(name: &str, key: &str) -> ProviderEntry {
        ProviderEntry {
            name: name.into(),
            base_url: "https://api.example.com".into(),
            api_key: key.into(),
            ..Default::default()
        }
    }

    #[test]
    fn huge_budget_windows_remain_enabled_and_preserve_accumulated_spend() {
        let db = crate::db::Db::open_memory().unwrap();
        for seconds in [i64::MAX as u64 - 1, i64::MAX as u64 + 1, u64::MAX] {
            let cfg = BudgetConfig {
                window_secs: seconds,
                ..Default::default()
            };
            let window = cfg.window_len_ms();
            assert_eq!(window, i64::MAX);
            let scope = format!("fixture:{seconds}");
            db.add_model_proxy_spend(&scope, 10, 1.0, 1000, window)
                .unwrap();
            let row = db
                .add_model_proxy_spend(&scope, 5, 0.5, 2000, window)
                .unwrap();
            assert_eq!(row.spent_tokens, 15);
            assert_eq!(row.window_start_ms, 1000);
            assert!(!crate::budget_alert::window_lapsed(window, 1000, 2000));
        }
        assert_eq!(BudgetConfig::default().window_len_ms(), 0);
    }

    #[test]
    fn kinds_and_strategies_parse() {
        assert_eq!(
            ModelProviderKind::from_str_validated("anthropic"),
            Ok(ModelProviderKind::Anthropic)
        );
        assert_eq!(
            ModelProviderKind::from_str_validated("oai"),
            Ok(ModelProviderKind::Openai)
        );
        assert_eq!(
            ModelProviderKind::from_str_validated("azure-openai"),
            Ok(ModelProviderKind::AzureOpenai)
        );
        assert!(ModelProviderKind::from_str_validated("gemini").is_err()); // reserved
        use crate::seam::Kind;
        assert!(ModelProviderKind::Gemini.is_reserved());
        assert!(!ModelProviderKind::Anthropic.is_reserved());

        assert_eq!(
            RoutingStrategy::from_str_validated("speculative"),
            Ok(RoutingStrategy::CostAware)
        );
        assert_eq!(RoutingStrategy::default(), RoutingStrategy::Sequential);
        assert_eq!(BudgetBreach::default(), BudgetBreach::Warn);
    }

    #[test]
    fn defaults_are_disabled_loopback() {
        let c = ModelProxyConfig::default();
        assert!(!c.enabled);
        assert_eq!(c.listen, "127.0.0.1:8383");
        assert!(c.listen_is_loopback());
        assert!(c.validate().is_empty());
        assert!(c.warnings().is_empty());
    }

    #[test]
    fn azure_openai_requires_tls_version_and_secret_reference() {
        let mut c = ModelProxyConfig {
            enabled: true,
            ..Default::default()
        };
        c.providers.push(ProviderEntry {
            name: "azure".into(),
            kind: ModelProviderKind::AzureOpenai,
            base_url: "http://resource.openai.azure.com".into(),
            ..Default::default()
        });
        let errors = c.validate().join(" ");
        assert!(errors.contains("api_version is required"));
        assert!(errors.contains("base_url must use https"));
        assert!(errors.contains("requires an API key SecretRef"));
    }

    #[test]
    fn parses_full_section_from_toml() {
        let toml = r#"
            enabled = true
            listen = "127.0.0.1:9000"
            routing = "cost_aware"
            usage_aware = true

            [[providers]]
            name = "anthropic"
            kind = "anthropic"
            base_url = "https://api.anthropic.com"
            api_key = "env:ANTHROPIC_API_KEY"
            input_usd_per_mtok = 3.0
            output_usd_per_mtok = 15.0

            [[providers]]
            name = "ollama"
            kind = "openai"
            base_url = "http://127.0.0.1:11434/v1"
            subscription = true

            [[routes]]
            name = "standard"
            auto_max_tokens = 64000
            backends = [
              { provider = "anthropic", model = "claude-sonnet-4-5" },
              { provider = "ollama", model = "qwen3:32b" },
            ]

            [aliases]
            "gpt-5" = "standard"
            "auto" = "@auto"

            [budget]
            enabled = true
            on_breach = "refuse"
            window_secs = 86400
            [budget.scopes."agent:reviewer"]
            cost_usd = 5.0
        "#;
        let c: ModelProxyConfig = toml::from_str(toml).unwrap();
        assert!(c.enabled);
        assert_eq!(c.routing, RoutingStrategy::CostAware);
        assert!(c.usage_aware);
        assert_eq!(c.providers.len(), 2);
        assert_eq!(c.providers[0].kind, ModelProviderKind::Anthropic);
        assert!(c.providers[0].is_cost_bearing());
        assert!(!c.providers[1].is_cost_bearing()); // subscription
        assert_eq!(c.routes[0].backends.len(), 2);
        assert_eq!(c.routes[0].auto_max_tokens, Some(64000));
        assert_eq!(c.aliases.get("gpt-5").map(String::as_str), Some("standard"));
        assert_eq!(c.aliases.get("auto").map(String::as_str), Some(AUTO_ALIAS));
        assert!(c.budget.enabled);
        assert_eq!(c.budget.on_breach, BudgetBreach::Refuse);
        assert_eq!(c.budget.window_len_ms(), 86_400_000);
        assert_eq!(c.validate(), Vec::<String>::new());
    }

    #[test]
    fn provider_names_must_not_contain_hash() {
        let validate = |name: &str| {
            let mut c = ModelProxyConfig {
                enabled: true,
                ..Default::default()
            };
            c.providers.push(provider(name, "env:K"));
            c.validate()
        };
        assert!(validate("gw").is_empty());
        for name in ["gw#1", "gw#abc"] {
            let errs = validate(name);
            assert!(
                errs.iter().any(|e| e.contains(name) && e.contains("'#'")),
                "{name}: {errs:?}"
            );
        }
    }

    #[test]
    fn raw_literal_key_is_rejected() {
        let mut c = ModelProxyConfig {
            enabled: true,
            ..Default::default()
        };
        c.providers.push(provider("anthropic", "sk-live-abc123"));
        let errs = c.validate();
        assert!(
            errs.iter()
                .any(|e| e.contains("anthropic") && e.contains("secret reference")),
            "{errs:?}"
        );
    }

    #[test]
    fn empty_operand_secret_ref_is_rejected() {
        for raw in ["env:", "file:", "keyring:", "env:  "] {
            let mut c = ModelProxyConfig {
                enabled: true,
                ..Default::default()
            };
            c.providers.push(provider("anthropic", raw));
            let errs = c.validate();
            assert!(
                errs.iter()
                    .any(|e| e.contains("anthropic") && e.contains("names no variable")),
                "{raw:?}: {errs:?}"
            );

            let mut c = ModelProxyConfig {
                enabled: true,
                ..Default::default()
            };
            let mut entry = provider("anthropic", "");
            entry.api_keys = vec![raw.into()];
            c.providers.push(entry);
            let errs = c.validate();
            assert!(
                errs.iter()
                    .any(|e| e.contains("anthropic") && e.contains("names no variable")),
                "api_keys {raw:?}: {errs:?}"
            );
        }
    }

    #[test]
    fn keyring_key_refs_are_rejected_because_the_daemon_cannot_resolve_them() {
        // Regression: `keyring:` parsed as a configured, non-literal ref and
        // passed validation, but the daemon resolves only env:/file:, so the
        // provider silently ran with no key at all.
        let mut c = ModelProxyConfig {
            enabled: true,
            ..Default::default()
        };
        c.providers.push(provider("single", "keyring:work-key"));
        let mut multi = provider("multi", "env:FIRST_KEY");
        multi.api_keys = vec![" keyring:second-key ".into()];
        c.providers.push(multi);
        let errs = c.validate();
        for name in ["single", "multi"] {
            assert!(
                errs.iter()
                    .any(|e| e.contains(name) && e.contains("cannot be resolved by the proxy")),
                "{name}: {errs:?}"
            );
        }
        assert_eq!(errs.len(), 2, "{errs:?}");

        // A keyring ref does not satisfy Azure's required-key check either.
        let mut c = ModelProxyConfig {
            enabled: true,
            ..Default::default()
        };
        c.providers.push(ProviderEntry {
            name: "azure".into(),
            kind: ModelProviderKind::AzureOpenai,
            base_url: "https://resource.openai.azure.com".into(),
            api_version: "2024-10-21".into(),
            api_key: "keyring:azure-key".into(),
            ..Default::default()
        });
        let errors = c.validate().join(" ");
        assert!(errors.contains("requires an API key SecretRef"), "{errors}");
    }

    #[test]
    fn azure_empty_operand_key_does_not_satisfy_key_requirement() {
        let mut c = ModelProxyConfig {
            enabled: true,
            ..Default::default()
        };
        c.providers.push(ProviderEntry {
            name: "azure".into(),
            kind: ModelProviderKind::AzureOpenai,
            base_url: "https://resource.openai.azure.com".into(),
            api_version: "2024-10-21".into(),
            api_key: "env:".into(),
            ..Default::default()
        });
        let errors = c.validate().join(" ");
        assert!(errors.contains("requires an API key SecretRef"), "{errors}");
    }

    #[test]
    fn azure_https_check_ignores_scheme_case_and_whitespace() {
        for base_url in [
            "HTTPS://res.openai.azure.com",
            " https://res.openai.azure.com",
            "Https://res.openai.azure.com ",
        ] {
            let mut c = ModelProxyConfig {
                enabled: true,
                ..Default::default()
            };
            c.providers.push(ProviderEntry {
                name: "azure".into(),
                kind: ModelProviderKind::AzureOpenai,
                base_url: base_url.into(),
                api_version: "2024-10-21".into(),
                api_key: "env:AZURE_KEY".into(),
                ..Default::default()
            });
            assert_eq!(c.validate(), Vec::<String>::new(), "{base_url:?}");
        }
        assert!(!base_url_is_https("http://res.openai.azure.com"));
        assert!(!base_url_is_https("https:/x"));
        assert!(!base_url_is_https(""));
    }

    #[test]
    fn keyed_remote_openai_and_anthropic_providers_require_https() {
        for kind in [ModelProviderKind::Openai, ModelProviderKind::Anthropic] {
            let mut c = ModelProxyConfig {
                enabled: true,
                ..Default::default()
            };
            c.providers.push(ProviderEntry {
                name: "fixture".into(),
                kind,
                base_url: "http://api.example.com/v1".into(),
                api_key: "env:PROVIDER_KEY".into(),
                ..Default::default()
            });
            let errors = c.validate().join(" ");
            assert!(
                errors.contains("keyed") && errors.contains("must use https"),
                "{errors}"
            );

            let mut c = ModelProxyConfig {
                enabled: true,
                ..Default::default()
            };
            c.providers.push(ProviderEntry {
                name: "fixture".into(),
                kind,
                base_url: "http://api.example.com/v1".into(),
                api_key: String::new(),
                api_keys: vec!["env:PROVIDER_KEY".into()],
                ..Default::default()
            });
            assert!(c.validate().iter().any(|error| error.contains("keyed")));
        }
    }

    #[test]
    fn keyed_provider_tls_compatibility_allows_https_loopback_and_keyless_http() {
        for kind in [ModelProviderKind::Openai, ModelProviderKind::Anthropic] {
            for base_url in [
                "https://api.example.com/v1",
                "http://127.0.0.1:11434/v1",
                "http://[::1]:11434/v1",
                "http://localhost:11434/v1",
            ] {
                let mut c = ModelProxyConfig {
                    enabled: true,
                    ..Default::default()
                };
                c.providers.push(ProviderEntry {
                    name: "fixture".into(),
                    kind,
                    base_url: base_url.into(),
                    api_key: "env:PROVIDER_KEY".into(),
                    ..Default::default()
                });
                assert!(
                    c.validate().is_empty(),
                    "{kind:?} {base_url}: {:?}",
                    c.validate()
                );
            }
            let mut c = ModelProxyConfig {
                enabled: true,
                ..Default::default()
            };
            c.providers.push(ProviderEntry {
                name: "fixture".into(),
                kind,
                base_url: "http://api.example.com/v1".into(),
                ..Default::default()
            });
            assert!(c.validate().is_empty(), "{kind:?}: {:?}", c.validate());
        }
    }

    #[test]
    fn reserved_provider_kind_survives_deserialization() {
        // A reserved kind must reach runtime `is_reserved()` guards (the
        // proxy skips it) rather than silently becoming the default `openai`.
        let c: ModelProxyConfig = toml::from_str(
            r#"
            [[providers]]
            name = "g"
            kind = "gemini"
            "#,
        )
        .unwrap();
        assert_eq!(c.providers[0].kind, ModelProviderKind::Gemini);
        let c: ModelProxyConfig = toml::from_str(
            r#"
            [[providers]]
            name = "x"
            kind = "no-such-kind"
            "#,
        )
        .unwrap();
        assert_eq!(c.providers[0].kind, ModelProviderKind::default());
    }

    #[test]
    fn secret_ref_forms_pass() {
        let mut c = ModelProxyConfig {
            enabled: true,
            ..Default::default()
        };
        c.providers.push(provider("a", "env:A_KEY"));
        c.providers.push(provider("b", "file:/etc/keys/b"));
        let mut multi = provider("c", "env:C1");
        multi.api_keys = vec!["env:C2".into(), "file:/k/c3".into()];
        c.providers.push(multi);
        assert!(c.validate().is_empty(), "{:?}", c.validate());
        assert_eq!(c.providers[2].secret_refs().len(), 3);
    }

    #[test]
    fn unknown_provider_and_alias_are_errors() {
        let mut c = ModelProxyConfig {
            enabled: true,
            ..Default::default()
        };
        c.providers.push(provider("anthropic", "env:K"));
        c.routes.push(RouteEntry {
            name: "standard".into(),
            backends: vec![RouteBackend {
                provider: "nope".into(),
                model: "m".into(),
            }],
            ..Default::default()
        });
        c.aliases.insert("x".into(), "missing".into());
        let errs = c.validate();
        assert!(
            errs.iter().any(|e| e.contains("unknown provider")),
            "{errs:?}"
        );
        assert!(
            errs.iter().any(|e| e.contains("names no route")),
            "{errs:?}"
        );
    }

    #[test]
    fn non_loopback_listen_is_refused_without_opt_in() {
        for listen in ["0.0.0.0:8383", "[::]:8383"] {
            let mut c = ModelProxyConfig {
                enabled: true,
                listen: listen.into(),
                ..Default::default()
            };
            assert_eq!(
                c.validate(),
                [format!(
                    "[model_proxy] listen = {listen:?} is not loopback; set \
                     allow_non_loopback = true to expose the metered proxy deliberately"
                )]
            );

            c.allow_non_loopback = true;
            assert!(c.validate().is_empty(), "{:?}", c.validate());
            assert_eq!(c.warnings().len(), 1);
            assert!(c.warnings()[0].contains("not loopback"));
        }
    }

    #[test]
    fn disabled_non_loopback_listen_is_not_an_error() {
        let c = ModelProxyConfig {
            enabled: false,
            listen: "0.0.0.0:8383".into(),
            ..Default::default()
        };
        assert!(c.validate().is_empty());
    }

    #[test]
    fn unparseable_listen_reports_one_error() {
        let c = ModelProxyConfig {
            enabled: true,
            listen: "not-an-addr".into(),
            ..Default::default()
        };
        let errs = c.validate();
        assert_eq!(errs.iter().filter(|e| e.contains("listen")).count(), 1);
        assert!(!errs.iter().any(|e| e.contains("allow_non_loopback")));
    }

    #[test]
    fn bad_listen_is_an_error() {
        let c = ModelProxyConfig {
            enabled: true,
            listen: "not-an-addr".into(),
            ..Default::default()
        };
        assert!(c.validate().iter().any(|e| e.contains("valid host:port")));
    }

    #[test]
    fn invalid_rate_numbers_are_field_specific_errors() {
        for rpm in [
            0.0,
            -1.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::MAX,
            f64::MIN_POSITIVE,
        ] {
            let mut c = ModelProxyConfig {
                enabled: true,
                ..Default::default()
            };
            let mut p = provider("p", "env:KEY");
            p.rpm = rpm;
            c.providers.push(p);
            assert!(
                c.validate().iter().any(|e| e.contains("rpm")),
                "rpm {rpm:?} was accepted"
            );
        }
        for burst in [
            0.0,
            -1.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::MAX,
        ] {
            let mut c = ModelProxyConfig {
                enabled: true,
                ..Default::default()
            };
            let mut p = provider("p", "env:KEY");
            p.burst = burst;
            c.providers.push(p);
            assert!(
                c.validate().iter().any(|e| e.contains("burst")),
                "burst {burst:?} was accepted"
            );
        }
    }

    #[test]
    fn provider_prices_are_bounded_and_field_specific() {
        for (field, price) in [
            ("input_usd_per_mtok", f64::NAN),
            ("input_usd_per_mtok", f64::INFINITY),
            ("input_usd_per_mtok", f64::NEG_INFINITY),
            ("input_usd_per_mtok", -0.01),
            ("input_usd_per_mtok", MAX_PRICE_USD_PER_MTOK + 1.0),
            ("output_usd_per_mtok", f64::NAN),
            ("output_usd_per_mtok", f64::INFINITY),
            ("output_usd_per_mtok", f64::NEG_INFINITY),
            ("output_usd_per_mtok", -0.01),
            ("output_usd_per_mtok", MAX_PRICE_USD_PER_MTOK + 1.0),
        ] {
            let mut config = ModelProxyConfig {
                enabled: true,
                ..Default::default()
            };
            let mut entry = provider("priced", "env:KEY");
            match field {
                "input_usd_per_mtok" => entry.input_usd_per_mtok = price,
                "output_usd_per_mtok" => entry.output_usd_per_mtok = price,
                _ => unreachable!(),
            }
            config.providers.push(entry);
            assert!(
                config.validate().iter().any(|error| error.contains(field)),
                "{field} = {price:?} was accepted"
            );
        }

        let mut config = ModelProxyConfig {
            enabled: true,
            ..Default::default()
        };
        let mut free = provider("free", "env:FREE_KEY");
        free.input_usd_per_mtok = 0.0;
        free.output_usd_per_mtok = 0.27;
        config.providers.push(free);
        assert!(config.validate().is_empty(), "{:?}", config.validate());
    }

    #[test]
    fn key_weights_require_valid_weighted_key_alignment() {
        for weights in [vec![0], vec![MAX_KEY_WEIGHT + 1]] {
            let mut config = ModelProxyConfig {
                enabled: true,
                ..Default::default()
            };
            let mut entry = provider("weighted", "env:KEY_A");
            entry.key_strategy = "weighted".into();
            let shown = weights.clone();
            entry.key_weights = weights;
            config.providers.push(entry);
            assert!(
                config
                    .validate()
                    .iter()
                    .any(|error| error.contains("key_weights")),
                "invalid weights were accepted: {:?}",
                shown
            );
        }

        let mut wrong_length = ModelProxyConfig {
            enabled: true,
            ..Default::default()
        };
        let mut entry = provider("weighted", "env:KEY_A");
        entry.api_keys = vec!["env:KEY_B".into()];
        entry.key_strategy = "weighted".into();
        entry.key_weights = vec![3];
        wrong_length.providers.push(entry);
        assert!(
            wrong_length
                .validate()
                .iter()
                .any(|error| error.contains("key_weights length")),
            "misaligned key_weights were accepted"
        );

        let mut wrong_strategy = ModelProxyConfig {
            enabled: true,
            ..Default::default()
        };
        let mut entry = provider("rotating", "env:KEY_A");
        entry.key_strategy = "roundrobin".into();
        entry.key_weights = vec![3];
        wrong_strategy.providers.push(entry);
        assert!(
            wrong_strategy
                .validate()
                .iter()
                .any(|error| error.contains("key_weights")),
            "key_weights with roundrobin were accepted"
        );

        let mut valid = ModelProxyConfig {
            enabled: true,
            ..Default::default()
        };
        let mut entry = provider("weighted", "env:KEY_A");
        entry.api_keys = vec!["env:KEY_B".into()];
        entry.key_strategy = "weighted".into();
        entry.key_weights = vec![3, 1];
        valid.providers.push(entry);
        assert!(valid.validate().is_empty(), "{:?}", valid.validate());
    }

    #[test]
    fn zero_auto_tier_limit_is_rejected_by_route_name() {
        let mut config = ModelProxyConfig {
            enabled: true,
            ..Default::default()
        };
        config.routes.push(RouteEntry {
            name: "empty-tier".into(),
            auto_max_tokens: Some(0),
            ..Default::default()
        });
        assert!(
            config
                .validate()
                .iter()
                .any(|error| { error.contains("empty-tier") && error.contains("auto_max_tokens") })
        );
    }

    #[test]
    fn hard_cost_cap_rejects_unpriced_routed_lane() {
        for on_breach in [BudgetBreach::Refuse, BudgetBreach::Downgrade] {
            let mut config = ModelProxyConfig {
                enabled: true,
                ..Default::default()
            };
            config.providers.push(provider("openrouter", "env:KEY"));
            config.routes.push(RouteEntry {
                name: "standard".into(),
                backends: vec![RouteBackend {
                    provider: "openrouter".into(),
                    model: "pro".into(),
                }],
                ..Default::default()
            });
            config.budget.enabled = true;
            config.budget.on_breach = on_breach;
            config.budget.scopes.insert(
                "global".into(),
                BudgetLimit {
                    cost_usd: Some(5.0),
                    ..Default::default()
                },
            );

            let errors = config.validate();
            assert_eq!(
                errors
                    .iter()
                    .filter(|error| error.contains("has no input_usd_per_mtok"))
                    .count(),
                1,
                "{on_breach:?}: {errors:?}"
            );
        }
    }

    #[test]
    fn hard_cost_cap_accepts_priced_or_non_hard_budget_lanes() {
        let mut config = ModelProxyConfig {
            enabled: true,
            ..Default::default()
        };
        config.providers.push(provider("openrouter", "env:KEY"));
        config.routes.push(RouteEntry {
            name: "standard".into(),
            backends: vec![RouteBackend {
                provider: "openrouter".into(),
                model: "pro".into(),
            }],
            ..Default::default()
        });
        config.budget.enabled = true;
        config.budget.on_breach = BudgetBreach::Refuse;
        config.budget.scopes.insert(
            "global".into(),
            BudgetLimit {
                cost_usd: Some(5.0),
                ..Default::default()
            },
        );

        let mut priced = config.clone();
        priced.providers[0].input_usd_per_mtok = 1.0;
        assert!(priced.validate().is_empty(), "{:?}", priced.validate());

        let mut subscription = config.clone();
        subscription.providers[0].subscription = true;
        assert!(
            subscription.validate().is_empty(),
            "{:?}",
            subscription.validate()
        );

        let mut warn = config.clone();
        warn.budget.on_breach = BudgetBreach::Warn;
        assert!(warn.validate().is_empty(), "{:?}", warn.validate());

        let mut tokens_only = config.clone();
        tokens_only
            .budget
            .scopes
            .get_mut("global")
            .unwrap()
            .cost_usd = None;
        assert!(
            tokens_only.validate().is_empty(),
            "{:?}",
            tokens_only.validate()
        );

        let mut disabled = config;
        disabled.budget.enabled = false;
        assert!(disabled.validate().is_empty(), "{:?}", disabled.validate());
    }

    #[test]
    fn budget_scope_limits_are_validated_even_when_accounting_only() {
        for tokens in [0, -5] {
            let mut config = ModelProxyConfig {
                enabled: true,
                ..Default::default()
            };
            config.budget.scopes.insert(
                "global".into(),
                BudgetLimit {
                    tokens: Some(tokens),
                    ..Default::default()
                },
            );
            assert!(
                config.validate().iter().any(|error| {
                    error.contains("[model_proxy.budget.scopes.\"global\"]")
                        && error.contains("tokens")
                }),
                "tokens = {tokens} was accepted"
            );
        }

        for cost in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            -1.0,
            0.0,
            MAX_BUDGET_USD * 2.0,
        ] {
            let mut config = ModelProxyConfig {
                enabled: true,
                ..Default::default()
            };
            config.budget.scopes.insert(
                "global".into(),
                BudgetLimit {
                    cost_usd: Some(cost),
                    ..Default::default()
                },
            );
            assert!(
                config.validate().iter().any(|error| {
                    error.contains("[model_proxy.budget.scopes.\"global\"]")
                        && error.contains("cost_usd")
                }),
                "cost_usd = {cost:?} was accepted"
            );
        }

        let mut valid = ModelProxyConfig {
            enabled: true,
            ..Default::default()
        };
        valid.budget.scopes.insert(
            "global".into(),
            BudgetLimit {
                tokens: None,
                cost_usd: Some(12.5),
            },
        );
        valid.budget.scopes.insert(
            "tokens-only".into(),
            BudgetLimit {
                tokens: Some(1),
                cost_usd: None,
            },
        );
        assert!(valid.validate().is_empty(), "{:?}", valid.validate());
    }

    #[test]
    fn invalid_timeout_values_are_field_specific_errors() {
        for (field, set) in [
            ("first_byte_timeout_secs", 0),
            (
                "first_byte_timeout_secs",
                crate::time_policy::MAX_DURATION_SECS + 1,
            ),
            ("idle_timeout_secs", 0),
            (
                "idle_timeout_secs",
                crate::time_policy::MAX_DURATION_SECS + 1,
            ),
            ("heartbeat_secs", 0),
            ("heartbeat_secs", crate::time_policy::MAX_CADENCE_SECS + 1),
            ("heartbeat_secs", 121),
        ] {
            let mut c = ModelProxyConfig {
                enabled: true,
                ..Default::default()
            };
            match field {
                "first_byte_timeout_secs" => c.first_byte_timeout_secs = set,
                "idle_timeout_secs" => c.idle_timeout_secs = set,
                "heartbeat_secs" => c.heartbeat_secs = set,
                _ => unreachable!(),
            }
            assert!(
                c.validate().iter().any(|e| e.contains(field)),
                "{field} = {set} was accepted"
            );
        }
    }

    #[test]
    fn reserved_provider_kind_aliases_survive_deserialization() {
        // A reserved kind must stay reserved so the proxy excludes it, never
        // silently become the `openai` default and route over that protocol.
        let c: ModelProxyConfig = toml::from_str(
            r#"
            [[providers]]
            name = "g"
            kind = "gemini"
            [[providers]]
            name = "alias"
            kind = "google"
            [[providers]]
            name = "typo"
            kind = "anthropc"
            "#,
        )
        .unwrap();
        assert_eq!(c.providers[0].kind, ModelProviderKind::Gemini);
        assert_eq!(c.providers[1].kind, ModelProviderKind::Gemini);
        // An unknown value keeps the repo-wide warn-and-default contract.
        assert_eq!(c.providers[2].kind, ModelProviderKind::Openai);
    }

    #[test]
    fn duplicate_provider_and_route_names_are_errors() {
        let mut c = ModelProxyConfig {
            enabled: true,
            ..Default::default()
        };
        c.providers.push(provider("p", "env:A"));
        c.providers.push(provider("p", "env:B"));
        for _ in 0..2 {
            c.routes.push(RouteEntry {
                name: "standard".into(),
                backends: vec![RouteBackend {
                    provider: "p".into(),
                    model: "m".into(),
                }],
                ..Default::default()
            });
        }
        let errs = c.validate();
        assert!(
            errs.iter()
                .any(|e| e.contains("providers") && e.contains("more than once")),
            "{errs:?}"
        );
        assert!(
            errs.iter()
                .any(|e| e.contains("routes") && e.contains("more than once")),
            "{errs:?}"
        );
        assert_eq!(errs.len(), 2, "{errs:?}");
    }

    #[test]
    fn disabled_section_skips_validation() {
        let mut c = ModelProxyConfig {
            listen: "garbage".into(),
            ..Default::default()
        };
        c.providers.push(provider("p", "raw-literal"));
        // Disabled ⇒ no errors regardless of content.
        assert!(c.validate().is_empty());
    }
}
