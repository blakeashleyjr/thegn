//! Resolves the runtime [`ProxyConfig`] the daemon serves.
//!
//! The host hands the daemon its `[model_proxy]` section as a serialized
//! [`ModelProxyConfig`] via the `THEGN_MODEL_PROXY_CONFIG` env var (a temp file
//! path). SecretRefs travel by reference — the host never resolves keys — so this
//! module resolves `env:`/`file:` refs *inside the proxy process*, holds the
//! material in memory only, and never logs or persists it.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Map, Value};
use thegn_core::config_model_proxy::{
    ModelProxyConfig, ProviderEntry, RouteEntry, RoutingStrategy,
};
use thegn_core::proxy::cost::{PricePoint, PriceTable};
use thegn_core::proxy::creds::{CredPool, KeyStrategy};
use thegn_core::proxy::ratelimit::RatePolicy;
use thegn_core::proxy::route_select::AutoTier;
use thegn_core::seam::Kind;

use crate::model::{Backend, BudgetSettings, ProxyConfig, Route, Wire};
use crate::relay::RelayConfig;

/// Env var carrying the path to the serialized `[model_proxy]` config.
pub const CONFIG_ENV: &str = "THEGN_MODEL_PROXY_CONFIG";

/// Loads and resolves the proxy config from the host-provided file.
pub fn from_env() -> Result<ProxyConfig> {
    let path = std::env::var(CONFIG_ENV)
        .with_context(|| format!("{CONFIG_ENV} must point at the resolved model-proxy config"))?;
    let raw = std::fs::read_to_string(&path).with_context(|| format!("read {path}"))?;
    let cfg: ModelProxyConfig = serde_json::from_str(&raw).context("parse model-proxy config")?;
    build(&cfg)
}

/// Builds the runtime routing model from a `[model_proxy]` section, resolving
/// SecretRefs and expanding multi-key providers into lanes.
pub fn build(cfg: &ModelProxyConfig) -> Result<ProxyConfig> {
    let validation_errors = cfg.validate();
    anyhow::ensure!(
        validation_errors.is_empty(),
        "invalid model-proxy config: {}",
        validation_errors.join("; ")
    );
    // `validate` skips a disabled section, but what is built here is served.
    if let Some(error) = cfg.listen_error() {
        anyhow::bail!("invalid model-proxy config: {error}");
    }
    let listen: SocketAddr = cfg
        .listen
        .parse()
        .with_context(|| format!("parse listen {:?}", cfg.listen))?;

    // Provider registry, keyed by name. Reserved kinds are excluded from routing.
    let providers: HashMap<&str, &ProviderEntry> = cfg
        .providers
        .iter()
        .filter(|p| !p.kind.is_reserved())
        .map(|p| (p.name.as_str(), p))
        .collect();

    let mut price_table = PriceTable::new();
    let mut routes = Vec::new();
    for r in &cfg.routes {
        routes.push(build_route(r, cfg.routing, &providers, &mut price_table));
    }

    let auto_tiers: Vec<AutoTier> = cfg
        .routes
        .iter()
        .map(|r| AutoTier {
            name: r.name.clone(),
            max_tokens: r.auto_max_tokens,
        })
        .collect();

    let budget = BudgetSettings {
        enabled: cfg.budget.enabled,
        on_breach: cfg.budget.on_breach,
        window_len_ms: cfg.budget.window_len_ms(),
        scopes: cfg
            .budget
            .scopes
            .iter()
            .map(|(k, v)| (k.clone(), (v.tokens, v.cost_usd)))
            .collect(),
    };

    let last_resort = cfg.last_resort;

    Ok(ProxyConfig {
        listen,
        routes,
        relay: RelayConfig {
            first_byte: Duration::from_secs(cfg.first_byte_timeout_secs),
            idle: Duration::from_secs(cfg.idle_timeout_secs),
            heartbeat: Duration::from_secs(cfg.heartbeat_secs),
        },
        aliases: cfg
            .aliases
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        last_resort,
        usage_aware: cfg.usage_aware,
        auto_tiers,
        price_table,
        budget,
    })
}

/// Builds one route: expands each (provider, model) backend into lanes, drops
/// backends whose provider is unknown/reserved, and records pricing.
fn build_route(
    r: &RouteEntry,
    global_routing: RoutingStrategy,
    providers: &HashMap<&str, &ProviderEntry>,
    price_table: &mut PriceTable,
) -> Route {
    let strategy = r.strategy.unwrap_or(global_routing);
    let mut priority = Vec::new();
    for b in &r.backends {
        let Some(p) = providers.get(b.provider.as_str()) else {
            // Unknown or reserved provider — the lane is dropped (validated at
            // config time; here we fail safe by simply not routing to it).
            continue;
        };
        if p.subscription {
            price_table.add_subscription(&p.name);
        } else if p.is_cost_bearing() {
            price_table.add_cost_bearing(&p.name);
            price_table.set_price(
                format!("{}:{}", p.name, b.model),
                PricePoint {
                    input_usd_per_mtok: p.input_usd_per_mtok,
                    output_usd_per_mtok: p.output_usd_per_mtok,
                },
            );
        }
        expand_backend(p, &b.model, &mut priority);
    }
    let order_pool = (strategy == RoutingStrategy::LoadBalanced)
        .then(|| Arc::new(CredPool::new(KeyStrategy::RoundRobin, vec![])));
    Route {
        name: r.name.clone(),
        priority,
        strategy,
        order_pool,
        last_resort: r.last_resort,
    }
}

/// Resolves a provider's keys and pushes one lane per key. 0/1 key → one lane
/// (`pool: None`); N keys → N contiguous lanes sharing one [`CredPool`].
fn expand_backend(p: &ProviderEntry, model: &str, priority: &mut Vec<Backend>) {
    let keys = resolve_keys_with_weights(p);
    let wire = match p.kind {
        thegn_core::config_model_proxy::ModelProviderKind::Anthropic => Wire::Anthropic,
        thegn_core::config_model_proxy::ModelProviderKind::AzureOpenai => Wire::AzureOpenAi,
        _ => Wire::OpenAi, // openai and openai-compat (reserved kinds already dropped)
    };
    let rate = RatePolicy {
        rpm: p.rpm,
        burst: p.burst,
    };
    let defaults: Map<String, Value> = p
        .defaults
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let mk = |key_id: String, api_key: String, pool: Option<Arc<CredPool>>| Backend {
        name: p.name.clone(),
        key_id,
        base_url: p.base_url.clone(),
        api_version: p.api_version.clone(),
        model: model.to_string(),
        api_key,
        wire,
        context_limit: p.context_limit,
        defaults: defaults.clone(),
        rate,
        inflight_cap: p.inflight_cap,
        pool,
    };

    match keys.len() {
        0 => priority.push(mk(String::new(), String::new(), None)),
        1 => priority.push(mk(String::new(), keys[0].0.clone(), None)),
        _ => {
            let strategy = KeyStrategy::parse(&p.key_strategy);
            let weights = if p.key_weights.is_empty() {
                Vec::new()
            } else {
                keys.iter().map(|(_, weight)| *weight).collect()
            };
            let pool = Arc::new(CredPool::new(strategy, weights));
            for (i, (key, _)) in keys.into_iter().enumerate() {
                priority.push(mk(format!("#{i}"), key, Some(pool.clone())));
            }
        }
    }
}

/// Resolves SecretRefs into key material and pairs each key with its declared
/// weight. Empty, unresolvable, and duplicate keys are omitted. `subscription`/
/// keyless providers legitimately resolve to zero keys.
fn resolve_keys_with_weights(p: &ProviderEntry) -> Vec<(String, u32)> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    let mut weight_index = 0;
    for raw in std::iter::once(&p.api_key).chain(p.api_keys.iter()) {
        if raw.trim().is_empty() {
            continue;
        }
        let weight = p.key_weights.get(weight_index).copied().unwrap_or(1);
        weight_index += 1;
        let Some(key) = resolve_ref(raw) else {
            continue;
        };
        if seen.insert(key.clone()) {
            out.push((key, weight));
        }
    }
    out
}

/// Resolves one SecretRef string (`env:VAR` / `file:PATH`) to its value. A raw
/// literal is rejected at config-validate time and ignored here; keyring refs
/// are not resolvable from the daemon process. `file:PATH` is checked for owner,
/// mode, link count, and size before it is read.
pub fn resolve_ref(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if let Some(var) = raw.strip_prefix("env:") {
        std::env::var(var.trim()).ok().filter(|v| !v.is_empty())
    } else if let Some(path) = raw.strip_prefix("file:") {
        match thegn_core::fsperm::read_owner_only_secret_file(
            std::path::Path::new(path.trim()),
            thegn_core::config::FILE_SECRET_REF_MAX_BYTES,
        ) {
            Ok(value) => Some(value).filter(|v| !v.is_empty()),
            Err(thegn_core::fsperm::SecretFileError::NotFound) => None,
            Err(thegn_core::fsperm::SecretFileError::Refused(reason)) => {
                tracing::warn!(target: "thegn::proxy", %reason, "file secret refused");
                None
            }
        }
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::config_model_proxy::{ProviderEntry, RouteBackend};

    #[test]
    fn resolve_ref_reads_an_owner_only_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret");
        std::fs::write(&path, "  key-1\n").unwrap();
        thegn_core::fsperm::restrict_to_owner(&path).unwrap();
        assert_eq!(
            resolve_ref(&format!("file:{}", path.display())).as_deref(),
            Some("key-1")
        );
        assert_eq!(resolve_ref("file:/no/such/tg/file"), None);
    }

    #[test]
    fn resolve_ref_refuses_a_hard_linked_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret");
        let alias = dir.path().join("alias");
        std::fs::write(&path, "k\n").unwrap();
        thegn_core::fsperm::restrict_to_owner(&path).unwrap();
        match std::fs::hard_link(&path, &alias) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Unsupported => return,
            Err(error) => panic!("could not create hard link fixture: {error}"),
        }
        assert_eq!(resolve_ref(&format!("file:{}", path.display())), None);
    }

    #[test]
    fn resolve_ref_refuses_an_oversized_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret");
        std::fs::write(
            &path,
            vec![b'x'; thegn_core::config::FILE_SECRET_REF_MAX_BYTES as usize + 1],
        )
        .unwrap();
        thegn_core::fsperm::restrict_to_owner(&path).unwrap();
        assert_eq!(resolve_ref(&format!("file:{}", path.display())), None);
    }

    fn base_cfg() -> ModelProxyConfig {
        ModelProxyConfig {
            enabled: true,
            ..Default::default()
        }
    }

    #[test]
    fn admitted_reserved_provider_survives_host_handoff_but_is_not_routable() {
        struct EmptyEnv;
        impl thegn_core::config::EnvSource for EmptyEnv {
            fn get(&self, _key: &str) -> Option<String> {
                None
            }
        }

        let body = br#"
            [model_proxy]
            enabled = true

            [[model_proxy.providers]]
            name = "gemini"
            kind = "google"
            base_url = "https://example.com"
            subscription = true

            [[model_proxy.providers]]
            name = "openai"
            kind = "openai"
            base_url = "https://example.com/v1"
            subscription = true

            [[model_proxy.routes]]
            name = "standard"
            backends = [
                { provider = "gemini", model = "gemini-2" },
                { provider = "openai", model = "gpt-test" },
            ]
        "#;
        let env = EmptyEnv;
        let paths = thegn_core::config::PathExpansionContext::from_home(std::path::PathBuf::from(
            "/captured/home",
        ));
        let admitted =
            thegn_core::config_admission::admit_layers(thegn_core::config_admission::LayerInputs {
                defaults: thegn_core::config::Config::default(),
                base: thegn_core::config_admission::SourceInput::bytes("base", false, body),
                profile: None,
                env: &env,
                overrides: &[],
                paths: &paths,
            })
            .expect("mixed reserved and implemented providers are admitted");

        // This is the JSON handoff written by the host for the proxy daemon.
        let handoff = serde_json::to_string(&admitted.config().model_proxy).unwrap();
        let proxy_config: ModelProxyConfig = serde_json::from_str(&handoff).unwrap();
        let runtime = build(&proxy_config).unwrap();
        let lanes = &runtime.routes[0].priority;
        assert_eq!(lanes.len(), 1);
        assert_eq!(lanes[0].name, "openai");
        assert_eq!(lanes[0].model, "gpt-test");
    }

    #[test]
    fn build_refuses_a_non_loopback_listen_even_when_disabled() {
        let mut cfg = ModelProxyConfig {
            listen: "0.0.0.0:8383".into(),
            ..Default::default()
        };
        assert!(!cfg.enabled);
        let Err(error) = build(&cfg) else {
            panic!("a disabled section must not build an exposed listener");
        };
        assert!(error.to_string().contains("allow_non_loopback"), "{error}");

        cfg.allow_non_loopback = true;
        assert!(build(&cfg).is_ok());
    }

    #[test]
    fn builds_single_lane_openai_route() {
        // SAFETY: serialized within this test; no other test reads BUILD_K1.
        unsafe { std::env::set_var("BUILD_K1", "secret-value") };
        let mut c = base_cfg();
        c.providers.push(ProviderEntry {
            name: "openrouter".into(),
            kind: thegn_core::config_model_proxy::ModelProviderKind::Openai,
            base_url: "https://openrouter.ai/api/v1".into(),
            api_key: "env:BUILD_K1".into(),
            input_usd_per_mtok: 0.27,
            output_usd_per_mtok: 1.1,
            ..Default::default()
        });
        c.routes.push(RouteEntry {
            name: "standard".into(),
            backends: vec![RouteBackend {
                provider: "openrouter".into(),
                model: "deepseek/v4".into(),
            }],
            ..Default::default()
        });
        let pc = build(&c).unwrap();
        assert_eq!(pc.routes.len(), 1);
        let lanes = &pc.routes[0].priority;
        assert_eq!(lanes.len(), 1);
        assert_eq!(lanes[0].name, "openrouter");
        assert_eq!(lanes[0].api_key, "secret-value");
        assert_eq!(lanes[0].wire, Wire::OpenAi);
        assert_eq!(pc.auto_tiers.len(), 1);
        // SAFETY: serialized within this test; no other test reads BUILD_K1.
        unsafe { std::env::remove_var("BUILD_K1") };
    }

    #[test]
    fn build_records_subscription_and_unpriced_lanes() {
        let mut cfg = base_cfg();
        cfg.providers.push(ProviderEntry {
            name: "codex".into(),
            subscription: true,
            ..Default::default()
        });
        cfg.providers.push(ProviderEntry {
            name: "groq".into(),
            ..Default::default()
        });
        cfg.routes.push(RouteEntry {
            name: "standard".into(),
            backends: vec![
                RouteBackend {
                    provider: "codex".into(),
                    model: "gpt".into(),
                },
                RouteBackend {
                    provider: "groq".into(),
                    model: "llama".into(),
                },
            ],
            ..Default::default()
        });

        let runtime = build(&cfg).unwrap();
        let usage = thegn_core::proxy::cost::Usage {
            prompt_tokens: 1000,
            completion_tokens: 1000,
            ..Default::default()
        };
        assert_eq!(
            thegn_core::proxy::cost::cost_usd(
                &runtime.price_table,
                "codex",
                "gpt",
                usage,
                None,
            ),
            (0.0, thegn_core::proxy::cost::CostSource::Subscription)
        );
        assert_eq!(
            thegn_core::proxy::cost::cost_usd(
                &runtime.price_table,
                "groq",
                "llama",
                usage,
                None,
            ),
            (0.0, thegn_core::proxy::cost::CostSource::Unknown)
        );
    }

    #[test]
    fn reserved_provider_is_excluded() {
        let mut c = base_cfg();
        c.providers.push(ProviderEntry {
            name: "g".into(),
            kind: thegn_core::config_model_proxy::ModelProviderKind::Gemini, // reserved
            base_url: "https://x".into(),
            ..Default::default()
        });
        c.routes.push(RouteEntry {
            name: "standard".into(),
            backends: vec![RouteBackend {
                provider: "g".into(),
                model: "gemini-2".into(),
            }],
            ..Default::default()
        });
        let pc = build(&c).unwrap();
        // The reserved provider's lane is dropped.
        assert!(pc.routes[0].priority.is_empty());
    }

    #[test]
    fn route_last_resort_stays_per_route() {
        let mut c = base_cfg();
        c.providers.push(ProviderEntry {
            name: "local".into(),
            base_url: "http://127.0.0.1:11434/v1".into(),
            subscription: true,
            ..Default::default()
        });
        c.routes.push(RouteEntry {
            name: "standard".into(),
            backends: vec![RouteBackend {
                provider: "local".into(),
                model: "m1".into(),
            }],
            last_resort: true,
            ..Default::default()
        });
        c.routes.push(RouteEntry {
            name: "free".into(),
            backends: vec![RouteBackend {
                provider: "local".into(),
                model: "m2".into(),
            }],
            ..Default::default()
        });
        let runtime = build(&c).unwrap();
        assert!(!runtime.last_resort);
        assert!(runtime.routes[0].last_resort);
        assert!(!runtime.routes[1].last_resort);
    }

    #[test]
    fn subscription_provider_needs_no_key() {
        let mut c = base_cfg();
        c.providers.push(ProviderEntry {
            name: "ollama".into(),
            kind: thegn_core::config_model_proxy::ModelProviderKind::Openai,
            base_url: "http://127.0.0.1:11434/v1".into(),
            subscription: true,
            ..Default::default()
        });
        c.routes.push(RouteEntry {
            name: "local".into(),
            backends: vec![RouteBackend {
                provider: "ollama".into(),
                model: "qwen3".into(),
            }],
            ..Default::default()
        });
        let pc = build(&c).unwrap();
        assert_eq!(pc.routes[0].priority.len(), 1);
        assert!(pc.routes[0].priority[0].api_key.is_empty());
    }

    #[test]
    fn custom_context_limits_are_preserved_per_lane() {
        let mut c = base_cfg();
        c.providers.extend([
            ProviderEntry {
                name: "small-context".into(),
                base_url: "http://127.0.0.1:11434/v1".into(),
                context_limit: 4096,
                subscription: true,
                ..Default::default()
            },
            ProviderEntry {
                name: "large-context".into(),
                base_url: "http://127.0.0.1:11435/v1".into(),
                context_limit: 32768,
                subscription: true,
                ..Default::default()
            },
        ]);
        c.routes.push(RouteEntry {
            name: "mixed".into(),
            backends: vec![
                RouteBackend {
                    provider: "small-context".into(),
                    model: "small-model".into(),
                },
                RouteBackend {
                    provider: "large-context".into(),
                    model: "large-model".into(),
                },
            ],
            ..Default::default()
        });

        let config = build(&c).unwrap();
        let lanes = &config.routes[0].priority;
        assert_eq!(lanes[0].context_limit, 4096);
        assert_eq!(lanes[1].context_limit, 32768);
    }

    #[test]
    fn build_rejects_nan_rate_before_constructing_runtime_config() {
        let mut c = base_cfg();
        c.providers.push(ProviderEntry {
            name: "p".into(),
            rpm: f64::NAN,
            ..Default::default()
        });

        let error = build(&c).err().expect("NaN rpm must be rejected");
        assert!(error.to_string().contains("rpm"));
    }

    #[test]
    fn resolve_ref_env_and_file() {
        // SAFETY: nextest runs each test in its own process; RR_ENV is read only here.
        unsafe { std::env::set_var("RR_ENV", "v") };
        assert_eq!(resolve_ref("env:RR_ENV").as_deref(), Some("v"));
        assert_eq!(resolve_ref("env:MISSING_VAR_XYZ"), None);
        assert_eq!(resolve_ref("sk-literal"), None); // raw literal ignored
        // SAFETY: nextest runs each test in its own process; RR_ENV is read only here.
        unsafe { std::env::remove_var("RR_ENV") };
    }

    #[test]
    fn weighted_keys_keep_weights_after_unresolved_secret_refs() {
        // SAFETY: nextest runs each test in its own process; these variables
        // are only read by this test.
        unsafe {
            std::env::set_var("WEIGHTED_K2", "key-2");
            std::env::set_var("WEIGHTED_K3", "key-3");
        }
        let mut cfg = base_cfg();
        cfg.providers.push(ProviderEntry {
            name: "weighted".into(),
            api_keys: vec![
                "env:WEIGHTED_MISSING".into(),
                "env:WEIGHTED_K2".into(),
                "env:WEIGHTED_K3".into(),
            ],
            key_strategy: "weighted".into(),
            key_weights: vec![9, 1, 3],
            ..Default::default()
        });
        cfg.routes.push(RouteEntry {
            name: "standard".into(),
            backends: vec![RouteBackend {
                provider: "weighted".into(),
                model: "test-model".into(),
            }],
            ..Default::default()
        });

        let runtime = build(&cfg).unwrap();
        let lanes = &runtime.routes[0].priority;
        assert_eq!(lanes.len(), 2);
        assert_eq!(lanes[0].api_key, "key-2");
        assert_eq!(lanes[1].api_key, "key-3");
        let pool = lanes[0].pool.as_ref().unwrap();
        assert_eq!(pool.order(2, 0), vec![1, 0]);
        assert_eq!(pool.order(2, 0), vec![0, 1]);
        assert_eq!(pool.order(2, 0), vec![1, 0]);
        assert_eq!(pool.order(2, 0), vec![1, 0]);

        // SAFETY: serialized within this test; these variables are only read here.
        unsafe {
            std::env::remove_var("WEIGHTED_K2");
            std::env::remove_var("WEIGHTED_K3");
        }
    }
}
