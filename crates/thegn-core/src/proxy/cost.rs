//! Per-token cost estimation.
//!
//! Port of the pricing/estimate logic from the pre-alpha proxy (`metrics.go` →
//! `cost.rs`). Explicit subscription lanes log $0 marginal cost. Other lanes use
//! an upstream cost header when present, then a table estimate when rates and
//! usage are available; lanes without either record unknown cost.
//!
//! Pricing comes from the `[[model_proxy.providers]]` registry: each provider
//! that sets `input_usd_per_mtok`/`output_usd_per_mtok` (and is not
//! `subscription = true`) becomes a cost-bearing lane priced off those rates.

use std::collections::HashMap;

use crate::proxy::creds::provider_base;

/// USD per 1M tokens for a given (backend, model).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PricePoint {
    pub input_usd_per_mtok: f64,
    pub output_usd_per_mtok: f64,
}

/// Token usage observed for a response. Prompt/completion are the billable base;
/// cache-read/cache-creation tokens are reported first-class for the audit row
/// (Anthropic/OpenAI usage blocks report them separately) but do not currently
/// enter the marginal-cost estimate — cache-aware pricing is a follow-up.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    /// Tokens served from an upstream prompt cache (cheap read).
    pub cache_read_tokens: u64,
    /// Tokens written into an upstream prompt cache (creation surcharge).
    pub cache_creation_tokens: u64,
}

impl Usage {
    /// Billable base total (prompt + completion). Cache tokens are reported but
    /// not folded into the cost base. Saturates: both counters come from an
    /// upstream usage block, which must not be able to overflow the sum.
    pub fn total(&self) -> u64 {
        self.prompt_tokens.saturating_add(self.completion_tokens)
    }
    /// Whether any billable token was observed.
    pub fn is_empty(&self) -> bool {
        self.prompt_tokens == 0 && self.completion_tokens == 0
    }
}

/// Where a logged cost figure came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CostSource {
    /// Covered by a flat subscription/OAuth login — no marginal cost.
    Subscription,
    /// Reported by an upstream cost header.
    Header,
    /// Computed from the pricing table.
    Estimate,
    /// No subscription, no header, and no usable price/usage.
    Unknown,
}

impl CostSource {
    pub fn as_str(self) -> &'static str {
        match self {
            CostSource::Subscription => "subscription",
            CostSource::Header => "header",
            CostSource::Estimate => "estimate",
            CostSource::Unknown => "unknown",
        }
    }
}

/// Pricing lookup: provider classification plus a per-key price table. Built by
/// the proxy from the provider registry.
#[derive(Debug, Clone, Default)]
pub struct PriceTable {
    cost_bearing: std::collections::HashSet<String>,
    subscription: std::collections::HashSet<String>,
    prices: HashMap<String, PricePoint>,
}

impl PriceTable {
    /// An empty table — no lane is cost-bearing until the registry marks it so.
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks a provider base (e.g. `"openrouter"`) as cost-bearing.
    pub fn add_cost_bearing(&mut self, provider: impl Into<String>) {
        self.cost_bearing.insert(provider.into());
    }

    /// Marks a provider base as a flat-rate subscription lane ($0 marginal).
    pub fn add_subscription(&mut self, provider: impl Into<String>) {
        self.subscription.insert(provider.into());
    }

    /// Sets the price for a `"provider:model"` key (or a bare `"model"` key).
    pub fn set_price(&mut self, key: impl Into<String>, point: PricePoint) {
        self.prices.insert(key.into(), point);
    }

    fn is_cost_bearing(&self, backend: &str) -> bool {
        self.cost_bearing.contains(provider_base(backend))
    }

    fn is_subscription(&self, backend: &str) -> bool {
        self.subscription.contains(provider_base(backend))
    }

    /// Looks up pricing for (backend, model), trying `"provider:model"` then the
    /// bare `"model"` key. The backend half is reduced to its provider base so a
    /// single pricing entry applies across all of a provider's keyed lanes
    /// (e.g. `"openrouter#1"` prices off the `"openrouter:…"` entry).
    fn pricing_for(&self, backend: &str, model: &str) -> Option<PricePoint> {
        let key = format!("{}:{}", provider_base(backend), model);
        self.prices
            .get(&key)
            .or_else(|| self.prices.get(model))
            .copied()
    }
}

/// Computes the cost to log for a served response. Explicit subscription lanes
/// are always `(0.0, Subscription)`. Other lanes prefer `header_cost` (when the
/// I/O layer extracted one), then estimate from the table, or return Unknown.
pub fn cost_usd(
    table: &PriceTable,
    backend: &str,
    model: &str,
    usage: Usage,
    header_cost: Option<f64>,
) -> (f64, CostSource) {
    if table.is_subscription(backend) {
        return (0.0, CostSource::Subscription);
    }
    if let Some(c) = header_cost {
        return (c, CostSource::Header);
    }
    if !table.is_cost_bearing(backend) || usage.is_empty() {
        return (0.0, CostSource::Unknown);
    }
    if let Some(pp) = table.pricing_for(backend, model) {
        let cost = (usage.prompt_tokens as f64 * pp.input_usd_per_mtok
            + usage.completion_tokens as f64 * pp.output_usd_per_mtok)
            / 1_000_000.0;
        return (cost, CostSource::Estimate);
    }
    (0.0, CostSource::Unknown)
}

/// Provider usage categories used by versioned receipts. Token categories are
/// integer tokens; `ServerToolCall` counts calls. Context tiers and cache write
/// windows have independent rates so providers cannot be flattened into one
/// misleading input/output price pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TariffCategory {
    Input,
    Output,
    CacheRead,
    CacheWrite5m,
    CacheWrite1h,
    Reasoning,
    Context128k,
    Context200k,
    BatchInput,
    BatchOutput,
    ServerToolCall,
}

/// Whether provider cache counters are subsets of input or additional units.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CounterSemantics {
    #[default]
    IncludesCache,
    Disjoint,
}

/// Integer rate in micro-USD per `unit_denominator` units. For token rates,
/// `unit_denominator` is commonly 1_000_000; fixed tool fees use 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IntegerRate {
    pub micro_usd_numerator: u128,
    pub unit_denominator: u64,
}

impl IntegerRate {
    pub fn new(micro_usd_numerator: u128, unit_denominator: u64) -> Option<Self> {
        (unit_denominator > 0).then_some(Self {
            micro_usd_numerator,
            unit_denominator,
        })
    }
}

/// A frozen tariff revision. Rates and the metadata that identifies their
/// validity window are immutable after construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TariffRevision {
    revision: String,
    effective_at_ms: i64,
    source: String,
    rates: std::collections::BTreeMap<TariffCategory, IntegerRate>,
}

impl TariffRevision {
    pub fn new(
        effective_at_ms: i64,
        source: impl Into<String>,
        rates: impl IntoIterator<Item = (TariffCategory, IntegerRate)>,
    ) -> Self {
        use sha2::{Digest, Sha256};
        let rates: std::collections::BTreeMap<_, _> = rates.into_iter().collect();
        let canonical_rates = rates
            .iter()
            .map(|(category, rate)| {
                format!(
                    "{category:?}:{}:{}",
                    rate.micro_usd_numerator, rate.unit_denominator
                )
            })
            .collect::<Vec<_>>()
            .join("|");
        let source = source.into();
        let canonical = format!("{effective_at_ms}\n{source}\n{canonical_rates}");
        let revision = format!(
            "sha256:{}",
            crate::util::hex_lower(Sha256::digest(canonical.as_bytes()))
        );
        Self {
            revision,
            effective_at_ms,
            source,
            rates,
        }
    }

    pub fn rate(&self, category: TariffCategory) -> Option<IntegerRate> {
        self.rates.get(&category).copied()
    }

    pub fn revision(&self) -> &str {
        &self.revision
    }
    pub fn effective_at_ms(&self) -> i64 {
        self.effective_at_ms
    }
    pub fn source(&self) -> &str {
        &self.source
    }
}

/// Immutable in-memory revision lookup. Re-inserting a revision with different
/// rates is rejected, preventing a tariff update from rewriting old receipts.
#[derive(Debug, Clone, Default)]
pub struct PriceBook {
    revisions: std::collections::BTreeMap<String, TariffRevision>,
}

impl PriceBook {
    pub fn insert(&mut self, tariff: TariffRevision) -> bool {
        if let Some(existing) = self.revisions.get(&tariff.revision) {
            return existing == &tariff;
        }
        self.revisions.insert(tariff.revision.clone(), tariff);
        true
    }

    pub fn get(&self, revision: &str) -> Option<&TariffRevision> {
        self.revisions.get(revision)
    }
}

/// Per-category provider counters. `None` means the provider did not report the
/// counter; it is not treated as zero. Reasoning can be bundled in output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProviderUsage {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_write_5m: Option<u64>,
    pub cache_write_1h: Option<u64>,
    /// Cache writes reported only as an aggregate, with no billable window.
    /// Retained so receipt pricing can mark the estimate unknown rather than
    /// silently dropping a provider-reported charge.
    pub cache_write_unclassified: Option<u64>,
    /// The aggregate cache-write count could not be reconciled with its windows.
    pub cache_write_counts_inconsistent: bool,
    pub reasoning: Option<u64>,
    pub context_128k: Option<u64>,
    pub context_200k: Option<u64>,
    pub batch_input: Option<u64>,
    pub batch_output: Option<u64>,
    pub server_tool_calls: Option<u64>,
    pub input_semantics: CounterSemantics,
    pub reasoning_bundled: bool,
}

impl ProviderUsage {
    /// Normalize an OpenAI-compatible `usage` object. OpenAI prompt tokens
    /// include cached input, and completion tokens include reasoning tokens.
    /// Provider-specific write-window extensions are kept when present.
    pub fn from_openai_usage(value: &serde_json::Value) -> Self {
        let count = |object: &serde_json::Value, key: &str| {
            object.get(key).and_then(serde_json::Value::as_u64)
        };
        let prompt_details = value.get("prompt_tokens_details");
        let completion_details = value.get("completion_tokens_details");
        let cache_read = count(value, "cache_read_tokens")
            .filter(|count| *count > 0)
            .or_else(|| prompt_details.and_then(|d| count(d, "cached_tokens")))
            .or_else(|| count(value, "cache_read_tokens"));
        let cache_write_5m = count(value, "cache_write_5m_tokens");
        let cache_write_1h = count(value, "cache_write_1h_tokens");
        let aggregate_write = count(value, "cache_creation_tokens");
        let (cache_write_unclassified, cache_write_counts_inconsistent) =
            normalize_cache_writes(aggregate_write, cache_write_5m, cache_write_1h);
        Self {
            input: count(value, "prompt_tokens"),
            output: count(value, "completion_tokens"),
            cache_read,
            cache_write_5m,
            cache_write_1h,
            cache_write_unclassified,
            cache_write_counts_inconsistent,
            reasoning: completion_details.and_then(|d| count(d, "reasoning_tokens")),
            context_128k: count(value, "context_128k_tokens"),
            context_200k: count(value, "context_200k_tokens"),
            batch_input: count(value, "batch_input_tokens"),
            batch_output: count(value, "batch_output_tokens"),
            server_tool_calls: count(value, "server_tool_calls"),
            input_semantics: CounterSemantics::IncludesCache,
            reasoning_bundled: true,
        }
    }

    /// Normalize an Anthropic Messages `usage` object. Its `input_tokens`
    /// excludes cache reads and writes, so those counters are disjoint. When
    /// the provider reports only aggregate cache creation, preserve it as
    /// unclassified instead of guessing between the 5-minute and 1-hour rates.
    pub fn from_anthropic_usage(value: &serde_json::Value) -> Self {
        let count = |object: &serde_json::Value, key: &str| {
            object.get(key).and_then(serde_json::Value::as_u64)
        };
        let cache_creation = value.get("cache_creation");
        let cache_write_5m = cache_creation.and_then(|c| count(c, "ephemeral_5m_input_tokens"));
        let cache_write_1h = cache_creation.and_then(|c| count(c, "ephemeral_1h_input_tokens"));
        let aggregate_write = count(value, "cache_creation_input_tokens");
        let (cache_write_unclassified, cache_write_counts_inconsistent) =
            normalize_cache_writes(aggregate_write, cache_write_5m, cache_write_1h);
        Self {
            input: count(value, "input_tokens"),
            output: count(value, "output_tokens"),
            cache_read: count(value, "cache_read_input_tokens"),
            cache_write_5m,
            cache_write_1h,
            cache_write_unclassified,
            cache_write_counts_inconsistent,
            context_128k: count(value, "context_128k_tokens"),
            context_200k: count(value, "context_200k_tokens"),
            batch_input: count(value, "batch_input_tokens"),
            batch_output: count(value, "batch_output_tokens"),
            server_tool_calls: count(value, "server_tool_calls"),
            input_semantics: CounterSemantics::Disjoint,
            reasoning_bundled: true,
            ..Self::default()
        }
    }
}

fn normalize_cache_writes(
    aggregate: Option<u64>,
    write_5m: Option<u64>,
    write_1h: Option<u64>,
) -> (Option<u64>, bool) {
    let Some(aggregate) = aggregate else {
        return (None, false);
    };
    let Some(classified) = write_5m.unwrap_or(0).checked_add(write_1h.unwrap_or(0)) else {
        return (None, true);
    };
    match aggregate.checked_sub(classified) {
        Some(remainder) => ((remainder > 0).then_some(remainder), false),
        None => (None, true),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiptCostSource {
    ProviderActual,
    PriceBookEstimate,
    Unknown,
    Overflow,
}

/// Exact, historical cost receipt. Amounts are rounded half-up to the nearest
/// micro-USD after rational category costs are summed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionedCostReceipt {
    pub tariff_revision: String,
    pub effective_at_ms: i64,
    pub tariff_source: String,
    pub usage: ProviderUsage,
    pub list_micro_usd: Option<u128>,
    pub actual_micro_usd: Option<u128>,
    pub estimate_micro_usd: Option<u128>,
    pub local_billed_micro_usd: Option<u128>,
    pub cost_source: ReceiptCostSource,
}

fn add_cost_ratio((a, ad): (u128, u128), (b, bd): (u128, u128)) -> Option<(u128, u128)> {
    let gcd = num_gcd(ad, bd);
    let (am, bm) = (bd / gcd, ad / gcd);
    let n = a.checked_mul(am)?.checked_add(b.checked_mul(bm)?)?;
    let d = ad.checked_mul(am)?;
    let gcd = num_gcd(n, d);
    Some((n / gcd, d / gcd))
}

fn rounded_micro_usd((numerator, denominator): (u128, u128)) -> Option<u128> {
    if denominator == 0 {
        return None;
    }
    let quotient = numerator / denominator;
    let remainder = numerator % denominator;
    let half_up_threshold = denominator / 2 + denominator % 2;
    if remainder >= half_up_threshold {
        quotient.checked_add(1)
    } else {
        Some(quotient)
    }
}

fn multiply_ratio(
    (numerator, denominator): (u128, u128),
    (factor, divisor): (u128, u128),
) -> Option<(u128, u128)> {
    if denominator == 0 || divisor == 0 {
        return None;
    }
    let cancel_discount = num_gcd(factor, divisor);
    let factor = factor / cancel_discount;
    let divisor = divisor / cancel_discount;
    let cancel_num = num_gcd(numerator, divisor);
    let cancel_factor = num_gcd(factor, denominator);
    Some((
        (numerator / cancel_num).checked_mul(factor / cancel_factor)?,
        (denominator / cancel_factor).checked_mul(divisor / cancel_num)?,
    ))
}

/// Price a receipt with an immutable revision. `local_discount` is a rational
/// multiplier in [0, 1] applied only to the local billed amount; list and actual
/// provider amounts remain separate. Missing counters or rates keep estimates
/// unknown instead of displaying free usage.
pub fn versioned_receipt(
    tariff: &TariffRevision,
    usage: ProviderUsage,
    actual_micro_usd: Option<u128>,
    local_discount: (u128, u128),
    hard_budgetable: bool,
) -> VersionedCostReceipt {
    use TariffCategory::*;
    let counters = [
        (Input, usage.input),
        (Output, usage.output),
        (CacheRead, usage.cache_read),
        (CacheWrite5m, usage.cache_write_5m),
        (CacheWrite1h, usage.cache_write_1h),
        (Reasoning, usage.reasoning),
        (Context128k, usage.context_128k),
        (Context200k, usage.context_200k),
        (BatchInput, usage.batch_input),
        (BatchOutput, usage.batch_output),
        (ServerToolCall, usage.server_tool_calls),
    ];
    let cache_total = usage
        .cache_read
        .unwrap_or(0)
        .checked_add(usage.cache_write_5m.unwrap_or(0))
        .and_then(|v| v.checked_add(usage.cache_write_1h.unwrap_or(0)));
    let invalid_overlap = usage.input_semantics == CounterSemantics::IncludesCache
        && cache_total.is_none_or(|cache| usage.input.is_some_and(|input| cache > input));
    let mut list_n = 0u128;
    let mut list_d = 1u128;
    let mut missing = false;
    let mut overflow =
        invalid_overlap || local_discount.1 == 0 || local_discount.0 > local_discount.1;
    for (category, count) in counters {
        if category == Reasoning && usage.reasoning_bundled {
            continue;
        }
        let Some(count) = count else {
            // Without any tariff rates every category is potentially billable,
            // so an unreported counter leaves the estimate unknown; reported
            // zeros still price to an exact zero.
            if tariff.rate(category).is_some() || tariff.rates.is_empty() {
                missing = true;
            }
            continue;
        };
        let Some(rate) = tariff.rate(category) else {
            // A reported zero costs nothing whatever the rate would be; only a
            // nonzero count against an absent rate leaves the estimate unknown.
            if count > 0 {
                missing = true;
            }
            continue;
        };
        if rate.unit_denominator == 0 {
            overflow = true;
            continue;
        }
        let count = if category == Input && usage.input_semantics == CounterSemantics::IncludesCache
        {
            match cache_total.and_then(|cache| count.checked_sub(cache)) {
                Some(plain) => plain,
                None => {
                    overflow = true;
                    continue;
                }
            }
        } else {
            count
        };
        let Some(n) = (count as u128).checked_mul(rate.micro_usd_numerator) else {
            overflow = true;
            continue;
        };
        let Some((next_n, next_d)) =
            add_cost_ratio((list_n, list_d), (n, rate.unit_denominator as u128))
        else {
            overflow = true;
            continue;
        };
        list_n = next_n;
        list_d = next_d;
    }
    // Aggregate cache writes cannot be priced accurately against separate
    // window rates. Keep their presence as an unknown estimate.
    missing |= usage.cache_write_counts_inconsistent
        || usage
            .cache_write_unclassified
            .is_some_and(|count| count > 0);
    let local = if overflow || missing {
        None
    } else {
        multiply_ratio((list_n, list_d), local_discount).and_then(rounded_micro_usd)
    };
    // A failed local multiplication/rounding is arithmetic overflow, not an
    // unknown counter. Keep every derived amount unavailable in that case.
    if !overflow && !missing && local.is_none() {
        overflow = true;
    }
    let estimate = if overflow || missing {
        None
    } else {
        rounded_micro_usd((list_n, list_d))
    };
    let source = if overflow {
        ReceiptCostSource::Overflow
    } else if actual_micro_usd.is_some() {
        ReceiptCostSource::ProviderActual
    } else if estimate.is_some() {
        ReceiptCostSource::PriceBookEstimate
    } else {
        ReceiptCostSource::Unknown
    };
    // A lane marked hard-budgetable must have an explicit bounded input rate.
    // The lane is budgetable only when its fundamental input tariff is explicit;
    // finite integer numerator/denominator values bound the unit rate.
    let bounded = tariff
        .rate(Input)
        .is_some_and(|rate| rate.unit_denominator > 0);
    let estimate = if hard_budgetable && !bounded {
        None
    } else {
        estimate
    };
    let local = if hard_budgetable && !bounded {
        None
    } else {
        local
    };
    VersionedCostReceipt {
        tariff_revision: tariff.revision.clone(),
        effective_at_ms: tariff.effective_at_ms,
        tariff_source: tariff.source.clone(),
        usage,
        list_micro_usd: estimate,
        actual_micro_usd,
        estimate_micro_usd: estimate,
        local_billed_micro_usd: local,
        cost_source: if hard_budgetable && !bounded {
            ReceiptCostSource::Unknown
        } else {
            source
        },
    }
}

fn num_gcd(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a.max(1)
}

#[cfg(test)]
mod versioned_tests {
    use super::*;

    fn tariff(multiplier: u128, effective_at_ms: i64) -> TariffRevision {
        use TariffCategory::*;
        let rates = [
            (Input, 1),
            (Output, 2),
            (CacheRead, 1),
            (CacheWrite5m, 2),
            (CacheWrite1h, 3),
            (Reasoning, 2),
            (Context128k, 1),
            (Context200k, 2),
            (BatchInput, 1),
            (BatchOutput, 1),
            (ServerToolCall, 10),
        ]
        .into_iter()
        .map(|(category, micro_usd)| {
            (
                category,
                IntegerRate::new(micro_usd * multiplier, 1).unwrap(),
            )
        });
        TariffRevision::new(effective_at_ms, "invented-fixture", rates)
    }

    fn usage(input: u64, semantics: CounterSemantics) -> ProviderUsage {
        ProviderUsage {
            input: Some(input),
            output: Some(20),
            cache_read: Some(20),
            cache_write_5m: Some(10),
            cache_write_1h: Some(10),
            cache_write_unclassified: None,
            cache_write_counts_inconsistent: false,
            reasoning: Some(5),
            context_128k: Some(5),
            context_200k: Some(5),
            batch_input: Some(10),
            batch_output: Some(10),
            server_tool_calls: Some(1),
            input_semantics: semantics,
            reasoning_bundled: true,
        }
    }

    #[test]
    fn provider_shaped_overlapping_and_disjoint_receipts_both_total_210_micro_usd() {
        let book = tariff(1, 100);
        for counters in [
            usage(95, CounterSemantics::IncludesCache),
            usage(55, CounterSemantics::Disjoint),
        ] {
            let receipt = versioned_receipt(&book, counters, None, (1, 1), true);
            // 55 plain + 20 read + 20 five-minute write + 30 hourly write +
            // 40 output + 5 128k-context + 10 200k-context + 10 batch input + 10 batch output +
            // 10 server-tool fee. Five reasoning tokens are bundled in output.
            assert_eq!(receipt.estimate_micro_usd, Some(210));
            assert_eq!(receipt.list_micro_usd, Some(210));
            assert_eq!(receipt.local_billed_micro_usd, Some(210));
        }
    }

    #[test]
    fn provider_usage_normalizers_preserve_billable_semantics_and_reconcile_cost() {
        let openai = serde_json::json!({
            "prompt_tokens": 95,
            "completion_tokens": 20,
            "prompt_tokens_details": {"cached_tokens": 20},
            "completion_tokens_details": {"reasoning_tokens": 5},
            "cache_write_5m_tokens": 10,
            "cache_write_1h_tokens": 10,
            "context_128k_tokens": 5,
            "context_200k_tokens": 5,
            "batch_input_tokens": 10,
            "batch_output_tokens": 10,
            "server_tool_calls": 1
        });
        let anthropic = serde_json::json!({
            "input_tokens": 55,
            "output_tokens": 20,
            "cache_read_input_tokens": 20,
            "cache_creation": {
                "ephemeral_5m_input_tokens": 10,
                "ephemeral_1h_input_tokens": 10
            },
            "context_128k_tokens": 5,
            "context_200k_tokens": 5,
            "batch_input_tokens": 10,
            "batch_output_tokens": 10,
            "server_tool_calls": 1
        });
        let openai_usage = ProviderUsage::from_openai_usage(&openai);
        let anthropic_usage = ProviderUsage::from_anthropic_usage(&anthropic);
        assert_eq!(
            openai_usage.input_semantics,
            CounterSemantics::IncludesCache
        );
        assert_eq!(openai_usage.reasoning, Some(5));
        assert!(openai_usage.reasoning_bundled);
        assert_eq!(anthropic_usage.input_semantics, CounterSemantics::Disjoint);

        for usage in [openai_usage, anthropic_usage] {
            let priced = versioned_receipt(&tariff(1, 100), usage, None, (1, 1), true);
            assert_eq!(priced.estimate_micro_usd, Some(210));
        }
    }

    #[test]
    fn aggregate_cache_writes_stay_unknown_until_the_window_is_known() {
        let openai = ProviderUsage::from_openai_usage(&serde_json::json!({
            "prompt_tokens": 10,
            "completion_tokens": 1,
            "cache_creation_tokens": 4
        }));
        let anthropic = ProviderUsage::from_anthropic_usage(&serde_json::json!({
            "input_tokens": 10,
            "output_tokens": 1,
            "cache_creation_input_tokens": 4
        }));
        for usage in [openai, anthropic] {
            assert_eq!(usage.cache_write_unclassified, Some(4));
            let receipt = versioned_receipt(&tariff(1, 100), usage, None, (1, 1), false);
            assert_eq!(receipt.estimate_micro_usd, None);
            assert_eq!(receipt.local_billed_micro_usd, None);
            assert_eq!(receipt.cost_source, ReceiptCostSource::Unknown);
        }
    }

    #[test]
    fn aggregate_cache_writes_only_retain_the_unclassified_remainder() {
        let openai = ProviderUsage::from_openai_usage(&serde_json::json!({
            "cache_write_5m_tokens": 3,
            "cache_creation_tokens": 7
        }));
        let anthropic = ProviderUsage::from_anthropic_usage(&serde_json::json!({
            "cache_creation": {"ephemeral_5m_input_tokens": 3},
            "cache_creation_input_tokens": 7
        }));

        for usage in [openai, anthropic] {
            assert_eq!(usage.cache_write_5m, Some(3));
            assert_eq!(usage.cache_write_unclassified, Some(4));
            let receipt = versioned_receipt(&tariff(1, 100), usage, None, (1, 1), false);
            assert_eq!(receipt.estimate_micro_usd, None);
        }

        let fully_classified = ProviderUsage::from_openai_usage(&serde_json::json!({
            "cache_write_5m_tokens": 3,
            "cache_write_1h_tokens": 4,
            "cache_creation_tokens": 7
        }));
        assert_eq!(fully_classified.cache_write_unclassified, None);

        let inconsistent = ProviderUsage::from_anthropic_usage(&serde_json::json!({
            "cache_creation": {"ephemeral_5m_input_tokens": 8},
            "cache_creation_input_tokens": 7
        }));
        assert!(inconsistent.cache_write_counts_inconsistent);
        let receipt = versioned_receipt(&tariff(1, 100), inconsistent, None, (1, 1), false);
        assert_eq!(receipt.estimate_micro_usd, None);
    }

    #[test]
    fn price_book_revisions_keep_old_receipts_stable_and_separate_deal_cost() {
        let old = tariff(1, 100);
        let mut book = PriceBook::default();
        assert!(book.insert(old.clone()));
        let receipt = versioned_receipt(
            &old,
            usage(95, CounterSemantics::IncludesCache),
            Some(225),
            (1, 2),
            true,
        );
        assert_eq!(receipt.actual_micro_usd, Some(225));
        assert_eq!(receipt.estimate_micro_usd, Some(210));
        assert_eq!(receipt.local_billed_micro_usd, Some(105));
        let updated = tariff(2, 200);
        assert!(book.insert(updated.clone()));
        assert_ne!(old.revision(), updated.revision());
        assert_eq!(book.get(old.revision()).unwrap(), &old);
        assert_eq!(
            book.get(receipt.tariff_revision.as_str())
                .unwrap()
                .effective_at_ms(),
            100
        );
        assert_eq!(receipt.estimate_micro_usd, Some(210));
        let same_rates_new_window = TariffRevision::new(
            300,
            "invented-fixture",
            old.rates.iter().map(|(category, rate)| (*category, *rate)),
        );
        assert_ne!(old.revision(), same_rates_new_window.revision());
    }

    #[test]
    fn empty_tariff_does_not_price_unknown_usage_as_free() {
        let empty = TariffRevision::new(0, "no-rates", []);
        let receipt = versioned_receipt(&empty, ProviderUsage::default(), None, (1, 1), false);
        assert_eq!(receipt.estimate_micro_usd, None);
        assert_eq!(receipt.local_billed_micro_usd, None);
        assert_eq!(receipt.cost_source, ReceiptCostSource::Unknown);
    }

    #[test]
    fn empty_tariff_prices_explicit_zero_usage_as_zero() {
        let empty = TariffRevision::new(0, "no-rates", []);
        let zero_usage = ProviderUsage {
            input: Some(0),
            output: Some(0),
            cache_read: Some(0),
            cache_write_5m: Some(0),
            cache_write_1h: Some(0),
            reasoning: Some(0),
            context_128k: Some(0),
            context_200k: Some(0),
            batch_input: Some(0),
            batch_output: Some(0),
            server_tool_calls: Some(0),
            ..Default::default()
        };
        let receipt = versioned_receipt(&empty, zero_usage, None, (1, 1), false);
        assert_eq!(receipt.estimate_micro_usd, Some(0));
        assert_eq!(receipt.local_billed_micro_usd, Some(0));
        assert_eq!(receipt.cost_source, ReceiptCostSource::PriceBookEstimate);
    }

    #[test]
    fn reported_zero_counter_without_a_rate_does_not_make_the_estimate_unknown() {
        use TariffCategory::*;
        // Anthropic always reports `cache_read_input_tokens`, often as 0; a
        // tariff with no cache-read rate must still price the request.
        let plain = TariffRevision::new(
            0,
            "no-cache-rates",
            [
                (Input, IntegerRate::new(1, 1).unwrap()),
                (Output, IntegerRate::new(2, 1).unwrap()),
            ],
        );
        let usage = ProviderUsage::from_anthropic_usage(&serde_json::json!({
            "input_tokens": 10,
            "output_tokens": 5,
            "cache_read_input_tokens": 0,
            "cache_creation_input_tokens": 0
        }));
        let receipt = versioned_receipt(&plain, usage, None, (1, 1), true);
        assert_eq!(receipt.estimate_micro_usd, Some(20));
        assert_eq!(receipt.cost_source, ReceiptCostSource::PriceBookEstimate);

        // A nonzero count against the same missing rate stays unknown.
        let cached = ProviderUsage {
            cache_read: Some(3),
            ..usage
        };
        let receipt = versioned_receipt(&plain, cached, None, (1, 1), true);
        assert_eq!(receipt.estimate_micro_usd, None);
        assert_eq!(receipt.cost_source, ReceiptCostSource::Unknown);
    }

    #[test]
    fn rational_rounding_missing_counters_overflow_and_unbounded_lanes_are_explicit() {
        use TariffCategory::*;
        let half = TariffRevision::new(0, "rounding", [(Input, IntegerRate::new(1, 2).unwrap())]);
        let mut one = ProviderUsage {
            input: Some(1),
            ..Default::default()
        };
        assert_eq!(
            versioned_receipt(&half, one, None, (1, 1), false).estimate_micro_usd,
            Some(1)
        );
        assert_eq!(rounded_micro_usd((u128::MAX, 1)), Some(u128::MAX));
        assert_eq!(multiply_ratio((u128::MAX, 1), (1, u128::MAX)), Some((1, 1)));

        one.input = None;
        assert_eq!(
            versioned_receipt(&half, one, None, (1, 1), true).cost_source,
            ReceiptCostSource::Unknown
        );
        let invalid_overlap = ProviderUsage {
            input: Some(1),
            cache_read: Some(2),
            ..Default::default()
        };
        assert_eq!(
            versioned_receipt(&half, invalid_overlap, None, (1, 1), false).cost_source,
            ReceiptCostSource::Overflow
        );
        let output_only =
            TariffRevision::new(0, "unbounded", [(Output, IntegerRate::new(1, 1).unwrap())]);
        let output_usage = ProviderUsage {
            input: Some(0),
            output: Some(1),
            ..Default::default()
        };
        assert_eq!(
            versioned_receipt(&output_only, output_usage, None, (1, 1), true).estimate_micro_usd,
            None
        );

        let huge = TariffRevision::new(
            0,
            "overflow",
            [(Input, IntegerRate::new(u128::MAX, 1).unwrap())],
        );
        let huge_usage = ProviderUsage {
            input: Some(u64::MAX),
            ..Default::default()
        };
        assert_eq!(
            versioned_receipt(&huge, huge_usage, None, (1, 1), false).cost_source,
            ReceiptCostSource::Overflow
        );
        let invalid_rate = TariffRevision::new(
            0,
            "invalid-rate",
            [(
                Input,
                IntegerRate {
                    micro_usd_numerator: 1,
                    unit_denominator: 0,
                },
            )],
        );
        assert_eq!(
            versioned_receipt(&invalid_rate, huge_usage, None, (1, 1), false).cost_source,
            ReceiptCostSource::Overflow
        );
        let discount_overflow = versioned_receipt(
            &half,
            ProviderUsage {
                input: Some(1),
                ..Default::default()
            },
            None,
            // Odd numerator: nothing cancels against the half-rate denominator.
            (u128::MAX - 2, u128::MAX),
            false,
        );
        assert_eq!(discount_overflow.cost_source, ReceiptCostSource::Overflow);
        assert_eq!(discount_overflow.estimate_micro_usd, None);
        let absent = ProviderUsage::default();
        assert_eq!(
            versioned_receipt(&half, absent, None, (1, 1), false).estimate_micro_usd,
            None
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table() -> PriceTable {
        let mut t = PriceTable::new();
        t.add_subscription("codex");
        t.add_cost_bearing("openrouter");
        t.add_cost_bearing("kilo");
        t.set_price(
            "openrouter:deepseek/deepseek-v4-pro",
            PricePoint {
                input_usd_per_mtok: 0.27,
                output_usd_per_mtok: 1.1,
            },
        );
        t.set_price(
            "openrouter:deepseek/deepseek-v4-flash",
            PricePoint {
                input_usd_per_mtok: 0.05,
                output_usd_per_mtok: 0.2,
            },
        );
        t
    }

    #[test]
    fn subscription_lane_is_subscription() {
        let t = table();
        let (c, src) = cost_usd(
            &t,
            "codex",
            "gpt-5.5",
            Usage {
                prompt_tokens: 1000,
                completion_tokens: 1000,
                ..Default::default()
            },
            None,
        );
        assert_eq!(c, 0.0);
        assert_eq!(src, CostSource::Subscription);

        let (c, src) = cost_usd(&t, "codex", "gpt-5.5", Usage::default(), Some(0.5));
        assert_eq!((c, src), (0.0, CostSource::Subscription));
    }

    #[test]
    fn unpriced_non_subscription_lane_is_unknown() {
        let (cost, source) = cost_usd(
            &table(),
            "groq",
            "llama",
            Usage {
                prompt_tokens: 1000,
                completion_tokens: 1000,
                ..Default::default()
            },
            None,
        );
        assert_eq!((cost, source), (0.0, CostSource::Unknown));
    }

    #[test]
    fn unpriced_non_subscription_lane_prefers_header_cost() {
        let (cost, source) = cost_usd(&table(), "groq", "llama", Usage::default(), Some(0.07));
        assert_eq!((cost, source), (0.07, CostSource::Header));
    }

    #[test]
    fn unpriced_keyed_lane_is_unknown() {
        let (cost, source) = cost_usd(
            &table(),
            "groq#1",
            "llama",
            Usage {
                prompt_tokens: 1000,
                completion_tokens: 1000,
                ..Default::default()
            },
            None,
        );
        assert_eq!((cost, source), (0.0, CostSource::Unknown));
    }

    #[test]
    fn header_cost_preferred_for_paid_lane() {
        let t = table();
        let (c, src) = cost_usd(
            &t,
            "openrouter",
            "deepseek/deepseek-v4-pro",
            Usage::default(),
            Some(0.42),
        );
        assert_eq!(c, 0.42);
        assert_eq!(src, CostSource::Header);
    }

    #[test]
    fn estimate_from_table() {
        let t = table();
        // 1M input @ 0.27, 1M output @ 1.1 → 1.37 USD.
        let (c, src) = cost_usd(
            &t,
            "openrouter",
            "deepseek/deepseek-v4-pro",
            Usage {
                prompt_tokens: 1_000_000,
                completion_tokens: 1_000_000,
                ..Default::default()
            },
            None,
        );
        assert!((c - 1.37).abs() < 1e-9);
        assert_eq!(src, CostSource::Estimate);
    }

    #[test]
    fn paid_lane_with_no_usage_is_unknown() {
        let t = table();
        let (c, src) = cost_usd(
            &t,
            "kilo",
            "deepseek/deepseek-v4-pro",
            Usage::default(),
            None,
        );
        assert_eq!(c, 0.0);
        assert_eq!(src, CostSource::Unknown);
    }

    #[test]
    fn keyed_lane_uses_provider_base() {
        let t = table();
        // "openrouter#1" is a multi-key lane; provider_base strips the suffix.
        let (_, src) = cost_usd(
            &t,
            "openrouter#1",
            "deepseek/deepseek-v4-flash",
            Usage {
                prompt_tokens: 100,
                completion_tokens: 100,
                ..Default::default()
            },
            None,
        );
        assert_eq!(src, CostSource::Estimate);
    }

    #[test]
    fn usage_helpers_and_source_strings() {
        let u = Usage {
            prompt_tokens: 3,
            completion_tokens: 4,
            cache_read_tokens: 5,
            cache_creation_tokens: 6,
        };
        assert_eq!(u.total(), 7); // cache tokens excluded from billable base
        assert!(!u.is_empty());
        assert!(Usage::default().is_empty());
        // Cache tokens do not make a request "non-empty" for cost purposes.
        assert!(
            Usage {
                cache_read_tokens: 9,
                ..Default::default()
            }
            .is_empty()
        );
        assert_eq!(CostSource::Subscription.as_str(), "subscription");
        assert_eq!(CostSource::Header.as_str(), "header");
        assert_eq!(CostSource::Estimate.as_str(), "estimate");
        assert_eq!(CostSource::Unknown.as_str(), "unknown");
    }

    #[test]
    fn total_saturates_on_hostile_upstream_counts() {
        let u = Usage {
            prompt_tokens: u64::MAX,
            completion_tokens: 5,
            ..Default::default()
        };
        assert_eq!(u.total(), u64::MAX);
    }

    #[test]
    fn config_override_via_bare_model_key() {
        let mut t = PriceTable::new();
        t.add_cost_bearing("custom");
        t.set_price(
            "super-model",
            PricePoint {
                input_usd_per_mtok: 2.0,
                output_usd_per_mtok: 4.0,
            },
        );
        let (c, src) = cost_usd(
            &t,
            "custom",
            "super-model",
            Usage {
                prompt_tokens: 1_000_000,
                completion_tokens: 0,
                ..Default::default()
            },
            None,
        );
        assert!((c - 2.0).abs() < 1e-9);
        assert_eq!(src, CostSource::Estimate);
    }
}
