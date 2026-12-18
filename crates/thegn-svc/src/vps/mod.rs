//! Cheap-VPS execution backends (`[env.<name>.provider] provider = "hetzner"`,
//! DigitalOcean/Vultr to follow): provision a commodity VPS via the provider's
//! REST API, reach it over plain ssh, and run the standard provisioning
//! pipeline on it. Unlike Sprites there is **no suspend/checkpoint** — a
//! powered-off instance still bills — so the only free state is *destroyed*:
//! the warm-pool recycle path falls through to destroy (no `checkpoints` cap),
//! and the leak-safety ledger ([`registry`]) + label-scoped reaper make sure a
//! crash can't leave an instance billing forever.
//!
//! Module layout mirrors `provider.rs`: pure request shaping per provider
//! ([`hetzner`]), the ssh exec/files transport ([`ssh_shim`]), cloud-init
//! user-data ([`cloudinit`]), the instance ledger ([`registry`]), and the async
//! [`VpsProvider`] driving them.

pub mod cloudinit;
pub mod controller;
pub mod digitalocean;
pub mod hetzner;
pub mod registry;
pub mod ssh_shim;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use futures_util::future::BoxFuture;

use crate::provider::{ExecKind, FileEntry, ProviderFiles, RemoteProvider, SandboxHandle};
use thegn_core::remote::SshTarget;

/// The vendor-neutral instance labels every managed VPS carries. Hetzner sends
/// them as a native `key=value` label object; DigitalOcean (flat tags) encodes
/// and reconstructs them (see [`digitalocean::tags_from_labels`]). The reaper
/// scopes on [`HOST_KEY`], so both vendors must round-trip it. New resources
/// also carry [`CONTROLLER_KEY`] to distinguish the creating thegn root.
pub const MANAGED_KEY: &str = "managed-by";
pub const MANAGED_VAL: &str = "thegn";
pub const HOST_KEY: &str = "tg-host";
pub const CONTROLLER_KEY: &str = "tg-ctl";

pub(crate) const MAX_INVENTORY_PAGES: u32 = 50;
pub(crate) const MAX_INVENTORY_ROWS: usize = 10_000;
/// A single control response is capped by the shared HTTP client; cap the
/// decoded inventory aggregate as well so a long paginated pass stays bounded.
pub(crate) const MAX_INVENTORY_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const INVENTORY_BUDGET: Duration = Duration::from_secs(120);
const DESTROY_ATTEMPTS: u32 = 3;

/// One validated provider inventory page.
pub struct InventoryPage<T> {
    pub items: Vec<T>,
    pub has_next: bool,
    pub total: Option<u64>,
}

/// Why a provider inventory is only a prefix of the truth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartialReason {
    PageCap,
    RowCap,
    ByteCap,
    Budget,
    TotalMismatch,
    TotalChanged,
    EmptyPage,
    DuplicateId,
    DuplicateName,
}

impl PartialReason {
    /// The legacy refusal text (what `collect_pages` has always returned).
    pub fn message(self) -> &'static str {
        match self {
            PartialReason::PageCap => "inventory exceeds the page cap; refusing a partial list",
            PartialReason::RowCap => "inventory exceeds the row cap; refusing a partial list",
            PartialReason::ByteCap => "inventory exceeds the byte cap; refusing a partial list",
            PartialReason::Budget => {
                "inventory listing exceeded the 120 second budget; refusing a partial list"
            }
            PartialReason::TotalMismatch => "inventory total does not match collected rows",
            PartialReason::TotalChanged => "inventory total changed between pages",
            PartialReason::EmptyPage => "inventory contains an empty page before its end",
            PartialReason::DuplicateId => {
                "inventory contains a duplicate id; refusing a partial list"
            }
            PartialReason::DuplicateName => {
                "inventory contains a duplicate canonical name; refusing a partial list"
            }
        }
    }
}

impl fmt::Display for PartialReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            PartialReason::PageCap => "page cap",
            PartialReason::RowCap => "row cap",
            PartialReason::ByteCap => "byte cap",
            PartialReason::Budget => "budget",
            PartialReason::TotalMismatch => "total mismatch",
            PartialReason::TotalChanged => "total changed",
            PartialReason::EmptyPage => "empty middle page",
            PartialReason::DuplicateId => "duplicate id",
            PartialReason::DuplicateName => "duplicate canonical name",
        })
    }
}

/// A provider inventory with its completeness made explicit. Only `Complete`
/// may drive absence inference or deletion; `Partial` rows are diagnostics.
#[derive(Debug)]
pub enum Inventory<T> {
    Complete(Vec<T>),
    Partial {
        rows: Vec<T>,
        reason: PartialReason,
    },
    /// A fetch, parse or configuration error: nothing is known.
    Unknown(String),
    /// A typed error, such as auth expiry, that lifecycle callers must retain.
    UnknownError(anyhow::Error),
}

impl<T> Inventory<T> {
    pub fn is_complete(&self) -> bool {
        matches!(self, Inventory::Complete(_))
    }

    /// Map every row, keeping the completeness (and any reason) unchanged.
    pub fn map_rows<U>(self, f: impl FnMut(T) -> U) -> Inventory<U> {
        match self {
            Inventory::Complete(rows) => Inventory::Complete(rows.into_iter().map(f).collect()),
            Inventory::Partial { rows, reason } => Inventory::Partial {
                rows: rows.into_iter().map(f).collect(),
                reason,
            },
            Inventory::Unknown(reason) => Inventory::Unknown(reason),
            Inventory::UnknownError(error) => Inventory::UnknownError(error),
        }
    }

    /// Collapse to the legacy complete-or-error shape (same error strings).
    pub fn into_complete(self) -> Result<Vec<T>> {
        match self {
            Inventory::Complete(rows) => Ok(rows),
            Inventory::Partial { reason, .. } => Err(anyhow!(reason.message())),
            Inventory::Unknown(reason) => Err(anyhow!(reason)),
            Inventory::UnknownError(error) => Err(error),
        }
    }
}

enum InventoryStop {
    Partial(PartialReason),
    Unknown(String),
    UnknownError(anyhow::Error),
}

async fn collect_pages<'a, T, F, P, I>(fetch: F, parse: P, id_of: I) -> Result<Vec<T>>
where
    F: FnMut(u32) -> BoxFuture<'a, Result<serde_json::Value>>,
    P: Fn(&serde_json::Value, u32) -> Result<InventoryPage<T>>,
    I: Fn(&T) -> String,
{
    collect_inventory(fetch, parse, id_of).await.into_complete()
}

async fn collect_inventory<'a, T, F, P, I>(fetch: F, parse: P, id_of: I) -> Inventory<T>
where
    F: FnMut(u32) -> BoxFuture<'a, Result<serde_json::Value>>,
    P: Fn(&serde_json::Value, u32) -> Result<InventoryPage<T>>,
    I: Fn(&T) -> String,
{
    collect_inventory_with_budget(INVENTORY_BUDGET, fetch, parse, id_of).await
}

async fn collect_inventory_with_budget<'a, T, F, P, I>(
    budget: Duration,
    mut fetch: F,
    parse: P,
    id_of: I,
) -> Inventory<T>
where
    F: FnMut(u32) -> BoxFuture<'a, Result<serde_json::Value>>,
    P: Fn(&serde_json::Value, u32) -> Result<InventoryPage<T>>,
    I: Fn(&T) -> String,
{
    let mut all = Vec::new();
    let outcome = tokio::time::timeout(budget, async {
        let mut ids = HashSet::new();
        let mut page_number = 1_u32;
        let mut announced_total = None;
        let mut encoded_bytes = 0_usize;
        loop {
            if page_number > MAX_INVENTORY_PAGES {
                return Err(InventoryStop::Partial(PartialReason::PageCap));
            }
            let body = fetch(page_number).await.map_err(|error| {
                if crate::provider::is_provider_auth_expired(&error) {
                    InventoryStop::UnknownError(error)
                } else {
                    InventoryStop::Unknown(format!("{error:#}"))
                }
            })?;
            let page_bytes = serde_json::to_vec(&body)
                .map_err(|error| InventoryStop::Unknown(format!("encode inventory page: {error}")))?
                .len();
            if page_bytes > MAX_INVENTORY_BYTES.saturating_sub(encoded_bytes) {
                return Err(InventoryStop::Partial(PartialReason::ByteCap));
            }
            encoded_bytes += page_bytes;
            let page =
                parse(&body, page_number).map_err(|e| InventoryStop::Unknown(format!("{e:#}")))?;
            if let Some(total) = page.total {
                if announced_total.is_some_and(|previous| previous != total) {
                    return Err(InventoryStop::Partial(PartialReason::TotalChanged));
                }
                announced_total = Some(total);
            }
            if page.has_next && page.items.is_empty() {
                return Err(InventoryStop::Partial(PartialReason::EmptyPage));
            }
            if all.len().saturating_add(page.items.len()) > MAX_INVENTORY_ROWS {
                return Err(InventoryStop::Partial(PartialReason::RowCap));
            }
            for item in page.items {
                if !ids.insert(id_of(&item)) {
                    return Err(InventoryStop::Partial(PartialReason::DuplicateId));
                }
                all.push(item);
            }
            if !page.has_next {
                if let Some(total) = announced_total
                    && u64::try_from(all.len()).ok() != Some(total)
                {
                    return Err(InventoryStop::Partial(PartialReason::TotalMismatch));
                }
                return Ok(());
            }
            page_number += 1;
        }
    })
    .await;
    match outcome {
        Ok(Ok(())) => Inventory::Complete(all),
        Ok(Err(InventoryStop::Partial(reason))) => Inventory::Partial { rows: all, reason },
        Ok(Err(InventoryStop::Unknown(reason))) => Inventory::Unknown(reason),
        Ok(Err(InventoryStop::UnknownError(error))) => Inventory::UnknownError(error),
        Err(_) => Inventory::Partial {
            rows: all,
            reason: PartialReason::Budget,
        },
    }
}

fn matching_ssh_key(keys: Vec<(i64, String)>, pubkey: &str) -> Option<i64> {
    keys.into_iter()
        .find(|(_, key)| same_pubkey(key, pubkey))
        .map(|(id, _)| id)
}

/// A provider name is the key used by lifecycle and ledger operations. Keep
/// the inventory non-authoritative if two immutable provider IDs claim the
/// same canonical name.
#[cfg(test)]
fn reject_duplicate_names(inventory: Inventory<VpsInstance>) -> Inventory<VpsInstance> {
    let Inventory::Complete(rows) = inventory else {
        return inventory;
    };
    let mut names = HashSet::with_capacity(rows.len());
    if rows
        .iter()
        .any(|server| !names.insert(server.name.trim().to_ascii_lowercase()))
    {
        Inventory::Partial {
            rows,
            reason: PartialReason::DuplicateName,
        }
    } else {
        Inventory::Complete(rows)
    }
}

fn reject_duplicate_names_in_scope(
    inventory: Inventory<VpsInstance>,
    controller: &str,
) -> Inventory<VpsInstance> {
    let Inventory::Complete(rows) = inventory else {
        return inventory;
    };
    let mut names = HashSet::with_capacity(rows.len());
    if rows.iter().any(|server| {
        server.labels.get(CONTROLLER_KEY).map(String::as_str) == Some(controller)
            && !names.insert(server.name.trim().to_ascii_lowercase())
    }) {
        Inventory::Partial {
            rows,
            reason: PartialReason::DuplicateName,
        }
    } else {
        Inventory::Complete(rows)
    }
}

/// Which VPS vendor an env targets. One enum arm per implemented adapter; each
/// pairs with a pure shaping module ([`hetzner`], [`digitalocean`]) reached via
/// `VpsKind::shaper` so the async driver holds no vendor `match`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VpsKind {
    Hetzner,
    DigitalOcean,
}

impl VpsKind {
    pub fn parse(name: &str) -> Option<Self> {
        Self::from_kind(thegn_core::config::EnvProviderKind::of(name))
    }

    /// The VPS adapter for a provider kind, if it is one.
    pub fn from_kind(kind: thegn_core::config::EnvProviderKind) -> Option<Self> {
        use thegn_core::config::EnvProviderKind as K;
        match kind {
            K::Hetzner => Some(VpsKind::Hetzner),
            K::DigitalOcean => Some(VpsKind::DigitalOcean),
            _ => None,
        }
    }

    /// The config provider kind this adapter implements (inverse of
    /// [`Self::from_kind`]).
    pub fn env_kind(self) -> thegn_core::config::EnvProviderKind {
        use thegn_core::config::EnvProviderKind as K;
        match self {
            VpsKind::Hetzner => K::Hetzner,
            VpsKind::DigitalOcean => K::DigitalOcean,
        }
    }

    pub fn api_base_default(self) -> &'static str {
        match self {
            VpsKind::Hetzner => hetzner::DEFAULT_API_BASE,
            VpsKind::DigitalOcean => digitalocean::DEFAULT_API_BASE,
        }
    }

    pub fn token_env_default(self) -> &'static str {
        match self {
            VpsKind::Hetzner => hetzner::DEFAULT_TOKEN_ENV,
            VpsKind::DigitalOcean => digitalocean::DEFAULT_TOKEN_ENV,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            VpsKind::Hetzner => "hetzner",
            VpsKind::DigitalOcean => "digitalocean",
        }
    }

    /// The pure request/response shaper for this vendor.
    pub(crate) fn shaper(self) -> &'static dyn VpsShaper {
        match self {
            VpsKind::Hetzner => &HETZNER_SHAPER,
            VpsKind::DigitalOcean => &DIGITALOCEAN_SHAPER,
        }
    }
}

/// Whether `name` names a VPS provider kind (delegates to the one vocabulary,
/// `thegn_core::config::EnvProviderKind`).
pub fn is_vps_provider(name: &str) -> bool {
    VpsKind::parse(name).is_some()
}

/// Whether two OpenSSH public-key lines carry the same key material (compare
/// `type + blob`, ignoring the trailing comment — a registered key's comment
/// rarely matches ours). Vendor-neutral; used by `VpsProvider::ensure_ssh_key`.
pub fn same_pubkey(a: &str, b: &str) -> bool {
    let core = |s: &str| {
        let mut it = s.split_whitespace();
        match (it.next(), it.next()) {
            (Some(t), Some(b)) => Some((t.to_string(), b.to_string())),
            _ => None,
        }
    };
    match (core(a), core(b)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

/// Per-vendor **pure** request/response shaping (URLs, bodies, parsers) — one
/// impl per [`VpsKind`], reached via `VpsKind::shaper`. The async
/// [`VpsProvider`] calls only through this trait, so a new vendor is a new
/// module + a new arm, never a new `match` in the driver.
pub(crate) trait VpsShaper: Sync {
    fn default_region(&self) -> &'static str;
    fn default_size(&self) -> &'static str;
    fn default_image(&self) -> &'static str;

    fn servers_url(&self, base: &str) -> String;
    fn server_url(&self, base: &str, id: &str) -> String;
    fn list_page_url(&self, base: &str, page: u32) -> String;
    fn ssh_keys_url(&self, base: &str) -> String;
    fn ssh_keys_page_url(&self, base: &str, page: u32) -> String;
    /// The endpoint + body for a graceful power-off (pre-snapshot quiesce).
    fn shutdown_url(&self, base: &str, id: &str) -> String;
    fn shutdown_body(&self) -> serde_json::Value;
    /// `Some(false)` means the provider explicitly reports stopped; malformed,
    /// missing, and transitional states remain unknown.
    fn parse_power_state(&self, v: &serde_json::Value) -> Option<bool>;

    #[allow(clippy::too_many_arguments)]
    fn create_body(
        &self,
        name: &str,
        size: &str,
        image: &str,
        region: &str,
        ssh_key_ids: &[i64],
        user_data: &str,
        labels: &BTreeMap<String, String>,
    ) -> serde_json::Value;
    fn ssh_key_body(&self, name: &str, pubkey: &str) -> serde_json::Value;

    fn parse_create(&self, v: &serde_json::Value) -> Option<VpsInstance>;
    fn parse_get(&self, v: &serde_json::Value) -> Option<VpsInstance>;
    fn parse_server_page(
        &self,
        v: &serde_json::Value,
        page: u32,
    ) -> Result<InventoryPage<VpsInstance>>;
    fn parse_ssh_key_page(
        &self,
        v: &serde_json::Value,
        page: u32,
    ) -> Result<InventoryPage<(i64, String)>>;
    fn parse_ssh_key_created(&self, v: &serde_json::Value) -> Option<i64>;
}

struct HetznerShaper;
static HETZNER_SHAPER: HetznerShaper = HetznerShaper;

impl VpsShaper for HetznerShaper {
    fn default_region(&self) -> &'static str {
        hetzner::DEFAULT_LOCATION
    }
    fn default_size(&self) -> &'static str {
        hetzner::DEFAULT_SERVER_TYPE
    }
    fn default_image(&self) -> &'static str {
        hetzner::DEFAULT_IMAGE
    }
    fn servers_url(&self, base: &str) -> String {
        hetzner::servers_url(base)
    }
    fn server_url(&self, base: &str, id: &str) -> String {
        hetzner::server_url(base, id)
    }
    fn list_page_url(&self, base: &str, page: u32) -> String {
        hetzner::list_page_url(base, page)
    }
    fn ssh_keys_url(&self, base: &str) -> String {
        hetzner::ssh_keys_url(base)
    }
    fn ssh_keys_page_url(&self, base: &str, page: u32) -> String {
        hetzner::ssh_keys_page_url(base, page)
    }
    fn shutdown_url(&self, base: &str, id: &str) -> String {
        hetzner::shutdown_url(base, id)
    }
    fn shutdown_body(&self) -> serde_json::Value {
        serde_json::json!({})
    }
    fn parse_power_state(&self, v: &serde_json::Value) -> Option<bool> {
        hetzner::parse_power_state(v)
    }
    fn create_body(
        &self,
        name: &str,
        size: &str,
        image: &str,
        region: &str,
        ssh_key_ids: &[i64],
        user_data: &str,
        labels: &BTreeMap<String, String>,
    ) -> serde_json::Value {
        hetzner::create_body(name, size, image, region, ssh_key_ids, user_data, labels)
    }
    fn ssh_key_body(&self, name: &str, pubkey: &str) -> serde_json::Value {
        hetzner::ssh_key_body(name, pubkey)
    }
    fn parse_create(&self, v: &serde_json::Value) -> Option<VpsInstance> {
        hetzner::parse_create(v)
    }
    fn parse_get(&self, v: &serde_json::Value) -> Option<VpsInstance> {
        hetzner::parse_get(v)
    }
    fn parse_server_page(
        &self,
        v: &serde_json::Value,
        page: u32,
    ) -> Result<InventoryPage<VpsInstance>> {
        hetzner::parse_server_page(v, page)
    }
    fn parse_ssh_key_page(
        &self,
        v: &serde_json::Value,
        page: u32,
    ) -> Result<InventoryPage<(i64, String)>> {
        hetzner::parse_ssh_key_page(v, page)
    }
    fn parse_ssh_key_created(&self, v: &serde_json::Value) -> Option<i64> {
        hetzner::parse_ssh_key_created(v)
    }
}

struct DigitalOceanShaper;
static DIGITALOCEAN_SHAPER: DigitalOceanShaper = DigitalOceanShaper;

impl VpsShaper for DigitalOceanShaper {
    fn default_region(&self) -> &'static str {
        digitalocean::DEFAULT_REGION
    }
    fn default_size(&self) -> &'static str {
        digitalocean::DEFAULT_SIZE
    }
    fn default_image(&self) -> &'static str {
        digitalocean::DEFAULT_IMAGE
    }
    fn servers_url(&self, base: &str) -> String {
        digitalocean::droplets_url(base)
    }
    fn server_url(&self, base: &str, id: &str) -> String {
        digitalocean::droplet_url(base, id)
    }
    fn list_page_url(&self, base: &str, page: u32) -> String {
        digitalocean::list_page_url(base, page)
    }
    fn ssh_keys_url(&self, base: &str) -> String {
        digitalocean::ssh_keys_url(base)
    }
    fn ssh_keys_page_url(&self, base: &str, page: u32) -> String {
        digitalocean::ssh_keys_page_url(base, page)
    }
    fn shutdown_url(&self, base: &str, id: &str) -> String {
        digitalocean::droplet_actions_url(base, id)
    }
    fn shutdown_body(&self) -> serde_json::Value {
        digitalocean::shutdown_body()
    }
    fn parse_power_state(&self, v: &serde_json::Value) -> Option<bool> {
        digitalocean::parse_power_state(v)
    }
    fn create_body(
        &self,
        name: &str,
        size: &str,
        image: &str,
        region: &str,
        ssh_key_ids: &[i64],
        user_data: &str,
        labels: &BTreeMap<String, String>,
    ) -> serde_json::Value {
        digitalocean::create_body(name, size, image, region, ssh_key_ids, user_data, labels)
    }
    fn ssh_key_body(&self, name: &str, pubkey: &str) -> serde_json::Value {
        digitalocean::ssh_key_body(name, pubkey)
    }
    fn parse_create(&self, v: &serde_json::Value) -> Option<VpsInstance> {
        digitalocean::parse_droplet_envelope(v)
    }
    fn parse_get(&self, v: &serde_json::Value) -> Option<VpsInstance> {
        digitalocean::parse_droplet_envelope(v)
    }
    fn parse_server_page(
        &self,
        v: &serde_json::Value,
        page: u32,
    ) -> Result<InventoryPage<VpsInstance>> {
        digitalocean::parse_server_page(v, page)
    }
    fn parse_ssh_key_page(
        &self,
        v: &serde_json::Value,
        page: u32,
    ) -> Result<InventoryPage<(i64, String)>> {
        digitalocean::parse_ssh_key_page(v, page)
    }
    fn parse_ssh_key_created(&self, v: &serde_json::Value) -> Option<i64> {
        digitalocean::parse_ssh_key_created(v)
    }
}

/// A stable, short label identifying THIS host, attached to every instance as
/// the `tg-host` label so two thegn hosts sharing one cloud account never
/// reap each other's sandboxes. Machine-id hash, hostname fallback.
pub fn host_label() -> String {
    let seed = std::fs::read_to_string("/etc/machine-id")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_else(|| "unknown-host".to_string());
    thegn_core::util::short_hash(&seed, 10)
}

/// One provider instance as parsed from the vendor API.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VpsInstance {
    /// The vendor's instance id (numeric for Hetzner, stringified).
    pub id: String,
    pub name: String,
    pub ip: Option<String>,
    pub running: bool,
    /// Creation time (unix seconds) — the reaper's age input.
    pub created: Option<i64>,
    pub labels: BTreeMap<String, String>,
    /// The vendor size slug (Hetzner `server_type.name`, DigitalOcean
    /// `size_slug`) — the `thegn fleet` price key. `None` when absent.
    pub size: Option<String>,
    /// The vendor region (Hetzner `datacenter.location.name`, DigitalOcean
    /// `region.slug`). `None` when absent.
    pub region: Option<String>,
}

/// Map a typed VPS listing onto the `thegn fleet` report. The row id is the
/// instance **name** (the thegn sandbox id [`RemoteProvider::list`] returns);
/// `name` carries the vendor id. `Unknown` is an error: nothing is known.
pub(crate) fn vps_inventory_report(
    inventory: Inventory<VpsInstance>,
) -> Result<crate::provider::InventoryReport> {
    crate::provider::InventoryReport::from_inventory(inventory.map_rows(|inst| {
        crate::provider::SandboxInfo {
            id: inst.name,
            name: Some(inst.id),
            state: Some(if inst.running { "running" } else { "off" }.to_string()),
            size: inst.size,
            region: inst.region,
            created_at_ms: inst.created.and_then(|secs| secs.checked_mul(1000)),
        }
    }))
}

/// Everything needed to drive one named instance (resolved host-side from
/// `[env.<name>.provider]` + the managed keypair).
#[derive(Clone)]
pub struct VpsSpec {
    pub kind: VpsKind,
    /// API base (empty ⇒ the kind's default).
    pub api_base: String,
    /// The resolved API token.
    pub token: String,
    /// The instance name to manage (the resolved sandbox id).
    pub name: String,
    /// Vendor region/location (empty ⇒ kind default).
    pub region: String,
    /// Vendor size/plan/server-type (empty ⇒ kind default).
    pub size: String,
    /// Image name or `snapshot:<id>` (empty ⇒ kind default stock image).
    pub image: String,
    /// Hard cap on concurrently-managed instances (0 ⇒ default 5) — the
    /// spend guardrail enforced at create.
    pub max_instances: u32,
    /// Ceiling on instance lifetime in seconds (0 ⇒ off) — the reaper enforces
    /// it from the instance's created timestamp.
    pub max_lifetime_secs: u64,
    /// Managed private key path + its OpenSSH public line (injected at create).
    pub key_path: PathBuf,
    pub pubkey: String,
    /// Test hook: skip the reachability wait after create (mock servers can't
    /// answer ssh). Never set outside tests.
    #[doc(hidden)]
    pub skip_ready_wait: bool,
}

impl fmt::Debug for VpsSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VpsSpec")
            .field("kind", &self.kind)
            .field("name", &"<redacted>")
            .field("region", &"<redacted>")
            .field("size", &"<redacted>")
            .field("image", &"<redacted>")
            .field("api_base", &"<redacted>")
            .field("max_instances", &self.max_instances)
            .field("max_lifetime_secs", &self.max_lifetime_secs)
            .field("key_path", &"<redacted>")
            .field("pubkey", &"<redacted>")
            .field("skip_ready_wait", &self.skip_ready_wait)
            .finish()
    }
}

impl VpsSpec {
    fn api_base(&self) -> String {
        let b = self.api_base.trim().trim_end_matches('/');
        if b.is_empty() {
            self.kind.api_base_default().to_string()
        } else {
            b.to_string()
        }
    }

    fn validated_api_base(&self) -> Result<String> {
        crate::provider::validate_api_base(&self.api_base())
    }

    fn max_instances(&self) -> usize {
        if self.max_instances == 0 {
            5
        } else {
            self.max_instances as usize
        }
    }

    /// Admit every local create input through the shared core grammar and
    /// resolve the vendor defaults for absent optional fields. This runs before
    /// any ledger read/write, SSH-key lookup/registration, or server request.
    fn admit_resolved(&self, labels: &BTreeMap<String, String>) -> Result<ResolvedVpsSpec> {
        self.validated_api_base()?;
        let key_path = self
            .key_path
            .to_str()
            .ok_or_else(|| anyhow!("vps: managed key path is not valid UTF-8"))?;
        if key_path.is_empty() || key_path.len() > 4_096 || key_path.chars().any(char::is_control) {
            return Err(anyhow!("vps: managed key path is invalid"));
        }
        let admitted =
            thegn_core::provider_admission::admit_vps(thegn_core::provider_admission::VpsInput {
                kind: self.kind.as_str(),
                api_base: &self.api_base,
                name: Some(&self.name),
                region: &self.region,
                size: &self.size,
                image: &self.image,
                max_instances: self.max_instances,
                max_lifetime_secs: self.max_lifetime_secs,
                pubkey: Some(&self.pubkey),
                metadata: Some(labels),
            })
            .map_err(|error| anyhow!("vps: provider spec refused: {error}"))?;
        let shaper = self.kind.shaper();
        Ok(ResolvedVpsSpec {
            region: admitted
                .region
                .unwrap_or_else(|| shaper.default_region().to_owned()),
            size: admitted
                .size
                .unwrap_or_else(|| shaper.default_size().to_owned()),
            image: admitted.image.resolve(shaper.default_image()).to_owned(),
            is_snapshot: admitted.image.is_snapshot(),
        })
    }
}

/// Admitted create inputs with the vendor defaults filled in. A baked snapshot
/// (`is_snapshot`) skips the cloud-init prereq installs.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedVpsSpec {
    region: String,
    size: String,
    image: String,
    is_snapshot: bool,
}

/// The remote user provisioning + attach run as. Stock cloud images boot with
/// root + the injected key; the pipeline resolves `$HOME` dynamically.
pub const VPS_USER: &str = "root";

/// The async driver: REST lifecycle + ssh exec/files for one named instance.
pub struct VpsProvider {
    spec: VpsSpec,
    client: reqwest::Client,
    owner: Option<String>,
    credential_ref: Option<String>,
    /// Resolved public IPs keyed by the complete scoped registry identity.
    ips: Mutex<HashMap<String, String>>,
    resolve_epochs: Arc<Mutex<HashMap<String, u64>>>,
}

impl VpsProvider {
    async fn scoped_key(
        &self,
        name: &str,
        controller_id: Option<String>,
    ) -> Result<registry::ScopedKey> {
        let controller = match controller_id {
            Some(controller) => controller,
            None => tokio::task::spawn_blocking(controller::controller_id)
                .await
                .context("vps: controller id worker failed")??,
        };
        let base = self.spec.validated_api_base()?;
        let authority = crate::provider::authority_key(&base)?;
        let account = self.account()?;
        registry::ScopedKey::new(
            self.spec.kind.as_str(),
            &authority,
            &account,
            &controller,
            name,
        )
    }

    async fn read_scoped_with_legacy_migration(
        &self,
        key: &registry::ScopedKey,
    ) -> Result<Option<registry::ScopedRecord>> {
        let name = key.name().to_owned();
        let legacy = off_runtime("scoped VPS legacy lookup", move || {
            let directory = registry::dir();
            registry::read_checked_at(&directory, &name)
        })
        .await?;
        let scoped = {
            let key = key.clone();
            off_runtime("scoped VPS lookup", move || {
                let directory = registry::dir();
                registry::read_scoped_at(&directory, &key)
            })
            .await?
        };
        if scoped.is_some() || legacy.is_none() {
            return Ok(scoped);
        }
        let Some(legacy) = legacy else {
            return Ok(None);
        };
        if legacy.provider != key.provider()
            || (!legacy.account.is_empty() && legacy.account != key.account())
        {
            return Ok(None);
        }
        anyhow::ensure!(
            legacy.account == key.account(),
            "vps: legacy ledger row does not prove this provider account; preserving it"
        );
        anyhow::ensure!(
            !legacy.instance_id.is_empty(),
            "vps: legacy ledger row has no immutable resource id; preserving it"
        );
        let instance = self
            .list_detailed_priority()
            .await?
            .into_iter()
            .find(|instance| {
                instance.name == key.name()
                    && instance.id == legacy.instance_id
                    && instance.labels.get(CONTROLLER_KEY).map(String::as_str)
                        == Some(key.controller())
            })
            .ok_or_else(|| anyhow!("vps: legacy row lacks live identity proof; preserving it"))?;
        let proof = registry::LegacyMigrationProof {
            key: key.clone(),
            snapshot: legacy,
            resource_id: instance.id,
        };
        let key = key.clone();
        off_runtime("scoped VPS legacy migration", move || {
            let directory = registry::dir();
            registry::migrate_legacy_scoped_at(&directory, &key, &proof)
        })
        .await
        .map(Some)
    }

    pub(crate) async fn check_scoped_owner(&self, name: &str) -> Result<()> {
        let key = self.scoped_key(name, None).await?;
        if let Some(row) = self.read_scoped_with_legacy_migration(&key).await?
            && !row.record.owner.is_empty()
            && self.owner.as_deref() != Some(row.record.owner.as_str())
        {
            anyhow::bail!(registry::ReserveError::OwnedByOther {
                name: name.to_owned(),
            });
        }
        Ok(())
    }

    pub(crate) async fn find_scoped_instance(&self, name: &str) -> Result<Option<VpsInstance>> {
        let key = self.scoped_key(name, None).await?;
        Ok(self.list_detailed().await?.into_iter().find(|instance| {
            instance.name == name
                && instance.labels.get(CONTROLLER_KEY).map(String::as_str) == Some(key.controller())
        }))
    }

    pub fn new(spec: VpsSpec) -> Self {
        VpsProvider {
            spec,
            client: crate::provider::provider_http_client(),
            owner: None,
            credential_ref: None,
            ips: Mutex::new(HashMap::new()),
            resolve_epochs: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn resolve_epoch(&self, name: &str) -> u64 {
        *self
            .resolve_epochs
            .lock()
            .unwrap()
            .entry(name.to_string())
            .or_default()
    }

    fn invalidate_resolves(&self, name: &str) {
        let mut epochs = self.resolve_epochs.lock().unwrap();
        let epoch = epochs.entry(name.to_string()).or_default();
        *epoch = epoch.wrapping_add(1);
    }

    /// Forget a destroyed instance's cached address and fence resolves that
    /// started before the destroy. The ledger row is retired separately, by
    /// compare-and-remove against the row destroy observed.
    fn forget_resolved(&self, name: &str, cache_key: &str) {
        self.invalidate_resolves(name);
        self.ips.lock().unwrap().remove(cache_key);
    }

    pub fn spec(&self) -> &VpsSpec {
        &self.spec
    }

    #[must_use]
    pub fn with_owner(mut self, owner: String) -> Self {
        self.owner = Some(owner);
        self
    }

    pub fn owner(&self) -> Option<&str> {
        self.owner.as_deref()
    }

    #[must_use]
    pub fn with_credential_ref(mut self, credential_ref: &str) -> Self {
        self.credential_ref = Some(credential_ref.to_owned());
        self
    }

    pub fn account(&self) -> Result<String> {
        let Some(credential_ref) = self.credential_ref.as_deref() else {
            return Ok(String::new());
        };
        let authority = crate::provider::authority_key(&self.spec.validated_api_base()?)?;
        Ok(registry::account_fingerprint(
            self.spec.kind.as_str(),
            &authority,
            credential_ref,
        ))
    }

    fn shaper(&self) -> &'static dyn VpsShaper {
        self.spec.kind.shaper()
    }

    fn labels(&self) -> BTreeMap<String, String> {
        let mut l = BTreeMap::new();
        l.insert(MANAGED_KEY.into(), MANAGED_VAL.into());
        l.insert(HOST_KEY.into(), host_label());
        l
    }

    async fn get_json(&self, url: &str) -> Result<serde_json::Value> {
        self.get_json_timeout(url, crate::provider::CONTROL_TIMEOUT)
            .await
    }

    async fn get_json_priority(&self, url: &str) -> Result<serde_json::Value> {
        self.get_json_timeout_priority(url, crate::provider::CONTROL_TIMEOUT)
            .await
    }

    async fn get_json_timeout(
        &self,
        url: &str,
        timeout: std::time::Duration,
    ) -> Result<serde_json::Value> {
        self.get_json_timeout_with_priority(url, timeout, false)
            .await
    }

    async fn get_json_timeout_priority(
        &self,
        url: &str,
        timeout: std::time::Duration,
    ) -> Result<serde_json::Value> {
        self.get_json_timeout_with_priority(url, timeout, true)
            .await
    }

    async fn get_json_timeout_with_priority(
        &self,
        url: &str,
        timeout: std::time::Duration,
        priority: bool,
    ) -> Result<serde_json::Value> {
        let base = self.spec.validated_api_base()?;
        let authority = crate::provider::authority_key(&base)?;
        let _permit = if priority {
            crate::provider::CONTROL_GATE
                .acquire_priority(&authority)
                .await?
        } else {
            crate::provider::CONTROL_GATE.acquire(&authority).await?
        };
        let resp = self
            .client
            .get(url)
            .bearer_auth(&self.spec.token)
            .timeout(timeout)
            .send()
            .await
            .map_err(|error| crate::provider::redacted_transport_error("vps", "GET", &error))?;
        let status = resp.status();
        if !status.is_success() {
            // The remote error body is neither read nor echoed.
            return Err(crate::provider::lifecycle_status_error(
                "vps", "GET", status,
            ));
        }
        crate::provider::response_json(resp, "vps", "GET").await
    }

    async fn post_json(&self, url: &str, body: &serde_json::Value) -> Result<serde_json::Value> {
        self.post_json_timeout(url, body, crate::provider::CONTROL_TIMEOUT)
            .await
    }

    async fn post_json_timeout(
        &self,
        url: &str,
        body: &serde_json::Value,
        timeout: std::time::Duration,
    ) -> Result<serde_json::Value> {
        let base = self.spec.validated_api_base()?;
        let authority = crate::provider::authority_key(&base)?;
        let _permit = crate::provider::CONTROL_GATE.acquire(&authority).await?;
        let resp = self
            .client
            .post(url)
            .bearer_auth(&self.spec.token)
            .json(body)
            .timeout(timeout)
            .send()
            .await
            .map_err(|error| crate::provider::redacted_transport_error("vps", "POST", &error))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(crate::provider::lifecycle_status_error(
                "vps", "POST", status,
            ));
        }
        crate::provider::response_json(resp, "vps", "POST").await
    }

    /// All thegn-managed instances (label-filtered server-side), with
    /// ips/creation times — complete or Err, for the reaper's view.
    async fn list_detailed_with(&self, priority: bool) -> Result<Vec<VpsInstance>> {
        self.list_detailed_inventory(priority).await.into_complete()
    }

    /// Typed view of the managed-instance listing: complete, a labelled
    /// partial prefix, or unknown. Only `Complete` may drive reaping.
    pub async fn list_detailed_inventory(&self, priority: bool) -> Inventory<VpsInstance> {
        let base = match self.spec.validated_api_base() {
            Ok(base) => base,
            Err(error) => return Inventory::Unknown(format!("{error:#}")),
        };
        let base = base.as_str();
        let shaper = self.shaper();
        let inventory = collect_inventory(
            move |page| {
                Box::pin(async move {
                    let url = shaper.list_page_url(base, page);
                    if priority {
                        self.get_json_priority(&url).await
                    } else {
                        self.get_json(&url).await
                    }
                })
            },
            |body, page| shaper.parse_server_page(body, page),
            |server: &VpsInstance| server.id.clone(),
        )
        .await;
        let controller = match tokio::task::spawn_blocking(controller::controller_id).await {
            Ok(Ok(id)) => id,
            Ok(Err(error)) => return Inventory::Unknown(format!("{error:#}")),
            Err(error) => {
                return Inventory::Unknown(format!("controller id worker failed: {error}"));
            }
        };
        reject_duplicate_names_in_scope(inventory, &controller)
    }

    pub async fn list_detailed(&self) -> Result<Vec<VpsInstance>> {
        self.list_detailed_with(false).await
    }

    /// The typed `thegn fleet` inventory (mapped by `vps_inventory_report`).
    pub async fn sandbox_inventory(&self) -> Result<crate::provider::InventoryReport> {
        vps_inventory_report(self.list_detailed_inventory(false).await)
    }

    pub async fn list_detailed_priority(&self) -> Result<Vec<VpsInstance>> {
        self.list_detailed_inventory(true).await.into_complete()
    }

    /// Find one managed instance by name.
    async fn find_by_name(&self, name: &str) -> Result<Option<VpsInstance>> {
        registry::checked_name(name)?;
        let key = self.scoped_key(name, None).await?;
        Ok(self.list_detailed().await?.into_iter().find(|s| {
            s.name == name
                && s.labels.get(CONTROLLER_KEY).map(String::as_str) == Some(key.controller())
        }))
    }

    async fn find_by_name_priority(&self, name: &str) -> Result<Option<VpsInstance>> {
        registry::checked_name(name)?;
        let key = self.scoped_key(name, None).await?;
        Ok(self.list_detailed_priority().await?.into_iter().find(|s| {
            s.name == name
                && s.labels.get(CONTROLLER_KEY).map(String::as_str) == Some(key.controller())
        }))
    }

    /// Confirm that a deleted instance is absent from the complete managed inventory.
    async fn confirm_absent(
        &self,
        name: &str,
        instance_id: &str,
        delete_not_found: bool,
        expected_record: Option<registry::ScopedRecord>,
    ) -> Result<()> {
        for check_attempt in 0..DESTROY_ATTEMPTS {
            let inventory = self.list_detailed_priority().await.map_err(|error| {
                tracing::debug!(
                    target: "thegn::vps",
                    %error,
                    name,
                    "could not confirm VPS absence from provider inventory"
                );
                error.context(format!(
                    "vps destroy {name}: cannot confirm the instance is gone; keeping the ledger record and SSH custody"
                ))
            })?;

            let still_has_instance_id = inventory.iter().any(|instance| instance.id == instance_id);
            let expected_scope = expected_record.as_ref().map(|record| &record.key);
            let scoped_name_present = inventory.iter().any(|instance| {
                instance.name == name
                    && expected_scope.is_some_and(|key| {
                        instance.labels.get(CONTROLLER_KEY).map(String::as_str)
                            == Some(key.controller())
                    })
            });
            if !still_has_instance_id && !scoped_name_present {
                return Ok(());
            }

            // DELETE answered 404: the vendor itself says `instance_id` is gone,
            // so a listing that still names the instance will not converge by
            // re-listing. Retarget the next destroy at the listed id now.
            if (delete_not_found || !still_has_instance_id)
                && let Some(instance) = inventory.iter().find(|instance| {
                    instance.name == name
                        && expected_scope.is_some_and(|key| {
                            instance.labels.get(CONTROLLER_KEY).map(String::as_str)
                                == Some(key.controller())
                        })
                })
            {
                let listed_id = instance.id.clone();
                let retarget_id = listed_id.clone();
                let error_listed_id = listed_id.clone();
                let expected_record = expected_record.clone();
                off_runtime("destroy ledger retarget", move || {
                    let Some(expected) = expected_record else {
                        anyhow::bail!("vps destroy: scoped ledger proof is unavailable")
                    };
                    let mut replacement = expected.clone();
                    replacement.record.instance_id = retarget_id;
                    if !registry::compare_update_scoped_at(
                        &registry::dir(),
                        &expected.key,
                        &expected,
                        &replacement,
                    )? {
                        anyhow::bail!(
                            "scoped row changed before destroy retarget to {error_listed_id}"
                        );
                    }
                    Ok(())
                })
                .await?;
                return Err(anyhow!(
                    "vps destroy {name}: provider still lists an instance of this name under vendor id {listed_id}; retargeting the next destroy while keeping the ledger record and SSH custody"
                ));
            }

            if check_attempt + 1 < DESTROY_ATTEMPTS {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }

        Err(anyhow!(
            "vps destroy {name}: the provider accepted the delete but still lists the instance; keeping the ledger record and SSH custody until a later destroy or reaper pass confirms it is gone"
        ))
    }

    /// Ensure the managed public key is registered, returning its vendor id;
    /// the existing-key lookup sees a complete inventory or returns Err.
    async fn ensure_ssh_key(&self) -> Result<i64> {
        let base = self.spec.validated_api_base()?;
        let base = base.as_str();
        let shaper = self.shaper();
        let keys = collect_pages(
            move |page| {
                Box::pin(async move { self.get_json(&shaper.ssh_keys_page_url(base, page)).await })
            },
            |body, page| shaper.parse_ssh_key_page(body, page),
            |key: &(i64, String)| key.0.to_string(),
        )
        .await?;
        if let Some(id) = matching_ssh_key(keys, &self.spec.pubkey) {
            return Ok(id);
        }
        // Name the registered key by the SHA-256 of the decoded key, not a fixed
        // "thegn-managed": vendor key names must be unique, so a fixed name
        // would 409 the moment the managed key material differs from an
        // already-registered same-named key (key rotation, or a stale key from a
        // reinstall). Keyed by SHA-256 of the decoded key, distinct material ⇒
        // distinct name. The name is also scoped by provider and account;
        // `matching_ssh_key` reuses identical material under any older name,
        // including keys registered with the earlier FNV naming scheme.
        let account = self
            .account()
            .context("vps: could not derive the provider account for the vendor key name")?;
        let name = thegn_core::managed_ssh::scoped_vendor_key_name(
            self.spec.kind.as_str(),
            &account,
            self.spec.pubkey.trim(),
        )
        .context("vps: the managed public key is not a valid OpenSSH key")?;
        let created = self
            .post_json(
                &shaper.ssh_keys_url(base),
                &shaper.ssh_key_body(&name, self.spec.pubkey.trim()),
            )
            .await?;
        shaper
            .parse_ssh_key_created(&created)
            .ok_or_else(|| anyhow!("vps: no ssh key id in response"))
    }

    /// Resolve the instance's public IP: cache → registry → API (then persist).
    pub async fn resolve_ip(&self, name: &str) -> Result<String> {
        registry::checked_name(name)?;
        let key = self.scoped_key(name, None).await?;
        let cache_key = serde_json::to_string(&key)?;
        if let Some(ip) = self
            .ips
            .lock()
            .unwrap()
            .get(&cache_key)
            .filter(|ip| !ip.is_empty())
            .cloned()
        {
            return Ok(ip);
        }
        let existing = self.read_scoped_with_legacy_migration(&key).await?;
        if let Some(row) = existing.as_ref()
            && row.record.state == "ready"
            && !row.record.ip.is_empty()
        {
            self.ips
                .lock()
                .unwrap()
                .insert(cache_key, row.record.ip.clone());
            return Ok(row.record.ip.clone());
        }
        let resolve_epoch = self.resolve_epoch(name);
        let inst = self
            .list_detailed()
            .await?
            .into_iter()
            .find(|instance| {
                instance.name == name
                    && instance.labels.get(CONTROLLER_KEY).map(String::as_str)
                        == Some(key.controller())
            })
            .ok_or_else(|| anyhow!("vps: instance {name} not found at the provider"))?;
        let ip = inst
            .ip
            .ok_or_else(|| anyhow!("vps: instance {name} has no public IPv4 yet"))?;
        let cache_record = registry::VpsRecord {
            // best-effort: registry is a cache; write failure just means no resurrection row
            name: name.to_string(),
            provider: self.spec.kind.as_str().into(),
            state: "ready".into(),
            instance_id: inst.id,
            ip: ip.clone(),
            created_at: inst.created.unwrap_or_else(thegn_core::util::now),
            intent_id: None,
            owner: self.owner.clone().unwrap_or_default(),
            account: key.account().to_owned(),
            worktree: String::new(),
        };
        let cache_record = registry::ScopedRecord::new(key.clone(), cache_record)?;
        let observed = existing.as_ref().cloned();
        let epochs = Arc::clone(&self.resolve_epochs);
        let epoch_name = name.to_owned();
        let cache_write = off_runtime("scoped address cache", move || {
            let epochs = epochs.lock().unwrap();
            if epochs.get(&epoch_name).copied().unwrap_or_default() != resolve_epoch {
                anyhow::bail!("instance was destroyed while resolving its address");
            }
            let directory = registry::dir();
            registry::refresh_scoped_address_at(
                &directory,
                &cache_record.key,
                observed.as_ref(),
                &cache_record,
            )
        })
        .await;
        let cache_published = match cache_write {
            Ok(published) => published,
            Err(error) => {
                tracing::debug!(target: "thegn::vps", %error, "registry cache write failed");
                false
            }
        };
        let epochs = self.resolve_epochs.lock().unwrap();
        if epochs.get(name).copied().unwrap_or_default() != resolve_epoch {
            anyhow::bail!("vps: instance {name} was destroyed while resolving its address");
        }
        if cache_published {
            self.ips.lock().unwrap().insert(cache_key, ip.clone());
        }
        Ok(ip)
    }

    /// Resolve an instance from this configured account without reading or
    /// writing the shared name-only IP cache.
    pub async fn resolve_ip_readonly(&self, name: &str) -> Result<String> {
        registry::checked_name(name)?;
        let key = self.scoped_key(name, None).await?;
        let instance = self
            .list_detailed()
            .await?
            .into_iter()
            .find(|instance| {
                instance.name == name
                    && instance.labels.get(CONTROLLER_KEY).map(String::as_str)
                        == Some(key.controller())
            })
            .ok_or_else(|| anyhow!("vps: instance {name} not found at the provider"))?;
        instance
            .ip
            .ok_or_else(|| anyhow!("vps: instance {name} has no public IPv4 yet"))
    }

    async fn shim(&self, name: &str) -> Result<ssh_shim::SshShim> {
        let ip = self.resolve_ip(name).await?;
        Ok(ssh_shim::SshShim {
            name: name.to_string(),
            ip,
            user: VPS_USER.into(),
            key_path: self.spec.key_path.clone(),
            scope: Some(self.scoped_key(name, None).await?),
        })
    }

    /// Wait until the instance reports running + has an IP. Returns the
    /// instance. 2s poll, bounded.
    async fn wait_running(&self, id: &str) -> Result<VpsInstance> {
        const BUDGET: std::time::Duration = std::time::Duration::from_secs(180);
        let base = self.spec.validated_api_base()?;
        let start = std::time::Instant::now();
        loop {
            let remaining = BUDGET.saturating_sub(start.elapsed());
            anyhow::ensure!(
                !remaining.is_zero(),
                "vps: instance {id} not running after {}s",
                BUDGET.as_secs()
            );
            let body = self
                .get_json_timeout(
                    &self.shaper().server_url(&base, id),
                    remaining.min(crate::provider::CONTROL_TIMEOUT),
                )
                .await?;
            if let Some(s) = self.shaper().parse_get(&body)
                && s.running
                && s.ip.is_some()
            {
                return Ok(s);
            }
            if start.elapsed() >= BUDGET {
                return Err(anyhow!(
                    "vps: instance {id} not running after {}s",
                    BUDGET.as_secs()
                ));
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
    }

    /// Wait for sshd (TCP :22) then for cloud-init to settle, so `create()`
    /// only returns an instance the pipeline can actually exec into.
    async fn wait_reachable(&self, name: &str, ip: &str) -> Result<()> {
        const TCP_BUDGET: std::time::Duration = std::time::Duration::from_secs(120);
        let start = std::time::Instant::now();
        loop {
            match tokio::time::timeout(
                std::time::Duration::from_secs(3),
                tokio::net::TcpStream::connect((ip, 22u16)),
            )
            .await
            {
                Ok(Ok(_)) => break,
                _ if start.elapsed() >= TCP_BUDGET => {
                    return Err(anyhow!(
                        "vps: {name} ({ip}) sshd not reachable after {}s",
                        TCP_BUDGET.as_secs()
                    ));
                }
                _ => tokio::time::sleep(std::time::Duration::from_secs(2)).await,
            }
        }
        // cloud-init settle: tolerate absence (baked images) and "done with
        // warnings" (exit 2). Bounded — first boot installs docker on stock
        // images. Best-effort by design: a timeout here surfaces as provision
        // step failures with real diagnostics, not a create() hard-fail.
        let shim = ssh_shim::SshShim {
            name: name.to_string(),
            ip: ip.to_string(),
            user: VPS_USER.into(),
            key_path: self.spec.key_path.clone(),
            scope: Some(self.scoped_key(name, None).await?),
        };
        let script = "command -v cloud-init >/dev/null 2>&1 && \
                      cloud-init status --wait >/dev/null 2>&1; true"
            .to_string();
        let argv = vec!["/bin/sh".to_string(), "-lc".to_string(), script];
        let _ = tokio::time::timeout(
            // best-effort: cloud-init wait is advisory (see comment above)
            std::time::Duration::from_secs(240),
            shim.run_exec(&argv, None, &[]),
        )
        .await;
        Ok(())
    }

    /// Power the instance off via the API (graceful ACPI shutdown + poll) —
    /// the pre-snapshot quiesce for `thegn env image bake`.
    pub async fn poweroff(&self, name: &str) -> Result<()> {
        let inst = self
            .find_by_name(name)
            .await?
            .ok_or_else(|| anyhow!("vps: instance {name} not found"))?;
        let base = self.spec.validated_api_base()?;
        let shaper = self.shaper();
        const BUDGET: std::time::Duration = std::time::Duration::from_secs(120);
        let start = std::time::Instant::now();
        self.post_json_timeout(
            &shaper.shutdown_url(&base, &inst.id),
            &shaper.shutdown_body(),
            crate::provider::CONTROL_TIMEOUT,
        )
        .await?;
        loop {
            let remaining = BUDGET.saturating_sub(start.elapsed());
            anyhow::ensure!(
                !remaining.is_zero(),
                "vps: {name} still running after shutdown"
            );
            let body = self
                .get_json_timeout(
                    &shaper.server_url(&base, &inst.id),
                    remaining.min(crate::provider::CONTROL_TIMEOUT),
                )
                .await?;
            let running = shaper.parse_power_state(&body);
            if poll_stopped(running) {
                return Ok(());
            }
            if start.elapsed() >= BUDGET {
                return Err(anyhow!("vps: {name} still running after shutdown"));
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
    }

    /// Snapshot the (stopped) instance, returning a verified vendor image id.
    pub async fn snapshot(&self, name: &str, description: &str) -> Result<String> {
        let inst = self
            .find_by_name(name)
            .await?
            .ok_or_else(|| anyhow!("vps: instance {name} not found"))?;
        let base = self.spec.validated_api_base()?;
        match self.spec.kind {
            VpsKind::Hetzner => self.snapshot_hetzner(&base, &inst.id, description).await,
            VpsKind::DigitalOcean => self.snapshot_do(&base, &inst.id, description).await,
        }
    }

    /// Retire the ledger record and SSH custody for `name` off the runtime.
    async fn retire_ledger_and_custody(
        &self,
        name: &str,
        custody_account: &str,
        custody_present: bool,
        expected_record: Option<registry::ScopedRecord>,
    ) -> Result<()> {
        let kind = self.spec.kind.as_str();
        let name = name.to_owned();
        let custody_account = custody_account.to_owned();
        off_runtime("destroy ledger retire", move || {
            let observed = std::cell::Cell::new(false);
            let removed = match expected_record.as_ref() {
                Some(expected) => {
                    let directory = registry::dir();
                    let removed = registry::compare_remove_scoped_at(
                        &directory,
                        &expected.key,
                        expected,
                    )?;
                    if removed {
                        registry::remove_scoped_known_hosts_pin_at(&directory, &expected.key)?;
                    }
                    removed
                }
                None => false,
            };
            observed.set(expected_record.is_some());
            // No custody row when destroy started means nothing of this
            // instance to retire; a row that appeared since belongs to a newer
            // create, and waiting on the custody lock would only stall destroy.
            if !custody_present {
                return Ok(());
            }
            if removed || (expected_record.is_none() && !observed.get()) {
                let sibling_scope_remains = match expected_record.as_ref() {
                    Some(expected) => registry::has_scoped_name_at(
                        &registry::dir(),
                        expected.key.name(),
                    )
                    .unwrap_or(true),
                    None => false,
                };
                if !sibling_scope_remains {
                    thegn_core::managed_ssh::record_revoked(kind, &custody_account, &name)
                        .context("vps: retire managed SSH custody")?;
                }
            } else if observed.get() {
                tracing::debug!(
                    target: "thegn::vps",
                    name,
                    "preserving VPS ledger row and SSH custody because the row changed during destroy"
                );
            }
            Ok(())
        })
        .await
    }

    /// Publish a ready row and its SSH custody together in one blocking job.
    /// Once queued, cancellation of the create future cannot leave only one
    /// half of the local finalization behind.
    async fn finalize_create(
        &self,
        ready: registry::ScopedRecord,
        expected: registry::ScopedRecord,
    ) -> Result<()> {
        let kind = self.spec.kind.as_str();
        let custody_name = ready.record.name.clone();
        let key_path = self.spec.key_path.clone();
        let pubkey = self.spec.pubkey.clone();
        off_runtime("create finalization", move || {
            let directory = registry::dir();
            anyhow::ensure!(
                registry::compare_update_scoped_at(&directory, &ready.key, &expected, &ready)?,
                "vps: scoped reservation changed before readiness publication"
            );
            thegn_core::managed_ssh::record_authorized(
                kind,
                &thegn_core::managed_ssh::account_label(&key_path),
                &custody_name,
                &key_path,
                &pubkey,
            )
            .context("vps: record managed SSH key custody")
        })
        .await
    }

    async fn snapshot_hetzner(
        &self,
        base: &str,
        server_id: &str,
        description: &str,
    ) -> Result<String> {
        self.snapshot_hetzner_within(base, server_id, description, SNAPSHOT_BUDGET)
            .await
    }

    async fn snapshot_hetzner_within(
        &self,
        base: &str,
        server_id: &str,
        description: &str,
        budget: std::time::Duration,
    ) -> Result<String> {
        let start = std::time::Instant::now();
        let body = self
            .post_json_timeout(
                &hetzner::create_image_url(base, server_id),
                &hetzner::create_image_body(description),
                budget.min(crate::provider::CONTROL_TIMEOUT),
            )
            .await?;
        let (action_id, image_id) = hetzner::parse_create_image(&body).ok_or_else(|| {
            anyhow!("vps: malformed Hetzner create_image response for server {server_id}")
        })?;
        let action_url = hetzner::server_action_url(base, server_id, action_id);
        loop {
            let remaining = budget.saturating_sub(start.elapsed());
            anyhow::ensure!(
                !remaining.is_zero(),
                "vps: Hetzner create_image action {action_id} timed out after {}s",
                budget.as_secs()
            );
            tokio::time::sleep(std::time::Duration::from_secs(5).min(remaining)).await;
            let Some(timeout) = poll_request_timeout(budget, start.elapsed()) else {
                return Err(anyhow!(
                    "vps: Hetzner create_image action {action_id} timed out after {}s",
                    budget.as_secs()
                ));
            };
            let action = self.get_json_timeout(&action_url, timeout).await?;
            match hetzner::parse_action_status(&action, action_id).as_deref() {
                Some("success") => break,
                Some("running") => {}
                Some("error") => {
                    return Err(anyhow!(
                        "vps: Hetzner create_image action {action_id} failed"
                    ));
                }
                _ => return Err(anyhow!("vps: malformed Hetzner action {action_id} poll")),
            }
        }
        loop {
            let remaining = budget.saturating_sub(start.elapsed());
            anyhow::ensure!(
                !remaining.is_zero(),
                "vps: Hetzner image {image_id} not available after {}s",
                budget.as_secs()
            );
            tokio::time::sleep(std::time::Duration::from_secs(5).min(remaining)).await;
            let Some(timeout) = poll_request_timeout(budget, start.elapsed()) else {
                return Err(anyhow!(
                    "vps: Hetzner image {image_id} not available after {}s",
                    budget.as_secs()
                ));
            };
            let image = self
                .get_json_timeout(&hetzner::image_url(base, image_id), timeout)
                .await?;
            let (status, created_from) = hetzner::parse_image_state(&image)
                .ok_or_else(|| anyhow!("vps: malformed Hetzner image {image_id} poll"))?;
            match hetzner::classify_image_poll(&status, created_from, server_id) {
                hetzner::ImagePoll::Available => return Ok(image_id.to_string()),
                hetzner::ImagePoll::Creating => {}
                hetzner::ImagePoll::NotBound => {
                    return Err(anyhow!(
                        "vps: Hetzner image {image_id} is not bound to source server {server_id}"
                    ));
                }
                hetzner::ImagePoll::Unexpected => {
                    return Err(anyhow!(
                        "vps: Hetzner image {image_id} has unexpected status {status}"
                    ));
                }
            }
        }
    }

    /// Bind the completed action to this droplet and prove exactly one new id appeared.
    async fn snapshot_do(&self, base: &str, id: &str, name: &str) -> Result<String> {
        self.snapshot_do_within(base, id, name, SNAPSHOT_BUDGET)
            .await
    }

    async fn snapshot_do_within(
        &self,
        base: &str,
        id: &str,
        name: &str,
        budget: std::time::Duration,
    ) -> Result<String> {
        let start = std::time::Instant::now();
        let before_response = self
            .get_json_timeout(
                &digitalocean::droplet_url(base, id),
                budget.min(crate::provider::CONTROL_TIMEOUT),
            )
            .await?;
        let before = digitalocean::parse_snapshot_ids(&before_response)
            .ok_or_else(|| anyhow!("vps: malformed DO snapshot inventory for droplet {id}"))?;
        let action = self
            .post_json_timeout(
                &digitalocean::droplet_actions_url(base, id),
                &digitalocean::snapshot_body(name),
                budget
                    .saturating_sub(start.elapsed())
                    .min(crate::provider::CONTROL_TIMEOUT),
            )
            .await?;
        let detail = digitalocean::parse_action_detail(&action).ok_or_else(|| {
            anyhow!("vps: malformed DO snapshot action response for droplet {id}")
        })?;
        anyhow::ensure!(
            detail.kind == "snapshot" && detail.resource_id == id,
            "vps: DO action {} is not a snapshot of droplet {id}",
            detail.id
        );
        let action_id = detail.id;
        let mut status = detail.status;
        while status != "completed" {
            if status == "errored" {
                return Err(anyhow!("vps: DO snapshot action {action_id} errored"));
            }
            if status != "in-progress" {
                return Err(anyhow!(
                    "vps: DO snapshot action {action_id} has unexpected status {status}"
                ));
            }
            let remaining = budget.saturating_sub(start.elapsed());
            anyhow::ensure!(
                !remaining.is_zero(),
                "vps: DO snapshot action {action_id} not complete after {}s",
                budget.as_secs()
            );
            tokio::time::sleep(std::time::Duration::from_secs(5).min(remaining)).await;
            let Some(timeout) = poll_request_timeout(budget, start.elapsed()) else {
                return Err(anyhow!(
                    "vps: DO snapshot action {action_id} not complete after {}s",
                    budget.as_secs()
                ));
            };
            let poll = self
                .get_json_timeout(&digitalocean::action_url(base, &action_id), timeout)
                .await?;
            let polled = digitalocean::parse_action_detail(&poll)
                .ok_or_else(|| anyhow!("vps: malformed DO snapshot action {action_id} poll"))?;
            anyhow::ensure!(
                polled.id == action_id,
                "vps: DO snapshot action id changed from {action_id} to {}",
                polled.id
            );
            anyhow::ensure!(
                polled.kind == "snapshot" && polled.resource_id == id,
                "vps: DO action {action_id} is not a snapshot of droplet {id}"
            );
            status = polled.status;
        }
        loop {
            let remaining = budget.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return Err(anyhow!(
                    "vps: cannot bind DO snapshot action {action_id} to a new image: {}",
                    digitalocean::SnapshotBindError::NoNewSnapshot
                ));
            }
            let droplet = self
                .get_json_timeout(
                    &digitalocean::droplet_url(base, id),
                    remaining.min(crate::provider::CONTROL_TIMEOUT),
                )
                .await?;
            let after = digitalocean::parse_snapshot_ids(&droplet).ok_or_else(|| {
                anyhow!(
                    "vps: malformed DO snapshot inventory for droplet {id} after action {action_id}"
                )
            })?;
            match digitalocean::new_snapshot_id(&before, &after) {
                Ok(snapshot_id) => return Ok(snapshot_id),
                Err(digitalocean::SnapshotBindError::NoNewSnapshot) => {
                    let remaining = budget.saturating_sub(start.elapsed());
                    let error = digitalocean::SnapshotBindError::NoNewSnapshot;
                    if !digitalocean::should_retry_snapshot_bind(&error, remaining) {
                        return Err(anyhow!(
                            "vps: cannot bind DO snapshot action {action_id} to a new image: {error}"
                        ));
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(5).min(remaining)).await;
                }
                Err(error @ digitalocean::SnapshotBindError::AmbiguousNewSnapshots(_)) => {
                    return Err(anyhow!(
                        "vps: cannot bind DO snapshot action {action_id} to a new image: {error}"
                    ));
                }
            }
        }
    }
}

/// Wall-clock budget for one snapshot (create + polls + bind).
const SNAPSHOT_BUDGET: std::time::Duration = std::time::Duration::from_secs(600);

/// Timeout for a snapshot poll issued `elapsed` into `budget`, re-checked after
/// the poll's sleep: `None` once the budget is spent, so the caller reports the
/// budget error instead of sending a request with a zero timeout.
fn poll_request_timeout(
    budget: std::time::Duration,
    elapsed: std::time::Duration,
) -> Option<std::time::Duration> {
    let remaining = budget.saturating_sub(elapsed);
    (!remaining.is_zero()).then(|| remaining.min(crate::provider::CONTROL_TIMEOUT))
}

/// Run local ledger/custody work (blocking flock locks and fsyncs) on the
/// blocking pool, so a contended lock never stalls an async runtime worker.
async fn off_runtime<T, F>(what: &'static str, work: F) -> Result<T>
where
    F: FnOnce() -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .with_context(|| format!("vps: {what} worker failed"))?
}

fn poll_stopped(parsed_running: Option<bool>) -> bool {
    matches!(parsed_running, Some(false))
}

impl RemoteProvider for VpsProvider {
    fn create<'a>(&'a self) -> BoxFuture<'a, Result<SandboxHandle>> {
        Box::pin(async move {
            // Every local input is admitted before the ledger is read, the SSH
            // key is looked up or registered, or any server request is made.
            let controller = tokio::task::spawn_blocking(controller::controller_id)
                .await
                .context("vps: controller id worker failed")??;
            let mut labels = self.labels();
            labels.insert(CONTROLLER_KEY.into(), controller.clone());
            let resolved = self.spec.admit_resolved(&labels)?;
            let name = self.spec.name.clone();
            let base = self.spec.validated_api_base()?;
            let user_data = cloudinit::user_data(&self.spec.pubkey, !resolved.is_snapshot);
            let account = self.account()?;
            // Reserve capacity and publish the intent before key setup or any
            // server request. File locking and ledger I/O stay off the runtime.
            let intent = registry::VpsRecord {
                name: name.clone(),
                provider: self.spec.kind.as_str().into(),
                state: "creating".into(),
                instance_id: String::new(),
                ip: String::new(),
                created_at: thegn_core::util::now(),
                intent_id: None,
                owner: self.owner.clone().unwrap_or_default(),
                account: account.clone(),
                worktree: String::new(),
            };
            let key = registry::ScopedKey::new(
                self.spec.kind.as_str(),
                &crate::provider::authority_key(&base)?,
                &account,
                &controller,
                &name,
            )?;
            let scoped_intent = registry::ScopedRecord::new(key, intent)?;
            self.read_scoped_with_legacy_migration(&scoped_intent.key)
                .await?;
            let cap = self.spec.max_instances();
            let reserve_result = tokio::task::spawn_blocking(move || {
                let mut intent = scoped_intent;
                intent.record.intent_id =
                    Some(registry::new_intent_id().map_err(registry::ReserveError::Store)?);
                registry::reserve_scoped_at(&registry::dir(), &intent, cap)
                    .map(|()| registry::ScopedIntentGuard::for_record_at(&registry::dir(), &intent))
            })
            .await
            .context("vps: reservation worker failed")?;
            let mut intent_guard = match reserve_result {
                Ok(guard) => guard,
                Err(registry::ReserveError::AtCap { occupied, cap }) => {
                    return Err(anyhow!(
                        "vps: {occupied} managed instances already exist (max_instances = {cap}); \
                         destroy one or raise `[env.<name>.provider] max_instances`"
                    ));
                }
                Err(error @ registry::ReserveError::OwnedByOther { .. }) => {
                    return Err(anyhow!(error));
                }
                Err(error @ registry::ReserveError::OtherAccount { .. }) => {
                    return Err(anyhow!(error));
                }
                Err(registry::ReserveError::Store(error)) => {
                    return Err(
                        error.context("vps: could not reserve ledger capacity; refusing to create")
                    );
                }
            };
            let key_id = match self.ensure_ssh_key().await {
                Ok(key_id) => key_id,
                Err(error) => {
                    // No remote create was submitted; the armed guard removes
                    // only the exact intent it reserved, under the ledger lock.
                    return Err(error);
                }
            };

            let shaper = self.shaper();
            let body = shaper.create_body(
                &name,
                &resolved.size,
                &resolved.image,
                &resolved.region,
                &[key_id],
                &user_data,
                &labels,
            );
            intent_guard.preserve();
            let created = match self.post_json(&shaper.servers_url(&base), &body).await {
                Ok(v) => v,
                Err(e) => {
                    // A definite API rejection means no instance exists — clear the
                    // intent record. A transport error is ambiguous: keep the record
                    // for the reaper to reconcile.
                    if crate::provider::is_provider_auth_expired(&e)
                        || e.to_string().contains("failed (4")
                    {
                        let expected = intent_guard.record().cloned();
                        if let Err(cleanup) = off_runtime("intent cleanup", move || {
                            if let Some(expected) = expected {
                                registry::compare_remove_scoped_at(
                                    &registry::dir(),
                                    &expected.key,
                                    &expected,
                                )?;
                            }
                            Ok(())
                        })
                        .await
                        {
                            tracing::debug!(target: "thegn::vps", error = %cleanup, "intent cleanup worker failed");
                        }
                    }
                    return Err(e);
                }
            };
            let inst = shaper
                .parse_create(&created)
                .ok_or_else(|| anyhow!("vps: no server in create response"))?;

            let (ip, instance_id, created_at) = if self.spec.skip_ready_wait {
                (
                    inst.ip.unwrap_or_default(),
                    inst.id,
                    inst.created.unwrap_or_else(thegn_core::util::now),
                )
            } else {
                let ready = self.wait_running(&inst.id).await?;
                let ip = ready.ip.clone().unwrap_or_default();
                self.wait_reachable(&name, &ip).await?;
                (
                    ip,
                    ready.id,
                    ready.created.unwrap_or_else(thegn_core::util::now),
                )
            };
            let ready_record = registry::VpsRecord {
                name: name.clone(),
                provider: self.spec.kind.as_str().into(),
                state: "ready".into(),
                instance_id,
                ip: ip.clone(),
                created_at,
                intent_id: None,
                owner: self.owner.clone().unwrap_or_default(),
                account,
                worktree: String::new(),
            };
            let ready = registry::ScopedRecord::new(
                intent_guard
                    .record()
                    .map(|record| record.key.clone())
                    .ok_or_else(|| anyhow!("vps: scoped reservation identity was lost"))?,
                ready_record,
            )?;
            let cache_key = serde_json::to_string(&ready.key)?;
            let expected = intent_guard
                .record()
                .cloned()
                .ok_or_else(|| anyhow!("vps: scoped reservation identity was lost"))?;
            self.finalize_create(ready, expected).await?;
            if ip.is_empty() {
                self.ips.lock().unwrap().remove(&cache_key);
            } else {
                self.ips.lock().unwrap().insert(cache_key, ip.clone());
            }
            Ok(SandboxHandle {
                id: name,
                exec: ExecKind::Ssh(SshTarget::plain(ip, 22, false)),
            })
        })
    }

    fn destroy<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            registry::checked_name(id)?;
            self.invalidate_resolves(id);
            let key = self.scoped_key(id, None).await?;
            let cache_key = serde_json::to_string(&key)?;
            let kind = self.spec.kind.as_str();
            let custody_account = thegn_core::managed_ssh::account_label(&self.spec.key_path);
            let scoped_record = self.read_scoped_with_legacy_migration(&key).await?;
            // Ledger and custody I/O takes blocking flock locks and fsyncs, so it
            // runs off the async runtime (as create's reservation does).
            let custody_check = {
                let custody_account = custody_account.clone();
                let name = id.to_owned();
                off_runtime("destroy ledger read", move || {
                    let custody = thegn_core::managed_ssh::read(kind, &custody_account, &name)
                        .map(|row| row.is_some());
                    Ok(custody)
                })
                .await?
            };
            let custody_present =
                custody_check.context("vps: validate managed SSH custody before destroy")?;
            if scoped_record.is_none() {
                let live = self.list_detailed_priority().await?;
                let present = live.iter().any(|instance| {
                    instance.name == id
                        && instance.labels.get(CONTROLLER_KEY).map(String::as_str)
                            == Some(key.controller())
                });
                anyhow::ensure!(
                    !present,
                    "vps destroy {id}: no proven scoped ledger row; preserving the provider resource and SSH custody"
                );
                return Ok(());
            }
            // Resolve name → vendor instance id (registry first, then the API).
            let record = scoped_record.as_ref().map(|row| row.record.clone());
            // The ledger is shared with Fly and the other VPS vendor: a record
            // another provider wrote names a resource this vendor cannot
            // delete, and retiring it would orphan a billing instance.
            if let Some(other) = record.as_ref().filter(|r| r.provider != kind) {
                return Err(anyhow!(
                    "vps destroy {id}: the ledger record belongs to provider {}, not {kind}; refusing to delete or retire it (keeping SSH custody)",
                    other.provider,
                ));
            }
            // A record stamped with another provider account names an instance
            // these credentials cannot see: its DELETE 404s and this account's
            // inventory never lists it, so "absent" would retire a record (and
            // custody) for an instance that is still billing elsewhere. An
            // unscoped (empty) current account cannot vouch for a stamped row.
            if let Some(record) = record.as_ref() {
                let account = self.account()?;
                if !record.account.is_empty() && record.account != account {
                    return Err(anyhow!(registry::ReserveError::OtherAccount {
                        name: id.to_owned(),
                    }))
                    .context(format!(
                        "vps destroy {id}: the ledger record belongs to another provider account; destroy it with that account's credentials (keeping the ledger record and SSH custody)"
                    ));
                }
            }
            let expected_record = scoped_record.clone();
            let instance_id = match record.filter(|r| !r.instance_id.is_empty()) {
                Some(r) => Some(r.instance_id),
                None => self
                    .find_by_name_priority(id)
                    .await
                    .context(
                        "vps: cannot confirm whether the instance still exists (provider inventory lookup failed); keeping the ledger record and SSH custody",
                    )?
                    .filter(|instance| {
                        instance.labels.get(CONTROLLER_KEY).map(String::as_str)
                            == Some(key.controller())
                    })
                    .map(|s| s.id),
            };
            let Some(iid) = instance_id else {
                // Nothing at the provider — clear any lingering ledger entry.
                self.forget_resolved(id, &cache_key);
                return self
                    .retire_ledger_and_custody(
                        id,
                        &custody_account,
                        custody_present,
                        expected_record,
                    )
                    .await;
            };
            // Retry transient statuses: a leaked VPS bills forever (same policy as
            // the sprites destroy).
            let base = self.spec.validated_api_base()?;
            let authority = crate::provider::authority_key(&base)?;
            let url = self.shaper().server_url(&base, &iid);
            let mut last_status = None;
            for attempt in 0..DESTROY_ATTEMPTS {
                let status = {
                    let _permit = crate::provider::CONTROL_GATE
                        .acquire_priority(&authority)
                        .await?;
                    self.client
                        .delete(&url)
                        .bearer_auth(&self.spec.token)
                        .timeout(crate::provider::CONTROL_TIMEOUT)
                        .send()
                        .await
                        .map_err(|error| {
                            crate::provider::redacted_transport_error("vps", "DELETE", &error)
                        })?
                        .status()
                };
                if status.is_success() || status == reqwest::StatusCode::NOT_FOUND {
                    self.confirm_absent(
                        id,
                        &iid,
                        status == reqwest::StatusCode::NOT_FOUND,
                        expected_record.clone(),
                    )
                    .await?;
                    self.forget_resolved(id, &cache_key);
                    return self
                        .retire_ledger_and_custody(
                            id,
                            &custody_account,
                            custody_present,
                            expected_record,
                        )
                        .await;
                }
                last_status = Some(status);
                if !crate::provider::transient_status(status) {
                    break;
                }
                if attempt + 1 < DESTROY_ATTEMPTS {
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
            }
            Err(match last_status {
                Some(status) => crate::provider::lifecycle_status_error("vps", "DELETE", status)
                    .context(format!("vps destroy {id} (HTTP {status})")),
                None => anyhow!("vps destroy {id} failed (no response)"),
            })
        })
    }

    fn list<'a>(&'a self) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(async move {
            Ok(self
                .list_detailed()
                .await?
                .into_iter()
                .map(|s| s.name)
                .collect())
        })
    }
}

impl VpsProvider {
    /// One-shot exec `(exit_code, combined output)` over ssh — the pipeline's
    /// control-plane primitive (mirrors `SpritesProvider::run_exec`).
    pub async fn run_exec(
        &self,
        id: &str,
        argv: &[String],
        cwd: Option<&str>,
        env: &[(String, String)],
    ) -> Result<(i32, String)> {
        self.shim(id).await?.run_exec(argv, cwd, env).await
    }
}

impl ProviderFiles for VpsProvider {
    fn read<'a>(&'a self, id: &'a str, path: &'a str) -> BoxFuture<'a, Result<Vec<u8>>> {
        Box::pin(async move { self.shim(id).await?.read(path).await })
    }

    fn read_limited<'a>(
        &'a self,
        id: &'a str,
        path: &'a str,
        max: usize,
    ) -> BoxFuture<'a, Result<Vec<u8>>> {
        Box::pin(async move { self.shim(id).await?.read_limited(path, max).await })
    }

    fn write<'a>(
        &'a self,
        id: &'a str,
        path: &'a str,
        data: &'a [u8],
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { self.shim(id).await?.write(path, data, "0644").await })
    }

    fn write_exec<'a>(
        &'a self,
        id: &'a str,
        path: &'a str,
        data: &'a [u8],
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { self.shim(id).await?.write(path, data, "0755").await })
    }

    fn list_dir<'a>(&'a self, id: &'a str, path: &'a str) -> BoxFuture<'a, Result<Vec<FileEntry>>> {
        Box::pin(async move { self.shim(id).await?.list_dir(path).await })
    }

    fn delete<'a>(&'a self, id: &'a str, path: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { self.shim(id).await?.delete(path).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn environments_help_documents_the_scoped_vendor_key_name() {
        // Compare against the prose with its line wrapping collapsed.
        let help = include_str!("../../../../docs/help/environments.md")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(help.contains("first 32 hexadecimal characters of a"));
        assert!(help.contains("domain-separated SHA-256 digest"));
        assert!(help.contains("credential reference and API authority (scheme, host, and port)"));
    }

    #[test]
    fn account_is_empty_without_a_credential_ref_and_stable_with_one() {
        let spec = VpsSpec {
            kind: VpsKind::Hetzner,
            api_base: String::new(),
            token: "secret-token-value".into(),
            name: "tg-account-test".into(),
            region: String::new(),
            size: String::new(),
            image: String::new(),
            max_instances: 0,
            max_lifetime_secs: 0,
            key_path: "/tmp/test-key".into(),
            pubkey: String::new(),
            skip_ready_wait: true,
        };
        let without_ref = VpsProvider::new(spec.clone());
        let first = VpsProvider::new(spec.clone()).with_credential_ref("HCLOUD_TOKEN");
        let same = VpsProvider::new(spec.clone()).with_credential_ref("HCLOUD_TOKEN");
        let rotated_ref = VpsProvider::new(spec).with_credential_ref("HCLOUD_TOKEN_WORK");

        assert!(without_ref.account().unwrap().is_empty());
        assert_eq!(first.account().unwrap(), same.account().unwrap());
        assert_ne!(first.account().unwrap(), rotated_ref.account().unwrap());
        assert!(!first.account().unwrap().contains("secret-token-value"));
    }

    fn hetzner_page(ids: &[i64], page: u32, has_next: bool, total: u64) -> serde_json::Value {
        let next_page = if has_next {
            serde_json::json!(page + 1)
        } else {
            serde_json::Value::Null
        };
        let previous_page = if page == 1 {
            serde_json::Value::Null
        } else {
            serde_json::json!(page - 1)
        };
        let rows: Vec<serde_json::Value> = ids
            .iter()
            .map(|id| serde_json::json!({"id": id, "name": format!("server-{id}")}))
            .collect();
        serde_json::json!({"servers": rows, "meta": {"pagination": {
            "page": page,
            "per_page": 50,
            "previous_page": previous_page,
            "next_page": next_page,
            "last_page": if has_next { page + 1 } else { page },
            "total_entries": total
        }}})
    }

    #[tokio::test]
    async fn sandbox_inventory_report_maps_complete_rows() {
        let page = serde_json::json!({"servers": [{
            "id": 41,
            "name": "tg-sbx",
            "status": "running",
            "created": "2026-11-16T10:00:00+00:00",
            "server_type": {"name": "cx22"},
            "datacenter": {"location": {"name": "fsn1"}}
        }, {
            "id": 42,
            "name": "tg-off",
            "status": "off"
        }], "meta": {"pagination": {"page": 1, "next_page": null, "total_entries": 2}}});
        let page = &page;
        let inventory = collect_inventory(
            |_| Box::pin(async move { Ok(page.clone()) }),
            hetzner::parse_server_page,
            |row: &VpsInstance| row.id.clone(),
        )
        .await;
        let report = vps_inventory_report(inventory).unwrap();
        let crate::provider::InventoryReport::Complete(rows) = report else {
            panic!("expected a complete report, got {report:?}");
        };
        let expected_ms = chrono::DateTime::parse_from_rfc3339("2026-11-16T10:00:00+00:00")
            .unwrap()
            .timestamp_millis();
        assert_eq!(
            rows,
            vec![
                crate::provider::SandboxInfo {
                    id: "tg-sbx".into(),
                    name: Some("41".into()),
                    state: Some("running".into()),
                    size: Some("cx22".into()),
                    region: Some("fsn1".into()),
                    created_at_ms: Some(expected_ms),
                },
                crate::provider::SandboxInfo {
                    id: "tg-off".into(),
                    name: Some("42".into()),
                    state: Some("off".into()),
                    ..crate::provider::SandboxInfo::default()
                },
            ]
        );
    }

    #[tokio::test]
    async fn sandbox_inventory_report_keeps_partial_rows_and_refuses_unknown() {
        let pages = vec![
            hetzner_page(&[1], 1, true, 2),
            hetzner_page(&[1], 2, false, 2),
        ];
        let pages = &pages;
        let partial = collect_inventory(
            |page| Box::pin(async move { Ok(pages[(page - 1) as usize].clone()) }),
            hetzner::parse_server_page,
            |row: &VpsInstance| row.id.clone(),
        )
        .await;
        match vps_inventory_report(partial).unwrap() {
            crate::provider::InventoryReport::Partial { rows, reason } => {
                assert_eq!(
                    rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
                    vec!["server-1"]
                );
                assert_eq!(reason, PartialReason::DuplicateId.message());
            }
            other => panic!("expected a partial report, got {other:?}"),
        }

        let unknown = collect_inventory(
            |_| Box::pin(async move { Err(anyhow!("fixture fetch failure")) }),
            hetzner::parse_server_page,
            |row: &VpsInstance| row.id.clone(),
        )
        .await;
        let error = vps_inventory_report(unknown).unwrap_err();
        assert!(error.to_string().contains("fixture fetch failure"));
    }

    #[test]
    fn inventory_map_rows_keeps_completeness() {
        let partial = Inventory::Partial {
            rows: vec![1, 2],
            reason: PartialReason::PageCap,
        }
        .map_rows(|n| n * 10);
        assert!(matches!(
            partial,
            Inventory::Partial { ref rows, reason: PartialReason::PageCap } if rows.as_slice() == [10, 20]
        ));
        assert!(matches!(
            Inventory::<i32>::Unknown("x".into()).map_rows(|n| n + 1),
            Inventory::Unknown(ref reason) if reason == "x"
        ));
    }

    #[test]
    fn inventory_map_and_collapse_preserve_typed_auth_errors() {
        let auth_error = crate::provider::lifecycle_status_error(
            "vps",
            "GET",
            reqwest::StatusCode::UNAUTHORIZED,
        );
        let inventory: Inventory<i32> = Inventory::UnknownError(auth_error);
        let mapped = inventory.map_rows(|value| value.to_string());
        let error = mapped.into_complete().unwrap_err();
        assert!(
            error
                .downcast_ref::<crate::provider::ProviderAuthExpired>()
                .is_some()
        );
    }

    #[tokio::test]
    async fn inventory_collector_returns_all_rows_from_two_pages() {
        let pages = vec![
            hetzner_page(&[1, 2], 1, true, 3),
            hetzner_page(&[3], 2, false, 3),
        ];
        let pages = &pages;
        let rows = collect_pages(
            |page| Box::pin(async move { Ok(pages[(page - 1) as usize].clone()) }),
            hetzner::parse_server_page,
            |row: &VpsInstance| row.id.clone(),
        )
        .await
        .unwrap();
        let report = vps_inventory_report(Inventory::Complete(rows)).unwrap();
        let crate::provider::InventoryReport::Complete(rows) = report else {
            panic!("expected a complete report, got {report:?}");
        };
        assert_eq!(
            rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
            vec!["server-1", "server-2", "server-3"]
        );
        assert_eq!(
            rows.iter()
                .map(|row| row.name.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("1"), Some("2"), Some("3")]
        );
    }

    #[tokio::test]
    async fn inventory_collector_rejects_duplicate_ids_and_total_mismatch() {
        let duplicate_pages = vec![
            hetzner_page(&[1], 1, true, 2),
            hetzner_page(&[1], 2, false, 2),
        ];
        let duplicate_pages = &duplicate_pages;
        let duplicate = collect_pages(
            |page| Box::pin(async move { Ok(duplicate_pages[(page - 1) as usize].clone()) }),
            hetzner::parse_server_page,
            |row: &VpsInstance| row.id.clone(),
        )
        .await;
        assert!(duplicate.is_err());

        let mismatch_pages = vec![
            hetzner_page(&[1], 1, true, 3),
            hetzner_page(&[2], 2, false, 3),
        ];
        let mismatch_pages = &mismatch_pages;
        let mismatch = collect_pages(
            |page| Box::pin(async move { Ok(mismatch_pages[(page - 1) as usize].clone()) }),
            hetzner::parse_server_page,
            |row: &VpsInstance| row.id.clone(),
        )
        .await;
        assert!(mismatch.is_err());
    }

    #[tokio::test]
    async fn inventory_collector_rejects_changing_totals_and_empty_middle_pages() {
        let changing = vec![
            hetzner_page(&[1], 1, true, 2),
            hetzner_page(&[2], 2, false, 3),
        ];
        let changing = &changing;
        assert!(matches!(
            collect_inventory(
                |page| Box::pin(async move { Ok(changing[(page - 1) as usize].clone()) }),
                hetzner::parse_server_page,
                |row: &VpsInstance| row.id.clone(),
            )
            .await,
            Inventory::Partial {
                reason: PartialReason::TotalChanged,
                ..
            }
        ));

        let empty_middle = vec![
            hetzner_page(&[1], 1, true, 2),
            hetzner_page(&[], 2, true, 2),
            hetzner_page(&[2], 3, false, 2),
        ];
        let empty_middle = &empty_middle;
        assert!(matches!(
            collect_inventory(
                |page| Box::pin(async move { Ok(empty_middle[(page - 1) as usize].clone()) }),
                hetzner::parse_server_page,
                |row: &VpsInstance| row.id.clone(),
            )
            .await,
            Inventory::Partial {
                reason: PartialReason::EmptyPage,
                ..
            }
        ));
    }

    #[test]
    fn duplicate_canonical_vps_names_are_not_authoritative() {
        let rows = vec![
            VpsInstance {
                id: "1".into(),
                name: "Prod".into(),
                ..VpsInstance::default()
            },
            VpsInstance {
                id: "2".into(),
                name: "prod ".into(),
                ..VpsInstance::default()
            },
        ];
        assert!(matches!(
            reject_duplicate_names(Inventory::Complete(rows)),
            Inventory::Partial {
                reason: PartialReason::DuplicateName,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn inventory_collector_rejects_page_cap_and_fetch_error_without_partial_rows() {
        let capped = collect_pages(
            |page| Box::pin(async move { Ok(hetzner_page(&[], page, true, 0)) }),
            hetzner::parse_server_page,
            |row: &VpsInstance| row.id.clone(),
        )
        .await;
        assert!(capped.is_err());

        let failed = collect_pages(
            |page| {
                Box::pin(async move {
                    if page == 1 {
                        Ok(hetzner_page(&[1], 1, true, 2))
                    } else {
                        Err(anyhow!("fixture fetch failure"))
                    }
                })
            },
            hetzner::parse_server_page,
            |row: &VpsInstance| row.id.clone(),
        )
        .await;
        assert!(failed.is_err());
    }

    #[tokio::test]
    async fn inventory_collector_enforces_cumulative_encoded_byte_cap() {
        let padding = "x".repeat(2 * 1024 * 1024);
        let inventory = collect_inventory(
            |page| {
                let padding = padding.clone();
                Box::pin(async move {
                    let mut body = hetzner_page(&[page as i64], page, true, 10);
                    body["padding"] = serde_json::Value::String(padding);
                    Ok(body)
                })
            },
            hetzner::parse_server_page,
            |row: &VpsInstance| row.id.clone(),
        )
        .await;
        assert!(matches!(
            inventory,
            Inventory::Partial {
                reason: PartialReason::ByteCap,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn inventory_typed_variants_for_each_failure_class() {
        let dup_pages = vec![
            hetzner_page(&[1], 1, true, 2),
            hetzner_page(&[1], 2, false, 2),
        ];
        let dup_pages = &dup_pages;
        match collect_inventory(
            |page| Box::pin(async move { Ok(dup_pages[(page - 1) as usize].clone()) }),
            hetzner::parse_server_page,
            |row: &VpsInstance| row.id.clone(),
        )
        .await
        {
            Inventory::Partial { rows, reason } => {
                assert_eq!(reason, PartialReason::DuplicateId);
                assert_eq!(rows.len(), 1);
            }
            other => panic!("expected duplicate partial, got {other:?}"),
        }

        let mm_pages = vec![
            hetzner_page(&[1], 1, true, 3),
            hetzner_page(&[2], 2, false, 3),
        ];
        let mm_pages = &mm_pages;
        match collect_inventory(
            |page| Box::pin(async move { Ok(mm_pages[(page - 1) as usize].clone()) }),
            hetzner::parse_server_page,
            |row: &VpsInstance| row.id.clone(),
        )
        .await
        {
            Inventory::Partial { rows, reason } => {
                assert_eq!(reason, PartialReason::TotalMismatch);
                assert_eq!(rows.len(), 2);
            }
            other => panic!("expected mismatch partial, got {other:?}"),
        }

        let capped = collect_inventory(
            |page| Box::pin(async move { Ok(hetzner_page(&[i64::from(page)], page, true, 0)) }),
            hetzner::parse_server_page,
            |row: &VpsInstance| row.id.clone(),
        )
        .await;
        assert!(matches!(
            capped,
            Inventory::Partial {
                reason: PartialReason::PageCap,
                ..
            }
        ));

        let failed = collect_inventory(
            |page| {
                Box::pin(async move {
                    if page == 1 {
                        Ok(hetzner_page(&[1], 1, true, 2))
                    } else {
                        Err(anyhow!("fixture fetch failure"))
                    }
                })
            },
            hetzner::parse_server_page,
            |row: &VpsInstance| row.id.clone(),
        )
        .await;
        match failed {
            Inventory::Unknown(reason) => assert!(reason.contains("fixture fetch failure")),
            other => panic!("expected unknown, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn inventory_row_cap_is_typed_partial() {
        let ids: Vec<i64> = (1..=(MAX_INVENTORY_ROWS as i64 + 1)).collect();
        let ids = &ids;
        let inv = collect_inventory(
            |page| Box::pin(async move { Ok(hetzner_page(ids, page, false, ids.len() as u64)) }),
            hetzner::parse_server_page,
            |row: &VpsInstance| row.id.clone(),
        )
        .await;
        assert!(matches!(
            inv,
            Inventory::Partial {
                reason: PartialReason::RowCap,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn inventory_budget_expiry_is_typed_partial_with_rows_so_far() {
        let inv = collect_inventory_with_budget(
            Duration::from_millis(50),
            |page| {
                Box::pin(async move {
                    if page == 1 {
                        Ok(hetzner_page(&[1], 1, true, 2))
                    } else {
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        Ok(hetzner_page(&[2], 2, false, 2))
                    }
                })
            },
            hetzner::parse_server_page,
            |row: &VpsInstance| row.id.clone(),
        )
        .await;
        match inv {
            Inventory::Partial { rows, reason } => {
                assert_eq!(reason, PartialReason::Budget);
                assert_eq!(rows.len(), 1);
            }
            other => panic!("expected budget partial, got {other:?}"),
        }
    }

    #[test]
    fn inventory_into_complete_keeps_legacy_messages_and_round_trips() {
        let complete: Inventory<u8> = Inventory::Complete(vec![1, 2]);
        assert!(complete.is_complete());
        assert_eq!(complete.into_complete().unwrap(), vec![1, 2]);

        let partial: Inventory<u8> = Inventory::Partial {
            rows: vec![1],
            reason: PartialReason::PageCap,
        };
        assert!(!partial.is_complete());
        assert_eq!(
            partial.into_complete().unwrap_err().to_string(),
            "inventory exceeds the page cap; refusing a partial list"
        );
        let budget: Inventory<u8> = Inventory::Partial {
            rows: vec![],
            reason: PartialReason::Budget,
        };
        assert_eq!(
            budget.into_complete().unwrap_err().to_string(),
            "inventory listing exceeded the 120 second budget; refusing a partial list"
        );
        let unknown: Inventory<u8> = Inventory::Unknown("boom".into());
        assert!(!unknown.is_complete());
        assert_eq!(unknown.into_complete().unwrap_err().to_string(), "boom");
    }

    #[tokio::test]
    async fn ssh_key_lookup_finds_key_on_second_page() {
        let pages = vec![
            serde_json::json!({"ssh_keys": [{"id": 10, "public_key": "ssh-ed25519 AAAA first"}],
                "meta": {"pagination": {"page": 1, "per_page": 50, "previous_page": null,
                    "next_page": 2, "last_page": 2, "total_entries": 2}}}),
            serde_json::json!({"ssh_keys": [{"id": 11, "public_key": "ssh-ed25519 BBBB managed"}],
                "meta": {"pagination": {"page": 2, "per_page": 50, "previous_page": 1,
                    "next_page": null, "last_page": 2, "total_entries": 2}}}),
        ];
        let pages = &pages;
        let keys = collect_pages(
            |page| Box::pin(async move { Ok(pages[(page - 1) as usize].clone()) }),
            hetzner::parse_ssh_key_page,
            |key: &(i64, String)| key.0.to_string(),
        )
        .await
        .unwrap();
        assert_eq!(
            matching_ssh_key(keys, "ssh-ed25519 BBBB different-comment"),
            Some(11)
        );
    }

    #[test]
    fn kind_parse_and_defaults() {
        assert_eq!(VpsKind::parse("hetzner"), Some(VpsKind::Hetzner));
        assert_eq!(VpsKind::parse(" hetzner "), Some(VpsKind::Hetzner));
        assert_eq!(VpsKind::parse("digitalocean"), Some(VpsKind::DigitalOcean));
        assert_eq!(VpsKind::parse("sprites"), None);
        assert!(is_vps_provider("hetzner"));
        assert!(is_vps_provider("digitalocean"));
        assert!(!is_vps_provider("daytona"));
        assert_eq!(VpsKind::Hetzner.token_env_default(), "HCLOUD_TOKEN");
        assert_eq!(
            VpsKind::DigitalOcean.token_env_default(),
            "DIGITALOCEAN_TOKEN"
        );
        assert_eq!(VpsKind::DigitalOcean.as_str(), "digitalocean");
    }

    #[test]
    fn digitalocean_spec_defaults_route_through_shaper() {
        let spec = VpsSpec {
            kind: VpsKind::DigitalOcean,
            api_base: String::new(),
            token: "t".into(),
            name: "n".into(),
            region: String::new(),
            size: String::new(),
            image: String::new(),
            max_instances: 0,
            max_lifetime_secs: 0,
            key_path: "/k".into(),
            pubkey: TEST_PUBKEY.into(),
            skip_ready_wait: true,
        };
        assert_eq!(spec.api_base(), digitalocean::DEFAULT_API_BASE);
        let resolved = spec.admit_resolved(&test_labels()).unwrap();
        assert_eq!(resolved.region, "nyc3");
        assert_eq!(resolved.size, "s-1vcpu-2gb");
        assert_eq!(resolved.image, "ubuntu-24-04-x64");
        assert!(!resolved.is_snapshot);
        // Snapshot template still flips the keys-only cloud-init flag.
        let snap = VpsSpec {
            image: "snapshot:555".into(),
            ..spec.clone()
        };
        let resolved = snap.admit_resolved(&test_labels()).unwrap();
        assert_eq!(
            (resolved.image.as_str(), resolved.is_snapshot),
            ("555", true)
        );
        // `size = "auto"` is the documented spelling of the vendor default.
        let auto = VpsSpec {
            size: "auto".into(),
            ..spec
        };
        assert_eq!(
            auto.admit_resolved(&test_labels()).unwrap().size,
            "s-1vcpu-2gb"
        );
    }

    /// A structurally valid (throwaway) ed25519 public key.
    const TEST_PUBKEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIgVgF3FLyN2aHUalBpkk3cMVfTgD+7TrbdfTAcSvLvB thegn";

    fn test_labels() -> BTreeMap<String, String> {
        let mut labels = BTreeMap::new();
        labels.insert(MANAGED_KEY.into(), MANAGED_VAL.into());
        labels.insert(HOST_KEY.into(), host_label());
        labels
    }

    #[test]
    fn malformed_snapshot_or_prefixed_image_never_falls_back_to_the_base_image() {
        for image in [
            "snapshot:",
            "snapshot:x",
            "snapshot:0",
            "image:ubuntu-24.04",
        ] {
            let spec = VpsSpec {
                kind: VpsKind::Hetzner,
                api_base: String::new(),
                token: "t".into(),
                name: "n".into(),
                region: String::new(),
                size: String::new(),
                image: image.into(),
                max_instances: 0,
                max_lifetime_secs: 0,
                key_path: "/k".into(),
                pubkey: TEST_PUBKEY.into(),
                skip_ready_wait: true,
            };
            assert!(spec.admit_resolved(&test_labels()).is_err(), "{image:?}");
        }
    }

    #[test]
    fn same_pubkey_ignores_comment() {
        assert!(same_pubkey(
            "ssh-ed25519 AAAAC3 thegn",
            "ssh-ed25519 AAAAC3 imported-2024"
        ));
        assert!(!same_pubkey("ssh-ed25519 AAAAC3 x", "ssh-ed25519 BBBBB4 x"));
        assert!(!same_pubkey("garbage", "ssh-ed25519 AAAAC3 x"));
    }

    #[test]
    fn spec_defaults_fill_region_size_image_and_cap() {
        let spec = VpsSpec {
            kind: VpsKind::Hetzner,
            api_base: String::new(),
            token: "t".into(),
            name: "n".into(),
            region: String::new(),
            size: String::new(),
            image: String::new(),
            max_instances: 0,
            max_lifetime_secs: 0,
            key_path: "/k".into(),
            pubkey: TEST_PUBKEY.into(),
            skip_ready_wait: true,
        };
        assert_eq!(spec.api_base(), hetzner::DEFAULT_API_BASE);
        let resolved = spec.admit_resolved(&test_labels()).unwrap();
        assert_eq!(resolved.region, "fsn1");
        assert_eq!(resolved.size, "cx23");
        assert_eq!(resolved.image, "ubuntu-24.04");
        assert!(!resolved.is_snapshot);
        assert_eq!(
            spec.max_instances(),
            5,
            "0 means the default cap, not unlimited"
        );
        // Snapshot template flips the is_snapshot flag (keys-only cloud-init).
        let snap = VpsSpec {
            image: "snapshot:777".into(),
            ..spec
        };
        let resolved = snap.admit_resolved(&test_labels()).unwrap();
        assert_eq!(
            (resolved.image.as_str(), resolved.is_snapshot),
            ("777", true)
        );
    }

    #[test]
    fn host_label_is_stable_and_short() {
        let a = host_label();
        assert_eq!(a, host_label(), "stable per host");
        assert_eq!(a.len(), 10);
    }

    #[test]
    fn shutdown_poll_requires_an_explicit_stopped_state() {
        assert!(!poll_stopped(hetzner::parse_power_state(
            &serde_json::json!({})
        )));
        assert!(!poll_stopped(hetzner::parse_power_state(
            &serde_json::json!({"server": {"status": "running"}})
        )));
        assert!(!poll_stopped(hetzner::parse_power_state(
            &serde_json::json!({"server": {"status": "stopping"}})
        )));
        assert!(poll_stopped(hetzner::parse_power_state(
            &serde_json::json!({"server": {"status": "off"}})
        )));
        assert!(!poll_stopped(digitalocean::parse_power_state(
            &serde_json::json!({"droplet": {"status": "active"}})
        )));
        assert!(!poll_stopped(digitalocean::parse_power_state(
            &serde_json::json!({"droplet": {"status": "new"}})
        )));
        assert!(poll_stopped(digitalocean::parse_power_state(
            &serde_json::json!({"droplet": {"status": "off"}})
        )));
        assert!(!poll_stopped(digitalocean::parse_power_state(
            &serde_json::json!({})
        )));
    }

    #[tokio::test]
    async fn destroy_rejects_unsafe_name_before_custody_or_http() {
        let provider = VpsProvider::new(VpsSpec {
            kind: VpsKind::Hetzner,
            api_base: "http://127.0.0.1:1".into(),
            token: "unused".into(),
            name: "safe-name".into(),
            region: String::new(),
            size: String::new(),
            image: String::new(),
            max_instances: 0,
            max_lifetime_secs: 0,
            key_path: "/tmp/nonexistent-managed-key".into(),
            pubkey: TEST_PUBKEY.into(),
            skip_ready_wait: true,
        });
        let error = provider.destroy("../x").await.unwrap_err();
        assert!(error.to_string().contains("invalid provider name"));
    }

    #[tokio::test]
    async fn resolve_ip_rejects_unsafe_name_before_http() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let provider = VpsProvider::new(VpsSpec {
            kind: VpsKind::Hetzner,
            api_base: base,
            token: "unused".into(),
            name: "safe-name".into(),
            region: String::new(),
            size: String::new(),
            image: String::new(),
            max_instances: 0,
            max_lifetime_secs: 0,
            key_path: "/tmp/nonexistent-managed-key".into(),
            pubkey: TEST_PUBKEY.into(),
            skip_ready_wait: true,
        });

        let result = tokio::time::timeout(
            std::time::Duration::from_millis(300),
            provider.resolve_ip("../x"),
        )
        .await;
        let error = match result {
            Ok(Err(error)) => error,
            other => panic!("unsafe name should fail before timeout: {other:?}"),
        };
        assert!(error.to_string().contains("invalid provider name"));
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[tokio::test]
    async fn vps_rejects_non_loopback_http_before_connecting() {
        let provider = VpsProvider::new(VpsSpec {
            kind: VpsKind::Hetzner,
            api_base: "http://203.0.113.5".into(),
            token: "unused".into(),
            name: "safe-name".into(),
            region: String::new(),
            size: String::new(),
            image: String::new(),
            max_instances: 0,
            max_lifetime_secs: 0,
            key_path: "/tmp/nonexistent-managed-key".into(),
            pubkey: TEST_PUBKEY.into(),
            skip_ready_wait: true,
        });
        let error = provider.list().await.unwrap_err();
        assert!(error.to_string().contains("must use https"));
    }

    #[tokio::test]
    async fn vps_waits_for_control_gate_before_opening_connection() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let authority = crate::provider::authority_key(&base).unwrap();
        let permits: Vec<_> = (0..crate::provider::CONTROL_PER_AUTHORITY_CONCURRENCY)
            .map(|_| {
                crate::provider::CONTROL_GATE
                    .try_acquire(&authority)
                    .unwrap()
            })
            .collect();
        let provider = VpsProvider::new(VpsSpec {
            kind: VpsKind::Hetzner,
            api_base: base,
            token: "unused".into(),
            name: "safe-name".into(),
            region: String::new(),
            size: String::new(),
            image: String::new(),
            max_instances: 0,
            max_lifetime_secs: 0,
            key_path: "/tmp/nonexistent-managed-key".into(),
            pubkey: TEST_PUBKEY.into(),
            skip_ready_wait: true,
        });
        let result =
            tokio::time::timeout(std::time::Duration::from_millis(300), provider.list()).await;
        assert!(
            result.is_err(),
            "request should wait for an available permit"
        );
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        drop(permits);
    }

    #[tokio::test]
    async fn destroy_lookup_failure_keeps_ledger_and_custody() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-vps-lost";
        registry::write(&registry::VpsRecord {
            name: name.into(),
            provider: "hetzner".into(),
            state: "creating".into(),
            instance_id: String::new(),
            ip: String::new(),
            created_at: 1,
            intent_id: None,
            owner: String::new(),
            account: String::new(),
            worktree: String::new(),
        })
        .unwrap();
        let spec_key_path = std::path::Path::new("/tmp/nonexistent-managed-key");
        let provider = VpsProvider::new(VpsSpec {
            kind: VpsKind::Hetzner,
            api_base: "http://127.0.0.1:1".into(),
            token: "unused".into(),
            name: name.into(),
            region: String::new(),
            size: String::new(),
            image: String::new(),
            max_instances: 0,
            max_lifetime_secs: 0,
            key_path: spec_key_path.into(),
            pubkey: TEST_PUBKEY.into(),
            skip_ready_wait: true,
        });

        let error = match provider.destroy(name).await {
            Ok(()) => panic!("inventory failure must refuse destroy"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("cannot confirm"));
        assert_eq!(
            registry::read(name).map(|record| record.state),
            Some("creating".into())
        );
        assert!(
            thegn_core::managed_ssh::read(
                "hetzner",
                &thegn_core::managed_ssh::account_label(spec_key_path),
                name,
            )
            .unwrap()
            .is_none()
        );
    }

    #[tokio::test]
    async fn owner_mismatch_refuses_ensure_exists_before_http() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-vps-owner-check";
        let provider = VpsProvider::new(VpsSpec {
            kind: VpsKind::Hetzner,
            api_base: "http://127.0.0.1:1".into(),
            token: "unused".into(),
            name: name.into(),
            region: String::new(),
            size: String::new(),
            image: String::new(),
            max_instances: 5,
            max_lifetime_secs: 0,
            key_path: "/tmp/nonexistent-managed-key".into(),
            pubkey: TEST_PUBKEY.into(),
            skip_ready_wait: true,
        })
        .with_credential_ref("test-account-a")
        .with_owner(registry::worktree_owner(b"/worktree/owner-b"));
        let key = provider
            .scoped_key(name, Some(controller::controller_id().unwrap()))
            .await
            .unwrap();
        let record = registry::ScopedRecord::new(
            key,
            registry::VpsRecord {
                name: name.into(),
                provider: "hetzner".into(),
                state: "ready".into(),
                instance_id: "instance-1".into(),
                ip: "192.0.2.1".into(),
                created_at: 1,
                intent_id: None,
                owner: registry::worktree_owner(b"/worktree/owner-a"),
                account: provider.account().unwrap(),
                worktree: String::new(),
            },
        )
        .unwrap();
        registry::refresh_scoped_address_at(&registry::dir(), &record.key, None, &record).unwrap();

        let error = crate::provider::Provider::Vps(provider)
            .ensure_exists(name)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("bound to a different worktree"));
    }

    async fn fake_hetzner_server(
        delete_status: u16,
        still_listed: bool,
        listed_id: u64,
        list_status: u16,
    ) -> (
        String,
        tokio::task::JoinHandle<()>,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let requests = std::sync::Arc::new(AtomicUsize::new(0));
        let server_requests = std::sync::Arc::clone(&requests);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let requests = std::sync::Arc::clone(&server_requests);
                tokio::spawn(async move {
                    requests.fetch_add(1, Ordering::SeqCst);
                    let mut buf = vec![0_u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]);
                    let first = request.lines().next().unwrap_or_default();
                    let mut fields = first.split(' ');
                    let method = fields.next().unwrap_or_default();
                    let path = fields.next().unwrap_or_default();
                    let (code, body) = if method == "DELETE" && path == "/servers/42" {
                        (delete_status, "{}".to_string())
                    } else if method == "GET" && path.starts_with("/servers?") {
                        let (code, servers, total) = if list_status == 200 && still_listed {
                            (
                                list_status,
                                format!(
                                    r#"[{{"id":{listed_id},"name":"tg-vps-destroy-proof","status":"running","public_net":{{"ipv4":{{"ip":"192.0.2.42"}}}},"labels":{{}}}}]"#
                                ),
                                1,
                            )
                        } else {
                            (list_status, "[]".to_string(), 0)
                        };
                        let body = if code == 200 {
                            format!(
                                r#"{{"servers":{servers},"meta":{{"pagination":{{"next_page":null,"total_entries":{total}}}}}}}"#
                            )
                        } else {
                            "{}".to_string()
                        };
                        (code, body)
                    } else {
                        (500, "{}".to_string())
                    };
                    let response = format!(
                        "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    if let Err(error) = sock.write_all(response.as_bytes()).await {
                        tracing::debug!(%error, "best-effort test server response write");
                    }
                    if let Err(error) = sock.flush().await {
                        tracing::debug!(%error, "best-effort test server response flush");
                    }
                });
            }
        });
        (base, handle, requests)
    }

    fn destroy_test_provider(name: &str, api_base: String) -> VpsProvider {
        VpsProvider::new(VpsSpec {
            kind: VpsKind::Hetzner,
            api_base,
            token: "unused".into(),
            name: name.into(),
            region: String::new(),
            size: String::new(),
            image: String::new(),
            max_instances: 0,
            max_lifetime_secs: 0,
            key_path: "/tmp/nonexistent-managed-key".into(),
            pubkey: TEST_PUBKEY.into(),
            skip_ready_wait: true,
        })
    }

    fn write_destroy_test_record(name: &str) {
        registry::write(&registry::VpsRecord {
            name: name.into(),
            provider: "hetzner".into(),
            state: "creating".into(),
            instance_id: "42".into(),
            ip: String::new(),
            created_at: 1,
            intent_id: None,
            owner: String::new(),
            account: String::new(),
            worktree: String::new(),
        })
        .unwrap();
    }

    #[tokio::test]
    async fn destroy_keeps_ledger_while_inventory_still_lists_the_instance() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-vps-destroy-proof";
        write_destroy_test_record(name);
        let (base, _server, _) = fake_hetzner_server(200, true, 42, 200).await;
        let provider = destroy_test_provider(name, base);

        let error = match provider.destroy(name).await {
            Ok(()) => panic!("destroy must refuse while inventory still lists the instance"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("still lists the instance"));
        assert_eq!(
            registry::read(name).map(|record| record.instance_id),
            Some("42".into())
        );
    }

    #[tokio::test]
    async fn destroy_keeps_ledger_when_absence_cannot_be_confirmed() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-vps-destroy-proof";
        write_destroy_test_record(name);
        let (base, _server, _) = fake_hetzner_server(404, false, 42, 500).await;
        let provider = destroy_test_provider(name, base);

        let error = match provider.destroy(name).await {
            Ok(()) => panic!("destroy must refuse when inventory cannot confirm absence"),
            Err(error) => error,
        };
        assert!(
            error
                .to_string()
                .contains("cannot confirm the instance is gone")
        );
        assert_eq!(
            registry::read(name).map(|record| record.instance_id),
            Some("42".into())
        );
    }

    #[tokio::test]
    async fn destroy_confirmation_preserves_typed_auth_refusal_and_ledger() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-vps-destroy-proof";
        write_destroy_test_record(name);
        let (base, _server, _) = fake_hetzner_server(404, false, 42, 401).await;
        let provider = destroy_test_provider(name, base);

        let error = provider.destroy(name).await.unwrap_err();
        assert!(
            error
                .downcast_ref::<crate::provider::ProviderAuthExpired>()
                .is_some()
        );
        assert!(error.to_string().contains("keeping the ledger record"));
        assert_eq!(
            registry::read(name).map(|record| record.instance_id),
            Some("42".into())
        );
    }

    #[tokio::test]
    async fn destroy_retires_ledger_after_inventory_confirms_absence() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-vps-destroy-proof";
        write_destroy_test_record(name);
        let (base, _server, _) = fake_hetzner_server(200, false, 42, 200).await;
        let provider = destroy_test_provider(name, base);

        // Positive control: this also passes before the absence-proof change.
        assert!(provider.destroy(name).await.is_ok());
        assert!(registry::read(name).is_none());
    }

    #[tokio::test]
    async fn destroy_retargets_stale_registry_id_to_same_named_instance() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-vps-destroy-proof";
        write_destroy_test_record(name);
        let (base, _server, _) = fake_hetzner_server(404, true, 84, 200).await;
        let provider = destroy_test_provider(name, base);

        let error = match provider.destroy(name).await {
            Ok(()) => {
                panic!("destroy must retain the ledger while the same-named instance remains")
            }
            Err(error) => error,
        };
        assert!(error.to_string().contains("retargeting the next destroy"));
        assert_eq!(
            registry::read(name).map(|record| record.instance_id),
            Some("84".into()),
            "a name match under a different vendor id retargets the next destroy"
        );
    }

    fn ledger_record(
        name: &str,
        provider: &str,
        ip: &str,
        instance_id: &str,
    ) -> registry::VpsRecord {
        registry::VpsRecord {
            name: name.into(),
            provider: provider.into(),
            state: "ready".into(),
            instance_id: instance_id.into(),
            ip: ip.into(),
            created_at: 1,
            intent_id: None,
            owner: String::new(),
            account: String::new(),
            worktree: String::new(),
        }
    }

    #[tokio::test]
    async fn resolve_ip_ignores_a_ledger_address_written_by_another_provider() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-vps-shared-name";
        registry::write(&ledger_record(name, "fly", "192.0.2.9", "fly-machine")).unwrap();
        let provider = destroy_test_provider(name, "http://127.0.0.1:1".into());

        let resolved = provider.resolve_ip(name).await;
        assert!(
            !matches!(resolved.as_deref(), Ok("192.0.2.9")),
            "a Fly ledger address must not be used as the Hetzner instance address: {resolved:?}"
        );
    }

    #[tokio::test]
    async fn resolve_ip_ignores_a_ledger_address_of_another_account() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-vps-other-account";
        let mut record = ledger_record(name, "hetzner", "192.0.2.10", "7");
        record.account = "acct1-someone-else".into();
        registry::write(&record).unwrap();
        let provider = destroy_test_provider(name, "http://127.0.0.1:1".into())
            .with_credential_ref("HCLOUD_TOKEN");

        let resolved = provider.resolve_ip(name).await;
        assert!(
            !matches!(resolved.as_deref(), Ok("192.0.2.10")),
            "another account's ledger address must not be trusted: {resolved:?}"
        );
    }

    #[tokio::test]
    async fn resolve_ip_caches_addresses_per_instance_name() {
        let _state = thegn_core::testenv::IsolatedState::new();
        registry::write(&ledger_record("tg-vps-a", "hetzner", "192.0.2.1", "1")).unwrap();
        registry::write(&ledger_record("tg-vps-b", "hetzner", "192.0.2.2", "2")).unwrap();
        let provider = destroy_test_provider("tg-vps-a", "http://127.0.0.1:1".into());

        assert_eq!(provider.resolve_ip("tg-vps-a").await.unwrap(), "192.0.2.1");
        assert_eq!(provider.resolve_ip("tg-vps-b").await.unwrap(), "192.0.2.2");
    }

    #[tokio::test]
    async fn destroy_forgets_the_cached_address() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-vps-destroy-proof";
        registry::write(&ledger_record(name, "hetzner", "192.0.2.7", "42")).unwrap();
        let (base, _server, _) = fake_hetzner_server(200, false, 42, 200).await;
        let provider = destroy_test_provider(name, base);
        assert_eq!(provider.resolve_ip(name).await.unwrap(), "192.0.2.7");

        provider.destroy(name).await.unwrap();

        let resolved = provider.resolve_ip(name).await;
        assert!(
            resolved.is_err(),
            "a destroyed instance's address must not be served from the cache: {resolved:?}"
        );
    }

    #[tokio::test]
    async fn destroy_refuses_a_ledger_record_of_another_provider() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-vps-destroy-proof";
        registry::write(&ledger_record(name, "fly", "192.0.2.8", "42")).unwrap();
        let (base, _server, _) = fake_hetzner_server(200, false, 42, 200).await;
        let provider = destroy_test_provider(name, base);

        let error = match provider.destroy(name).await {
            Ok(()) => panic!("a Fly ledger record must not be deleted through Hetzner"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("belongs to provider fly"));
        assert_eq!(
            registry::read(name).map(|record| record.provider),
            Some("fly".into())
        );
    }

    #[tokio::test]
    async fn resolve_ip_preserves_a_foreign_row_after_successful_inventory_lookup() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-vps-destroy-proof";
        registry::write(&ledger_record(name, "fly", "", "fly-machine")).unwrap();
        let (base, _server, _) = fake_hetzner_server(200, true, 42, 200).await;
        let provider = destroy_test_provider(name, base);

        assert_eq!(provider.resolve_ip(name).await.unwrap(), "192.0.2.42");
        assert_eq!(
            registry::read(name).map(|record| (record.provider, record.instance_id)),
            Some(("fly".into(), "fly-machine".into()))
        );
    }

    #[tokio::test]
    async fn destroy_refuses_a_ledger_record_of_another_account() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-vps-destroy-proof";
        let key_path = std::path::Path::new("/tmp/nonexistent-managed-key");
        let provider = destroy_test_provider(name, "http://127.0.0.1:1".into())
            .with_credential_ref("HCLOUD_TOKEN");
        let mut record = ledger_record(name, "hetzner", "192.0.2.8", "42");
        record.account = "acct1-another-account".into();
        registry::write(&record).unwrap();
        let custody_account = thegn_core::managed_ssh::account_label(key_path);
        thegn_core::managed_ssh::record_authorized(
            "hetzner",
            &custody_account,
            name,
            key_path,
            TEST_PUBKEY,
        )
        .unwrap();

        let error = provider.destroy(name).await.unwrap_err();
        assert!(error.to_string().contains("another provider account"));
        assert_eq!(
            registry::read(name).map(|record| record.instance_id),
            Some("42".into())
        );
        assert!(
            thegn_core::managed_ssh::read("hetzner", &custody_account, name)
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn resolve_started_before_destroy_cannot_restore_the_deleted_address() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-vps-destroy-proof";
        let controller_id = controller::controller_id().unwrap();
        let server_controller_id = controller_id.clone();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let request_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let started_tx = std::sync::Arc::new(tokio::sync::Mutex::new(Some(started_tx)));
            let release_rx = std::sync::Arc::new(tokio::sync::Mutex::new(Some(release_rx)));
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let request_count = request_count.clone();
                let started_tx = started_tx.clone();
                let release_rx = release_rx.clone();
                let server_controller_id = server_controller_id.clone();
                tokio::spawn(async move {
                    let mut bytes = vec![0_u8; 8192];
                    let length = socket.read(&mut bytes).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&bytes[..length]);
                    let first = request.lines().next().unwrap_or_default();
                    let response = if first.starts_with("DELETE /servers/42 ") {
                        (200, "{}".to_string())
                    } else if first.starts_with("GET /servers?") {
                        let ordinal =
                            request_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if ordinal == 0 {
                            if let Some(sender) = started_tx.lock().await.take() {
                                let _ = sender.send(());
                            }
                            if let Some(receiver) = release_rx.lock().await.take() {
                                let _ = receiver.await;
                            }
                            (
                                200,
                                format!(
                                    r#"{{"servers":[{{"id":42,"name":"tg-vps-destroy-proof","status":"running","public_net":{{"ipv4":{{"ip":"192.0.2.42"}}}},"labels":{{"tg-ctl":"{server_controller_id}"}}}}],"meta":{{"pagination":{{"next_page":null,"total_entries":1}}}}}}"#
                                ),
                            )
                        } else {
                            (200, r#"{"servers":[],"meta":{"pagination":{"next_page":null,"total_entries":0}}}"#.to_string())
                        }
                    } else {
                        (500, "{}".to_string())
                    };
                    let (code, body) = response;
                    let output = format!(
                        "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(output.as_bytes()).await;
                });
            }
        });
        let provider = std::sync::Arc::new(
            destroy_test_provider(name, base).with_credential_ref("test-account-a"),
        );
        let key = provider
            .scoped_key(name, Some(controller_id))
            .await
            .unwrap();
        let record = registry::ScopedRecord::new(
            key.clone(),
            registry::VpsRecord {
                name: name.into(),
                provider: "hetzner".into(),
                state: "ready".into(),
                instance_id: "42".into(),
                ip: String::new(),
                created_at: 1,
                intent_id: None,
                owner: String::new(),
                account: provider.account().unwrap(),
                worktree: String::new(),
            },
        )
        .unwrap();
        registry::reserve_scoped_at(&registry::dir(), &record, 1).unwrap();
        let resolving_provider = provider.clone();
        let resolving = tokio::spawn(async move { resolving_provider.resolve_ip(name).await });
        tokio::time::timeout(Duration::from_secs(2), started_rx)
            .await
            .expect("resolve request started")
            .unwrap();
        provider.destroy(name).await.unwrap();
        release_tx.send(()).unwrap();
        assert!(resolving.await.unwrap().is_err());
        assert!(
            registry::read_scoped_at(&registry::dir(), &key)
                .unwrap()
                .is_none()
        );
        assert!(provider.resolve_ip(name).await.is_err());
        server.abort();
    }

    #[tokio::test]
    async fn destroy_refuses_ledger_record_of_another_provider_account() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-vps-destroy-proof";
        write_destroy_test_record(name);
        let (base, _server, requests) = fake_hetzner_server(404, false, 42, 200).await;
        let account_a =
            destroy_test_provider(name, base.clone()).with_credential_ref("hetzner-account-a");
        let account_a_value = account_a.account().unwrap();
        let mut record = registry::read(name).unwrap();
        record.account.clone_from(&account_a_value);
        registry::write(&record).unwrap();
        let custody_dir = thegn_core::managed_ssh::dir();
        let key_path = std::path::Path::new("/tmp/nonexistent-managed-key");
        thegn_core::managed_ssh::record_authorized_at(
            &custody_dir,
            &thegn_core::managed_ssh::AuthorizedKeyRecord {
                provider: "hetzner".into(),
                account: thegn_core::managed_ssh::account_label(key_path),
                instance: name.into(),
                key_path: key_path.to_path_buf(),
                key_fingerprint: "SHA256:test".into(),
                authorized_at: 1,
                generation: 0,
                proxy_worktree: None,
                rotation_recovery: None,
            },
        )
        .unwrap();
        // Both credential references use the same fake API authority, but
        // identify different provider accounts.
        let provider = destroy_test_provider(name, base).with_credential_ref("hetzner-account-b");
        assert_ne!(provider.account().unwrap(), account_a_value);

        let error = match provider.destroy(name).await {
            Ok(()) => panic!("destroy must refuse another account's ledger record"),
            Err(error) => error,
        };
        assert!(
            format!("{error:#}").contains("different provider account"),
            "{error:#}"
        );
        assert_eq!(
            registry::read(name).map(|record| (record.instance_id, record.account)),
            Some(("42".into(), account_a_value))
        );
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(
            thegn_core::managed_ssh::read(
                "hetzner",
                &thegn_core::managed_ssh::account_label(key_path),
                name
            )
            .unwrap()
            .is_some()
        );
    }

    async fn destroy_preserves_a_foreign_row_while_inventory_is_pending(instance_listed: bool) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-vps-destroy-proof";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (request_tx, request_rx) = tokio::sync::oneshot::channel();
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let mut request_tx = Some(request_tx);
            let mut reply_rx = Some(reply_rx);
            let request_count = if instance_listed { 3 } else { 1 };
            for request_index in 0..request_count {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0_u8; 8192];
                let n = sock.read(&mut buf).await.unwrap();
                let request = String::from_utf8_lossy(&buf[..n]);
                let first = request.lines().next().unwrap_or_default();
                let mut fields = first.split(' ');
                let method = fields.next().unwrap_or_default();
                if request_index == 0 {
                    assert_eq!(method, "GET");
                    assert!(request_tx.take().unwrap().send(()).is_ok());
                    reply_rx.take().unwrap().await.unwrap();
                }
                let (code, body) = if method == "DELETE" {
                    (404, "{}".to_owned())
                } else if instance_listed {
                    (
                        200,
                        r#"{"servers":[{"id":84,"name":"tg-vps-destroy-proof","status":"running","labels":{}}],"meta":{"pagination":{"next_page":null,"total_entries":1}}}"#.to_owned(),
                    )
                } else {
                    (
                        200,
                        r#"{"servers":[],"meta":{"pagination":{"next_page":null,"total_entries":0}}}"#.to_owned(),
                    )
                };
                let response = format!(
                    "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(response.as_bytes()).await.unwrap();
                sock.flush().await.unwrap();
            }
        });
        let provider =
            destroy_test_provider(name, base.clone()).with_credential_ref("hetzner-account-b");
        let destroy_name = name.to_owned();
        let destroy = tokio::spawn(async move { provider.destroy(&destroy_name).await });
        tokio::time::timeout(Duration::from_secs(2), request_rx)
            .await
            .expect("destroy request started")
            .unwrap();

        let account_a = destroy_test_provider(name, base)
            .with_credential_ref("hetzner-account-a")
            .account()
            .unwrap();
        write_destroy_test_record(name);
        let mut foreign = registry::read(name).unwrap();
        foreign.account = account_a;
        registry::write(&foreign).unwrap();
        let key_path = std::path::Path::new("/tmp/nonexistent-managed-key");
        let custody_account = thegn_core::managed_ssh::account_label(key_path);
        thegn_core::managed_ssh::record_authorized_at(
            &thegn_core::managed_ssh::dir(),
            &thegn_core::managed_ssh::AuthorizedKeyRecord {
                provider: "hetzner".into(),
                account: custody_account.clone(),
                instance: name.into(),
                key_path: key_path.to_path_buf(),
                key_fingerprint: "SHA256:test".into(),
                authorized_at: 1,
                generation: 0,
                proxy_worktree: None,
                rotation_recovery: None,
            },
        )
        .unwrap();

        assert!(reply_tx.send(()).is_ok());
        let result = destroy.await.unwrap();
        if instance_listed {
            let error = result.unwrap_err();
            assert!(
                error.to_string().contains("retargeting the next destroy"),
                "{error:#}"
            );
        } else {
            result.unwrap();
        }
        server.await.unwrap();
        assert_eq!(registry::read(name), Some(foreign));
        assert!(
            thegn_core::managed_ssh::read("hetzner", &custody_account, name)
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn destroy_does_not_remove_a_foreign_row_inserted_during_empty_inventory() {
        destroy_preserves_a_foreign_row_while_inventory_is_pending(false).await;
    }

    #[tokio::test]
    async fn destroy_does_not_retarget_a_foreign_row_inserted_during_inventory() {
        destroy_preserves_a_foreign_row_while_inventory_is_pending(true).await;
    }

    #[tokio::test]
    async fn create_cancellation_cleans_the_intent_off_runtime_during_key_lookup() {
        use tokio::io::AsyncReadExt;

        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-vps-cancel-key-lookup";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (request_tx, request_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0_u8; 8192];
            let n = sock.read(&mut buf).await.unwrap();
            assert!(n > 0, "request bytes");
            assert!(request_tx.send(()).is_ok());
            release_rx.await.unwrap();
        });
        let provider = destroy_test_provider(name, base).with_credential_ref("test-account-a");
        let scoped_key = provider
            .scoped_key(name, Some(controller::controller_id().unwrap()))
            .await
            .unwrap();
        let create = tokio::spawn(async move { provider.create().await });
        tokio::time::timeout(Duration::from_secs(2), request_rx)
            .await
            .expect("destroy request started")
            .unwrap();

        let registry_dir = registry::dir();
        let reserve_lock = registry::open_lock_at(&registry_dir, registry::RESERVE_LOCK).unwrap();
        reserve_lock.lock().unwrap();
        let (release_lock_tx, release_lock_rx) = std::sync::mpsc::channel();
        let watchdog = std::thread::spawn(move || {
            let timed_out = release_lock_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .is_err();
            if timed_out {
                tracing::debug!("create-cancellation test watchdog released the reservation lock");
            }
            drop(reserve_lock);
        });
        create.abort();
        assert!(create.await.unwrap_err().is_cancelled());
        let runtime_progress =
            tokio::time::timeout(std::time::Duration::from_secs(2), tokio::task::yield_now()).await;
        assert!(release_lock_tx.send(()).is_ok());
        watchdog.join().unwrap();
        assert!(release_tx.send(()).is_ok());
        server.await.unwrap();
        assert!(
            runtime_progress.is_ok(),
            "intent cleanup blocked the runtime"
        );

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let directory = registry::dir();
                let row_key = scoped_key.clone();
                let row = tokio::task::spawn_blocking(move || {
                    registry::read_scoped_at(&directory, &row_key)
                })
                .await
                .unwrap()
                .unwrap();
                if row.is_none() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn cancelled_create_finalization_finishes_ready_row_and_custody_together() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-vps-finalize-cancel";
        let provider = destroy_test_provider(name, "http://127.0.0.1:1".into())
            .with_credential_ref("test-account-a");
        let key = provider
            .scoped_key(name, Some(controller::controller_id().unwrap()))
            .await
            .unwrap();
        let account = provider.account().unwrap();
        let expected = registry::ScopedRecord::new(
            key.clone(),
            registry::VpsRecord {
                name: name.into(),
                provider: "hetzner".into(),
                state: "creating".into(),
                instance_id: String::new(),
                ip: String::new(),
                created_at: 1,
                intent_id: Some("test-intent".into()),
                owner: String::new(),
                account: account.clone(),
                worktree: String::new(),
            },
        )
        .unwrap();
        registry::reserve_scoped_at(&registry::dir(), &expected, 1).unwrap();
        let ready = registry::ScopedRecord::new(
            key.clone(),
            registry::VpsRecord {
                name: name.into(),
                provider: "hetzner".into(),
                state: "ready".into(),
                instance_id: "42".into(),
                ip: "203.0.113.5".into(),
                created_at: 1,
                intent_id: None,
                owner: String::new(),
                account,
                worktree: String::new(),
            },
        )
        .unwrap();
        let registry_lock =
            registry::open_lock_at(&registry::dir(), registry::RESERVE_LOCK).unwrap();
        registry_lock.lock().unwrap();

        {
            let finalize = provider.finalize_create(ready, expected);
            tokio::pin!(finalize);
            tokio::select! {
                result = &mut finalize => {
                    panic!("finalization unexpectedly passed the held ledger lock: {result:?}");
                },
                _ = tokio::task::yield_now() => {},
            }
        }
        drop(registry_lock);

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let directory = registry::dir();
                let row_key = key.clone();
                let row = tokio::task::spawn_blocking(move || {
                    registry::read_scoped_at(&directory, &row_key)
                })
                .await
                .unwrap()
                .unwrap();
                let custody_name = name.to_owned();
                let custody = tokio::task::spawn_blocking(move || {
                    thegn_core::managed_ssh::read(
                        "hetzner",
                        &thegn_core::managed_ssh::account_label(std::path::Path::new(
                            "/tmp/nonexistent-managed-key",
                        )),
                        &custody_name,
                    )
                })
                .await
                .unwrap()
                .unwrap();
                if row.is_some_and(|record| record.record.state == "ready") && custody.is_some() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn destroy_retires_ledger_record_of_the_same_provider_account() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-vps-destroy-proof";
        write_destroy_test_record(name);
        let (base, _server, _) = fake_hetzner_server(200, false, 42, 200).await;
        let provider = destroy_test_provider(name, base).with_credential_ref("hetzner-account-a");
        let mut record = registry::read(name).unwrap();
        record.account = provider.account().unwrap();
        registry::write(&record).unwrap();

        // Positive control for the account check: a matching account destroys.
        provider.destroy(name).await.unwrap();
        assert!(registry::read(name).is_none());
    }

    #[tokio::test]
    async fn destroy_custody_io_does_not_block_the_runtime_thread() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-vps-destroy-proof";
        registry::write(&registry::VpsRecord {
            name: name.into(),
            provider: "hetzner".into(),
            state: "creating".into(),
            instance_id: String::new(),
            ip: String::new(),
            created_at: 1,
            intent_id: None,
            owner: String::new(),
            account: String::new(),
            worktree: String::new(),
        })
        .unwrap();
        // Hold the custody ledger lock from another thread, as a concurrent
        // thegn process would, for longer than the runtime probe waits.
        let custody_dir = thegn_core::managed_ssh::dir();
        thegn_core::fsperm::ensure_private_dir(&custody_dir).unwrap();
        let custody_dir = thegn_core::fsperm::open_private_dir(&custody_dir).unwrap();
        let lock = custody_dir
            .open_or_create_regular_nofollow(".custody.lock")
            .unwrap();
        lock.lock().unwrap();
        let released = Arc::new(AtomicBool::new(false));
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (held_tx, held_rx) = tokio::sync::oneshot::channel();
        let holder = {
            let released = Arc::clone(&released);
            std::thread::spawn(move || {
                if held_tx.send(()).is_err() {
                    tracing::debug!("custody-lock test holder signal receiver closed");
                }
                if release_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .is_err()
                {
                    tracing::debug!("custody-lock test watchdog released the lock");
                }
                released.store(true, Ordering::SeqCst);
                drop(lock);
            })
        };
        held_rx.await.unwrap();
        // An empty inventory sends destroy straight to the ledger/custody retire.
        let (base, _server, _) = fake_hetzner_server(200, false, 42, 200).await;
        let provider = destroy_test_provider(name, base);

        // The test runtime is single-threaded: if destroy flocks on it, the
        // probe cannot run until the holder lets go.
        let (destroyed, probe_saw_lock_held) = tokio::join!(provider.destroy(name), async {
            tokio::task::yield_now().await;
            !released.load(Ordering::SeqCst)
        });
        assert!(release_tx.send(()).is_ok());
        holder.join().unwrap();
        destroyed.unwrap();
        assert!(
            probe_saw_lock_held,
            "destroy blocked the runtime thread on the custody ledger lock"
        );
        assert!(registry::read(name).is_none());
    }

    async fn fake_json_server(
        route: fn(&str, &str) -> (u16, String),
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0_u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]);
                    let first = request.lines().next().unwrap_or_default();
                    let mut fields = first.split(' ');
                    let method = fields.next().unwrap_or_default();
                    let path = fields.next().unwrap_or_default();
                    let (code, body) = route(method, path);
                    let response = format!(
                        "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    if let Err(error) = sock.write_all(response.as_bytes()).await {
                        tracing::debug!(%error, "best-effort test server response write");
                    }
                    if let Err(error) = sock.flush().await {
                        tracing::debug!(%error, "best-effort test server response flush");
                    }
                });
            }
        });
        (base, handle)
    }

    #[test]
    fn poll_request_timeout_is_none_once_the_budget_is_spent() {
        let budget = std::time::Duration::from_secs(600);
        assert_eq!(poll_request_timeout(budget, budget), None);
        assert_eq!(
            poll_request_timeout(budget, budget + std::time::Duration::from_secs(1)),
            None
        );
        assert_eq!(
            poll_request_timeout(budget, budget - std::time::Duration::from_secs(1)),
            Some(std::time::Duration::from_secs(1))
        );
        assert_eq!(
            poll_request_timeout(budget, std::time::Duration::ZERO),
            Some(crate::provider::CONTROL_TIMEOUT)
        );
    }

    // The poll sleeps min(5s, remaining), so with a sub-5s budget the first
    // poll wakes exactly at the budget edge.
    const EDGE_BUDGET: std::time::Duration = std::time::Duration::from_millis(300);

    #[tokio::test]
    async fn hetzner_snapshot_poll_at_budget_edge_reports_the_budget_error() {
        let (base, _server) = fake_json_server(|method, path| match (method, path) {
            ("POST", "/servers/42/actions/create_image") => (
                201,
                r#"{"action":{"id":7,"command":"create_image","status":"running"},"image":{"id":9}}"#
                    .into(),
            ),
            ("GET", "/servers/42/actions/7") => (
                200,
                r#"{"action":{"id":7,"command":"create_image","status":"running"}}"#.into(),
            ),
            _ => (500, "{}".into()),
        })
        .await;
        let provider = destroy_test_provider("tg-vps-snapshot", base.clone());
        let error = provider
            .snapshot_hetzner_within(&base, "42", "bake", EDGE_BUDGET)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("create_image action 7 timed out after"),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn do_snapshot_poll_at_budget_edge_reports_the_budget_error() {
        let (base, _server) = fake_json_server(|method, path| match (method, path) {
            ("GET", "/droplets/42") => (200, r#"{"droplet":{"snapshot_ids":[]}}"#.into()),
            ("POST", "/droplets/42/actions") => (
                201,
                r#"{"action":{"id":5,"status":"in-progress","type":"snapshot","resource_id":42}}"#
                    .into(),
            ),
            ("GET", "/actions/5") => (
                200,
                r#"{"action":{"id":5,"status":"in-progress","type":"snapshot","resource_id":42}}"#
                    .into(),
            ),
            _ => (500, "{}".into()),
        })
        .await;
        let provider = destroy_test_provider("tg-vps-snapshot", base.clone());
        let error = provider
            .snapshot_do_within(&base, "42", "bake", EDGE_BUDGET)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("snapshot action 5 not complete after"),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn resolve_ip_reads_only_the_exact_scoped_cache_row() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let provider = destroy_test_provider("tg-vps-scoped-cache", "http://127.0.0.1:1".into())
            .with_credential_ref("test-account-a");
        let key = provider
            .scoped_key(
                "tg-vps-scoped-cache",
                Some(controller::controller_id().unwrap()),
            )
            .await
            .unwrap();
        let row = registry::ScopedRecord::new(
            key,
            registry::VpsRecord {
                name: "tg-vps-scoped-cache".into(),
                provider: "hetzner".into(),
                state: "ready".into(),
                instance_id: "server-1".into(),
                ip: "192.0.2.21".into(),
                created_at: 1,
                intent_id: None,
                owner: String::new(),
                account: provider.account().unwrap(),
                worktree: String::new(),
            },
        )
        .unwrap();
        assert!(
            registry::refresh_scoped_address_at(&registry::dir(), &row.key, None, &row).unwrap()
        );

        assert_eq!(
            provider.resolve_ip("tg-vps-scoped-cache").await.unwrap(),
            "192.0.2.21"
        );
    }

    #[tokio::test]
    async fn same_name_scoped_cache_rows_are_separate_by_account() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-vps-scope-split";
        let first = destroy_test_provider(name, "http://127.0.0.1:1".into())
            .with_credential_ref("test-account-a");
        let second = destroy_test_provider(name, "http://127.0.0.1:1".into())
            .with_credential_ref("test-account-b");
        let controller = controller::controller_id().unwrap();
        for (provider, ip) in [(&first, "192.0.2.31"), (&second, "192.0.2.32")] {
            let key = provider
                .scoped_key(name, Some(controller.clone()))
                .await
                .unwrap();
            let row = registry::ScopedRecord::new(
                key.clone(),
                registry::VpsRecord {
                    name: name.into(),
                    provider: "hetzner".into(),
                    state: "ready".into(),
                    instance_id: format!("server-{}", key.account()),
                    ip: ip.into(),
                    created_at: 1,
                    intent_id: None,
                    owner: String::new(),
                    account: key.account().into(),
                    worktree: String::new(),
                },
            )
            .unwrap();
            assert!(
                registry::refresh_scoped_address_at(&registry::dir(), &row.key, None, &row)
                    .unwrap()
            );
        }

        assert_eq!(first.resolve_ip(name).await.unwrap(), "192.0.2.31");
        assert_eq!(second.resolve_ip(name).await.unwrap(), "192.0.2.32");
    }

    #[tokio::test]
    async fn same_name_scoped_cache_rows_are_separate_by_controller() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let name = "tg-vps-controller-split";
        let provider = destroy_test_provider(name, "http://127.0.0.1:1".into())
            .with_credential_ref("test-account-a");
        let controller = controller::controller_id().unwrap();
        for (controller, ip) in [
            (controller.as_str(), "192.0.2.41"),
            ("ctl-other", "192.0.2.42"),
        ] {
            let key = registry::ScopedKey::new(
                "hetzner",
                &crate::provider::authority_key("http://127.0.0.1:1").unwrap(),
                &provider.account().unwrap(),
                controller,
                name,
            )
            .unwrap();
            let row = registry::ScopedRecord::new(
                key.clone(),
                registry::VpsRecord {
                    name: name.into(),
                    provider: "hetzner".into(),
                    state: "ready".into(),
                    instance_id: format!("server-{controller}"),
                    ip: ip.into(),
                    created_at: 1,
                    intent_id: None,
                    owner: String::new(),
                    account: key.account().into(),
                    worktree: String::new(),
                },
            )
            .unwrap();
            assert!(
                registry::refresh_scoped_address_at(&registry::dir(), &row.key, None, &row)
                    .unwrap()
            );
        }

        assert_eq!(provider.resolve_ip(name).await.unwrap(), "192.0.2.41");
    }

    #[tokio::test]
    async fn legacy_row_without_live_controller_proof_is_preserved() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let (base, _server, _) = fake_hetzner_server(200, true, 42, 200).await;
        let provider = destroy_test_provider("tg-vps-legacy-proof", base)
            .with_credential_ref("test-account-a");
        let mut legacy = ledger_record("tg-vps-legacy-proof", "hetzner", "", "42");
        legacy.account = provider.account().unwrap();
        registry::write(&legacy).unwrap();
        let key = provider
            .scoped_key(
                "tg-vps-legacy-proof",
                Some(controller::controller_id().unwrap()),
            )
            .await
            .unwrap();

        assert!(
            provider
                .read_scoped_with_legacy_migration(&key)
                .await
                .is_err()
        );
        assert_eq!(registry::read("tg-vps-legacy-proof"), Some(legacy));
        assert!(
            registry::read_scoped_at(&registry::dir(), &key)
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn scoped_reservation_store_failure_sends_no_create_request() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let provider = VpsProvider::new(VpsSpec {
            kind: VpsKind::Hetzner,
            api_base: base,
            token: "unused".into(),
            name: "tg-vps-reserve-failure".into(),
            region: String::new(),
            size: String::new(),
            image: String::new(),
            max_instances: 5,
            max_lifetime_secs: 0,
            key_path: "/tmp/nonexistent-managed-key".into(),
            pubkey: TEST_PUBKEY.into(),
            skip_ready_wait: true,
        })
        .with_credential_ref("test-account-a");

        registry::fail_scoped_reservation_write_for_test("tg-vps-reserve-failure");
        let error = provider.create().await.unwrap_err();
        assert!(format!("{error:#}").contains("could not reserve ledger capacity"));
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}
