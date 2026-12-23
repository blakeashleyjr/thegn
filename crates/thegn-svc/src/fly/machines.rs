//! Fly Machines API request/response shaping — **pure** functions only (URLs,
//! bodies, parsers), unit-tested without a live endpoint, mirroring the
//! `hetzner`/`digitalocean` split in `crate::vps`.
//!
//! API: `https://api.machines.dev/v1` (Bearer auth). A Machine belongs to a Fly
//! **app**, so the lifecycle is: ensure the app exists → allocate a dedicated
//! public IPv4 → create the machine → poll it to `started`. thegn reaches it
//! over plain ssh on that IPv4 (see [`super::FlyProvider`]), reusing the VPS
//! `ssh_shim` — no vendor CLI.
//!
//! Scoping is by **machine metadata** (`managed-by=thegn`, `tg-host=<hash>`),
//! the container-native analogue of Hetzner labels / DO tags; `list()` filters
//! on it client-side (the Machines list endpoint has no server-side selector).

use std::collections::{BTreeMap, BTreeSet};

pub const DEFAULT_API_BASE: &str = "https://api.machines.dev/v1";
pub const DEFAULT_TOKEN_ENV: &str = "FLY_API_TOKEN";
/// A small always-on preset (shared-cpu-1x ≈ 1 shared vCPU / 256 MB); dev shells
/// usually want more RAM, so callers typically override `size`.
pub const DEFAULT_SIZE: &str = "shared-cpu-2x";
pub const DEFAULT_REGION: &str = "iad";
/// Stock base image: a full-ish userland that [`SSHD_INIT`] installs sshd into
/// at boot. Overridable via `template` (e.g. `image:<ref>` for a prebaked image).
pub const DEFAULT_IMAGE: &str = "ubuntu:24.04";

/// Metadata keys — the vendor-neutral scoping [`crate::vps::MANAGED_KEY`] mirrors.
pub const MANAGED_KEY: &str = "managed-by";
pub const MANAGED_VAL: &str = "thegn";
pub const HOST_KEY: &str = "tg-host";

pub fn apps_url(base: &str) -> String {
    format!("{}/apps", base.trim_end_matches('/'))
}

/// The org's app listing (`GET /apps?org_slug=<slug>`, `thegn fleet`). An
/// empty slug is Fly's `personal` org. `None` when the slug is not a plain
/// slug, so nothing unvalidated reaches the query string.
pub fn org_apps_url(base: &str, org_slug: &str) -> Option<String> {
    let org = if org_slug.is_empty() {
        "personal"
    } else {
        org_slug
    };
    let plain = org.len() <= 128
        && org
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    plain.then(|| format!("{}/apps?org_slug={org}", base.trim_end_matches('/')))
}

/// Parse the org app listing (`{ "total_apps": n, "apps": [{ "name" }] }`)
/// into app names. Strict: an unrecognised envelope, a nameless row, more
/// rows than the inventory cap, or a `total_apps` that disagrees with the
/// rows (the listing did not return everything) is an error. Errors are
/// fixed strings — no response content.
pub fn parse_org_app_names(v: &serde_json::Value) -> Result<Vec<String>, &'static str> {
    let rows = v
        .get("apps")
        .and_then(serde_json::Value::as_array)
        .ok_or("app listing has an unrecognised envelope")?;
    if rows.len() > crate::vps::MAX_INVENTORY_ROWS {
        return Err("app listing exceeds the row cap");
    }
    let names = rows
        .iter()
        .map(|row| {
            row.get("name")
                .and_then(serde_json::Value::as_str)
                .filter(|name| !name.is_empty())
                .map(str::to_string)
                .ok_or("app listing contains a nameless app")
        })
        .collect::<Result<Vec<_>, _>>()?;
    match v.get("total_apps") {
        None | Some(serde_json::Value::Null) => Ok(names),
        Some(total) if total.as_u64() == u64::try_from(names.len()).ok() => Ok(names),
        Some(_) => Err("app listing is incomplete (total_apps disagrees)"),
    }
}

/// Whether an app name has thegn's per-sandbox shape (`super::app_name`:
/// `tg-` + 12 lowercase base-36 characters). Only these count as fleet apps.
pub fn is_thegn_app_name(name: &str) -> bool {
    name.strip_prefix("tg-").is_some_and(|hash| {
        hash.len() == 12
            && hash
                .bytes()
                .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
    })
}

pub fn app_url(base: &str, app: &str) -> String {
    format!("{}/apps/{app}", base.trim_end_matches('/'))
}

pub fn machines_url(base: &str, app: &str) -> String {
    format!("{}/apps/{app}/machines", base.trim_end_matches('/'))
}

pub fn machine_url(base: &str, app: &str, id: &str) -> String {
    format!("{}/apps/{app}/machines/{id}", base.trim_end_matches('/'))
}

pub fn machine_action_url(base: &str, app: &str, id: &str, action: &str) -> String {
    format!(
        "{}/apps/{app}/machines/{id}/{action}",
        base.trim_end_matches('/')
    )
}

/// The `.../machines/{id}/wait?state=<state>&timeout=<secs>` long-poll used
/// after create/start.
pub fn machine_wait_url(base: &str, app: &str, id: &str, state: &str, timeout_secs: u32) -> String {
    format!(
        "{}/apps/{app}/machines/{id}/wait?state={state}&timeout={timeout_secs}",
        base.trim_end_matches('/')
    )
}

/// The create-app body. Fly app names are globally unique, so thegn derives a
/// stable per-sandbox name (see `super::app_name`).
pub fn create_app_body(app_name: &str, org_slug: &str) -> serde_json::Value {
    serde_json::json!({ "app_name": app_name, "org_slug": org_slug })
}

/// The stop-action body: SIGTERM (sshd-as-PID1 exits on it — the default SIGINT
/// it ignores, so the machine would only stop on the kill timeout), bounded.
pub fn stop_body() -> serde_json::Value {
    serde_json::json!({ "signal": "SIGTERM", "timeout": "30s" })
}

/// Map a Fly size preset (`shared-cpu-2x`, `performance-1x`, …) to a guest
/// `{cpu_kind, cpus, memory_mb}`. An unknown preset is a typed admission error,
/// never a silently substituted machine size.
pub fn guest_for_size(
    size: &str,
) -> Result<serde_json::Value, thegn_core::provider_admission::ProviderAdmissionError> {
    thegn_core::provider_admission::FlySize::parse(size).map(guest)
}

fn guest(size: thegn_core::provider_admission::FlySize) -> serde_json::Value {
    let (cpu_kind, cpus, memory_mb) = size.guest();
    serde_json::json!({ "cpu_kind": cpu_kind, "cpus": cpus, "memory_mb": memory_mb })
}

/// The internal + external ssh port (per-sandbox app ⇒ a dedicated IPv4, so the
/// standard port is unambiguous).
pub const SSH_PORT: u16 = 22;

/// Guest init (`config.init.exec`, runs as PID 1): a Fly machine has no cloud-init
/// and the stock image has no sshd, so this installs the same prereqs the VPS
/// cloud-init does (openssh-server + curl/ca-certificates, plus `xz-utils`: the official Nix
/// installer unpacks a `.xz` tarball and the stock image lacks `xz`), preps docker for the
/// **`vfs`** storage driver (Fly's rootfs can't nest overlayfs — the default
/// overlay driver fails), fixes key perms, and execs sshd in the foreground so
/// the machine stays up as an ssh box (the same model thegn gives a VPS).
/// Verified live. `thegn env image-bake` can later fold this into an image.
pub const SSHD_INIT: &str = "set -e; export DEBIAN_FRONTEND=noninteractive; \
apt-get update -qq; \
apt-get install -y -qq openssh-server curl ca-certificates xz-utils >/dev/null 2>&1; \
mkdir -p /run/sshd /etc/docker; \
printf '{\"features\":{\"containerd-snapshotter\":false},\"storage-driver\":\"vfs\"}\\n' > /etc/docker/daemon.json; \
chmod 700 /root/.ssh; chmod 600 /root/.ssh/authorized_keys; \
ssh-keygen -A; exec /usr/sbin/sshd -D -e";

/// The create-machine body. Since a Fly machine has no plain public-IP ssh,
/// thegn reaches it like a VPS: `authorized_key` rides in via a Machines
/// `files` entry (base64) and a `tcp/22` service exposes sshd on the app's
/// dedicated IPv4; reachability then reuses the VPS `ssh_shim` verbatim.
///
/// Two image modes:
/// - **stock** (`prebaked = false`, e.g. `ubuntu:24.04`): no cloud-init, so
///   [`SSHD_INIT`] apt-installs sshd at boot (the ~40s cold path).
/// - **prebaked** (`prebaked = true`): a baked thegn image (see
///   `nix/fly-sandbox-image.nix`) whose OWN entrypoint runs sshd and already has
///   the toolchain — thegn must NOT override the init, so the machine boots
///   straight into a reachable shell with rust/just baked (no per-VM install).
// The Fly machine body is a flat set of independent scalars (name/region/image/
// size/key/metadata/prebaked/iroh) each mapping to a distinct config field;
// bundling them into a struct would only add indirection at every call site.
#[allow(clippy::too_many_arguments)]
pub fn create_machine_body(
    name: &str,
    region: &str,
    image: &str,
    size: thegn_core::provider_admission::FlySize,
    authorized_key: &str,
    metadata: &BTreeMap<String, String>,
    prebaked: bool,
    iroh: Option<&super::IrohInject>,
) -> serde_json::Value {
    let meta: serde_json::Map<String, serde_json::Value> = metadata
        .iter()
        .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
        .collect();
    let authkeys_b64 = super::b64(authorized_key.trim().as_bytes());
    let mut config = serde_json::json!({
        "image": image,
        "guest": guest(size),
        "metadata": meta,
        "auto_destroy": false,
        // Don't let Fly auto-restart a machine thegn parked (scale-to-zero).
        "restart": { "policy": "no" },
        "files": [
            { "guest_path": "/root/.ssh/authorized_keys", "raw_value": authkeys_b64 }
        ],
        "services": [
            {
                "protocol": "tcp",
                "internal_port": SSH_PORT,
                "ports": [ { "port": SSH_PORT } ]
            }
        ]
    });
    if !prebaked {
        // Stock image: install + start sshd ourselves. A prebaked image runs its
        // own sshd entrypoint, so overriding init would replace it.
        config["init"] = serde_json::json!({ "exec": ["/bin/sh", "-c", SSHD_INIT] });
    }
    if let Some(inject) = iroh {
        // iroh call-home: the baked `tg-agent` reads these three `THEGN_*` env
        // vars on boot to dial the compositor. Keys come from `iroh_wire` (never
        // hardcoded). `None` leaves the machine config free of an `env` object,
        // preserving today's ssh/IPv4-only behavior verbatim.
        config["env"] = serde_json::json!({
            thegn_core::iroh_wire::HOME_NODE_ENV: inject.home_node,
            thegn_core::iroh_wire::SANDBOX_AUTH_ENV: inject.sandbox_auth,
            thegn_core::iroh_wire::SANDBOX_ID_ENV: inject.sandbox_id,
        });
    }
    serde_json::json!({ "name": name, "region": region, "config": config })
}

/// One Machine as parsed from the API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlyMachine {
    pub id: String,
    pub name: String,
    /// `created` | `starting` | `started` | `stopping` | `stopped` | `destroyed`.
    pub state: String,
    /// The machine's 6PN private address (`fdaa:…`), as reported by the API.
    /// thegn reaches the machine over the app's public IPv4, not this; kept
    /// for diagnostics / a future private-network transport.
    pub private_ip: Option<String>,
    pub region: Option<String>,
    pub metadata: BTreeMap<String, String>,
}

impl FlyMachine {
    pub fn is_started(&self) -> bool {
        self.state == "started"
    }
}

/// A remote Machine ID must be a nonempty, path-safe single segment: it is
/// interpolated into authenticated Machines API URLs and the ledger.
fn is_path_safe_machine_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn parse_machine(v: &serde_json::Value) -> Option<FlyMachine> {
    let id = v
        .get("id")
        .and_then(|i| i.as_str())
        .filter(|id| is_path_safe_machine_id(id))?
        .to_string();
    let name = v
        .get("name")
        .and_then(|n| n.as_str())
        .unwrap_or_default()
        .to_string();
    let state = v
        .get("state")
        .and_then(|s| s.as_str())
        .unwrap_or_default()
        .to_string();
    let private_ip = v
        .get("private_ip")
        .and_then(|i| i.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let region = v.get("region").and_then(|r| r.as_str()).map(str::to_string);
    let metadata = v
        .pointer("/config/metadata")
        .and_then(|m| m.as_object())
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                .collect()
        })
        .unwrap_or_default();
    Some(FlyMachine {
        id,
        name,
        state,
        private_ip,
        region,
        metadata,
    })
}

/// Authoritative age evidence for the exact ledger machine. App deletion can
/// affect every machine, so any extra/unparseable inventory must quarantine.
/// The sandbox name is the Machine's name; the enclosing app name is derived
/// separately by the provider and must not be compared to this field.
pub fn reaper_creation_time(
    inventory: &serde_json::Value,
    sandbox_name: &str,
    machine_id: &str,
    host: &str,
) -> Result<i64, &'static str> {
    if sandbox_name.is_empty() || machine_id.is_empty() || host.is_empty() {
        return Err("managed machine identity is incomplete");
    }
    let rows = inventory
        .as_array()
        .ok_or("machine inventory is malformed")?;
    if rows.len() != 1 {
        return Err("machine inventory is empty or contains multiple resources");
    }
    let machine = parse_machine(&rows[0]).ok_or("machine inventory is malformed")?;
    if machine.id != machine_id
        || machine.name != sandbox_name
        || machine.metadata.get(MANAGED_KEY).map(String::as_str) != Some(MANAGED_VAL)
        || machine.metadata.get(HOST_KEY).map(String::as_str) != Some(host)
    {
        return Err("machine identity or ownership metadata changed");
    }
    rows[0]
        .get("created_at")
        .and_then(serde_json::Value::as_str)
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        .map(|value| value.timestamp())
        .filter(|&value| value > 0)
        .ok_or("provider creation time is missing or invalid")
}

/// Age evidence for an intent whose create crashed before the response ID was
/// persisted. The per-sandbox app and controller metadata must identify one
/// and only one managed machine before its provider timestamp is trusted.
pub fn pending_reaper_creation_time(
    inventory: &serde_json::Value,
    sandbox_name: &str,
    host: &str,
) -> Result<i64, &'static str> {
    if sandbox_name.is_empty() || host.is_empty() {
        return Err("pending machine identity is incomplete");
    }
    let rows = inventory
        .as_array()
        .ok_or("machine inventory is malformed")?;
    if rows.len() != 1 {
        return Err("pending machine inventory is empty or contains multiple resources");
    }
    let machine = parse_machine(&rows[0]).ok_or("machine inventory is malformed")?;
    if machine.id.is_empty()
        || machine.name != sandbox_name
        || machine.metadata.get(MANAGED_KEY).map(String::as_str) != Some(MANAGED_VAL)
        || machine.metadata.get(HOST_KEY).map(String::as_str) != Some(host)
    {
        return Err("pending machine identity or ownership metadata changed");
    }
    rows[0]
        .get("created_at")
        .and_then(serde_json::Value::as_str)
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        .map(|value| value.timestamp())
        .filter(|&value| value > 0)
        .ok_or("provider creation time is missing or invalid")
}

/// Typed form of [`parse_machine_list`]: a non-array or malformed element is
/// `Unknown`; a duplicate id is `Partial` with the managed machines parsed so
/// far; otherwise `Complete` with only thegn-managed machines (client-side
/// metadata filter — the endpoint has no selector).
pub fn machine_inventory(v: &serde_json::Value) -> crate::vps::Inventory<FlyMachine> {
    use crate::vps::{Inventory, PartialReason};
    let Some(rows) = v.as_array() else {
        return Inventory::Unknown(MALFORMED_INVENTORY.to_string());
    };
    let mut ids = BTreeSet::new();
    let mut managed = Vec::new();
    for row in rows {
        let Some(id) = row.get("id").and_then(serde_json::Value::as_str) else {
            return Inventory::Unknown(MALFORMED_MACHINE.to_string());
        };
        if !ids.insert(id) {
            return Inventory::Partial {
                rows: managed,
                reason: PartialReason::DuplicateId,
            };
        }
        let Some(machine) = parse_machine(row) else {
            return Inventory::Unknown(MALFORMED_MACHINE.to_string());
        };
        if machine.metadata.get(MANAGED_KEY).map(String::as_str) == Some(MANAGED_VAL) {
            managed.push(machine);
        }
    }
    Inventory::Complete(managed)
}

const MALFORMED_INVENTORY: &str = "machine inventory is malformed";
const MALFORMED_MACHINE: &str = "machine inventory contains a malformed machine";

/// Parse a list response (`[ {machine}, … ]`), refusing incomplete or
/// conflicting inventories before keeping only thegn-managed machines.
pub fn parse_machine_list(v: &serde_json::Value) -> Result<Vec<FlyMachine>, &'static str> {
    use crate::vps::Inventory;
    match machine_inventory(v) {
        Inventory::Complete(rows) => Ok(rows),
        Inventory::Partial { .. } => Err("machine inventory contains a duplicate machine id"),
        Inventory::Unknown(reason) if reason == MALFORMED_INVENTORY => Err(MALFORMED_INVENTORY),
        Inventory::Unknown(_) => Err(MALFORMED_MACHINE),
        Inventory::UnknownError(_) => Err(MALFORMED_MACHINE),
    }
}

/// Return the sole live thegn-managed machine in an app inventory.
pub fn single_live_managed_machine(v: &serde_json::Value) -> Result<Option<FlyMachine>, String> {
    let managed = parse_machine_list(v).map_err(str::to_string)?;
    let live: Vec<FlyMachine> = managed
        .into_iter()
        .filter(|machine| machine.state != "destroyed" && machine.state != "destroying")
        .collect();
    match live.len() {
        0 => Ok(None),
        1 => Ok(live.into_iter().next()),
        count => Err(format!(
            "machine inventory has {count} live thegn-managed machines; refusing to pick one"
        )),
    }
}

/// Count every live Machine in an app inventory, managed or not. A pending
/// create may delete its app without Machine metadata only when this is zero,
/// so unmanaged Machines must be counted rather than filtered out.
pub fn live_machine_count(v: &serde_json::Value) -> Result<usize, &'static str> {
    let rows = v.as_array().ok_or(MALFORMED_INVENTORY)?;
    let mut live = 0;
    for row in rows {
        let machine = parse_machine(row).ok_or(MALFORMED_MACHINE)?;
        if machine.state != "destroyed" && machine.state != "destroying" {
            live += 1;
        }
    }
    Ok(live)
}

#[cfg(test)]
mod reaper_time_tests {
    use super::*;
    #[test]
    fn only_exact_single_owned_machine_provides_creation_evidence() {
        let row = serde_json::json!({"id":"machine-id", "name":"sandbox-name", "state":"started",
            "created_at":"2026-01-01T00:00:00Z", "config":{"metadata":{"managed-by":"thegn","tg-host":"host-id"}}});
        let inventory = serde_json::json!([row.clone()]);
        assert!(reaper_creation_time(&inventory, "sandbox-name", "machine-id", "host-id").is_ok());
        for bad in [
            serde_json::Value::Null,
            serde_json::json!({}),
            serde_json::json!([]),
            serde_json::json!([row.clone(), row.clone()]),
            serde_json::json!([row.clone(), null]),
        ] {
            assert!(reaper_creation_time(&bad, "sandbox-name", "machine-id", "host-id").is_err());
        }
        for (name, id, host) in [
            ("other", "machine-id", "host-id"),
            ("sandbox-name", "other", "host-id"),
            ("sandbox-name", "", "host-id"),
            ("sandbox-name", "machine-id", "other"),
        ] {
            assert!(reaper_creation_time(&inventory, name, id, host).is_err());
        }
        for time in [
            serde_json::Value::Null,
            serde_json::json!(0),
            serde_json::json!("bad"),
            serde_json::json!("1960-01-01T00:00:00Z"),
        ] {
            let mut changed = row.clone();
            changed["created_at"] = time;
            assert!(
                reaper_creation_time(
                    &serde_json::json!([changed]),
                    "sandbox-name",
                    "machine-id",
                    "host-id"
                )
                .is_err()
            );
        }
        let mut changed = row;
        changed["config"]["metadata"]["managed-by"] = serde_json::json!("foreign");
        assert!(
            reaper_creation_time(
                &serde_json::json!([changed]),
                "sandbox-name",
                "machine-id",
                "host-id"
            )
            .is_err()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn org_apps_url_defaults_and_refuses_unplain_slugs() {
        assert_eq!(
            org_apps_url("https://api.example/v1/", "").as_deref(),
            Some("https://api.example/v1/apps?org_slug=personal")
        );
        assert_eq!(
            org_apps_url(DEFAULT_API_BASE, "acme-co").as_deref(),
            Some("https://api.machines.dev/v1/apps?org_slug=acme-co")
        );
        let long = "x".repeat(129);
        for slug in ["a&token=x", "a b", "a/b", long.as_str()] {
            assert_eq!(org_apps_url(DEFAULT_API_BASE, slug), None, "slug {slug}");
        }
    }

    #[test]
    fn parse_org_app_names_is_strict_about_the_listing() {
        let ok = serde_json::json!({"total_apps": 2, "apps": [
            {"id": "1", "name": "tg-0123456789ab", "machine_count": 1},
            {"name": "other-app"}
        ]});
        assert_eq!(
            parse_org_app_names(&ok).unwrap(),
            vec!["tg-0123456789ab", "other-app"]
        );
        let no_total = serde_json::json!({"apps": []});
        assert_eq!(
            parse_org_app_names(&no_total).unwrap(),
            Vec::<String>::new()
        );
        for (bad, needle) in [
            (serde_json::json!({}), "envelope"),
            (serde_json::json!([{"name": "tg-a"}]), "envelope"),
            (
                serde_json::json!({"apps": [{"id": "secret-row"}]}),
                "nameless",
            ),
            (serde_json::json!({"apps": [{"name": ""}]}), "nameless"),
            (
                serde_json::json!({"total_apps": 3, "apps": [{"name": "secret-app"}]}),
                "incomplete",
            ),
            (
                serde_json::json!({"total_apps": "1", "apps": [{"name": "secret-app"}]}),
                "incomplete",
            ),
        ] {
            let error = parse_org_app_names(&bad).unwrap_err();
            assert!(error.contains(needle), "{bad}: {error}");
            assert!(
                !error.contains("secret"),
                "error exposed response body: {error}"
            );
        }
    }

    #[test]
    fn thegn_app_names_are_recognised_by_shape() {
        assert!(is_thegn_app_name("tg-0123456789ab"));
        assert!(is_thegn_app_name("tg-zzzzzzzzzzzz"));
        for other in [
            "tg-0123456789a",
            "tg-0123456789abc",
            "tg-0123456789AB",
            "tg-01234567-9ab",
            "xtg-0123456789ab",
            "my-app",
            "",
        ] {
            assert!(!is_thegn_app_name(other), "{other}");
        }
    }

    #[test]
    fn urls_are_app_scoped() {
        assert_eq!(
            apps_url(DEFAULT_API_BASE),
            "https://api.machines.dev/v1/apps"
        );
        assert_eq!(
            machines_url(DEFAULT_API_BASE, "tg-app"),
            "https://api.machines.dev/v1/apps/tg-app/machines"
        );
        assert_eq!(
            machine_url(DEFAULT_API_BASE, "tg-app", "abc"),
            "https://api.machines.dev/v1/apps/tg-app/machines/abc"
        );
        assert_eq!(
            machine_action_url(DEFAULT_API_BASE, "tg-app", "abc", "stop"),
            "https://api.machines.dev/v1/apps/tg-app/machines/abc/stop"
        );
        assert_eq!(
            machine_wait_url(DEFAULT_API_BASE, "tg-app", "abc", "started", 60),
            "https://api.machines.dev/v1/apps/tg-app/machines/abc/wait?state=started&timeout=60"
        );
    }

    #[test]
    fn guest_maps_known_presets_and_rejects_unknown() {
        assert_eq!(guest_for_size("shared-cpu-2x").unwrap()["memory_mb"], 512);
        assert_eq!(
            guest_for_size("performance-1x").unwrap()["cpu_kind"],
            "performance"
        );
        assert_eq!(guest_for_size("nonsense").unwrap_err().field, "size");
    }

    #[test]
    fn create_machine_body_scopes_metadata_and_wires_sshd() {
        let mut meta = BTreeMap::new();
        meta.insert(MANAGED_KEY.to_string(), MANAGED_VAL.to_string());
        meta.insert(HOST_KEY.to_string(), "h9".to_string());
        let b = create_machine_body(
            "tg-fly-1",
            "iad",
            "ubuntu:24.04",
            thegn_core::provider_admission::FlySize::SharedCpu2x,
            "ssh-ed25519 AAAAKEY thegn",
            &meta,
            false,
            None,
        );
        assert_eq!(b["name"], "tg-fly-1");
        assert_eq!(b["config"]["image"], "ubuntu:24.04");
        assert_eq!(b["config"]["guest"]["memory_mb"], 512);
        assert_eq!(b["config"]["metadata"]["tg-host"], "h9");
        // sshd wiring: key file (base64), tcp/22 service, init that starts sshd.
        assert_eq!(
            b["config"]["files"][0]["guest_path"],
            "/root/.ssh/authorized_keys"
        );
        let decoded =
            super::super::b64_decode(b["config"]["files"][0]["raw_value"].as_str().unwrap())
                .unwrap();
        assert_eq!(
            String::from_utf8(decoded).unwrap(),
            "ssh-ed25519 AAAAKEY thegn"
        );
        assert_eq!(b["config"]["services"][0]["internal_port"], 22);
        assert_eq!(b["config"]["services"][0]["ports"][0]["port"], 22);
        assert!(
            b["config"]["init"]["exec"][2]
                .as_str()
                .unwrap()
                .contains("sshd")
        );
        assert!(
            b["config"]["init"]["exec"][2]
                .as_str()
                .unwrap()
                .contains("vfs")
        );
    }

    #[test]
    fn prebaked_image_keeps_key_and_service_but_no_init_override() {
        let meta = BTreeMap::new();
        let b = create_machine_body(
            "tg-fly-1",
            "iad",
            "registry.fly.io/x:tg",
            thegn_core::provider_admission::FlySize::SharedCpu2x,
            "ssh-ed25519 AAAAKEY thegn",
            &meta,
            true,
            None,
        );
        // Key still injected + ssh service exposed, but the image's OWN entrypoint
        // runs sshd — no init override that would replace it.
        assert_eq!(
            b["config"]["files"][0]["guest_path"],
            "/root/.ssh/authorized_keys"
        );
        assert_eq!(b["config"]["services"][0]["ports"][0]["port"], 22);
        assert!(
            b["config"].get("init").is_none(),
            "prebaked image keeps its entrypoint"
        );
        // No iroh injection ⇒ no `env` object (today's ssh/IPv4-only behavior).
        assert!(
            b["config"].get("env").is_none(),
            "absent iroh injection leaves config free of an env object"
        );
    }

    #[test]
    fn iroh_injection_emits_env_with_wire_keys() {
        let meta = BTreeMap::new();
        let inject = super::super::IrohInject {
            home_node: "home-endpoint-id".into(),
            sandbox_auth: "auth-token-xyz".into(),
            sandbox_id: "tg-fly-1".into(),
        };
        let b = create_machine_body(
            "tg-fly-1",
            "iad",
            "registry.fly.io/x:tg",
            thegn_core::provider_admission::FlySize::SharedCpu2x,
            "ssh-ed25519 AAAAKEY thegn",
            &meta,
            true,
            Some(&inject),
        );
        // The three call-home env vars are keyed by the iroh_wire constants (never
        // hardcoded) and carry the injected per-sandbox values.
        assert_eq!(
            b["config"]["env"][thegn_core::iroh_wire::HOME_NODE_ENV],
            "home-endpoint-id"
        );
        assert_eq!(
            b["config"]["env"][thegn_core::iroh_wire::SANDBOX_AUTH_ENV],
            "auth-token-xyz"
        );
        assert_eq!(
            b["config"]["env"][thegn_core::iroh_wire::SANDBOX_ID_ENV],
            "tg-fly-1"
        );
        // iroh is additive — the ssh key/service wiring is untouched.
        assert_eq!(
            b["config"]["files"][0]["guest_path"],
            "/root/.ssh/authorized_keys"
        );
        assert_eq!(b["config"]["services"][0]["ports"][0]["port"], 22);
    }

    #[test]
    fn parse_machine_extracts_state_ip_and_metadata() {
        let v = serde_json::json!({
            "id": "17811953",
            "name": "tg-fly-1",
            "state": "started",
            "region": "iad",
            "private_ip": "fdaa:0:1:a7b:1:2:3:4",
            "config": { "metadata": { "managed-by": "thegn", "tg-host": "h9" } }
        });
        let m = parse_machine(&v).unwrap();
        assert_eq!(m.id, "17811953");
        assert!(m.is_started());
        assert_eq!(m.private_ip.as_deref(), Some("fdaa:0:1:a7b:1:2:3:4"));
        assert_eq!(m.metadata.get("tg-host").map(String::as_str), Some("h9"));
    }

    #[test]
    fn parse_machine_refuses_unsafe_machine_ids() {
        for id in [
            "",
            "../../victim/machines/real",
            "machine-1/stop",
            "machine-1?state=started",
            "machine-1#frag",
            "machine 1",
            "machine%2f1",
            "..",
        ] {
            let row = serde_json::json!({
                "id": id,
                "name": "tg-fly-1",
                "state": "started",
                "config": { "metadata": { "managed-by": "thegn" } }
            });
            assert!(parse_machine(&row).is_none(), "{id:?}");
            let inventory = serde_json::json!([row]);
            assert_eq!(
                parse_machine_list(&inventory),
                Err("machine inventory contains a malformed machine"),
                "{id:?}"
            );
        }
        let valid = serde_json::json!({
            "id": "machine-1_ok",
            "state": "started",
            "config": { "metadata": { "managed-by": "thegn" } }
        });
        assert_eq!(parse_machine(&valid).unwrap().id, "machine-1_ok");
    }

    #[test]
    fn list_keeps_only_managed_machines() {
        let list = serde_json::json!([
            { "id": "a", "name": "mine", "state": "started",
              "config": { "metadata": { "managed-by": "thegn" } } },
            { "id": "b", "name": "someone-elses", "state": "started",
              "config": { "metadata": { "managed-by": "other" } } },
            { "id": "c", "name": "unmanaged", "state": "started" }
        ]);
        let names: Vec<String> = parse_machine_list(&list)
            .unwrap()
            .into_iter()
            .map(|m| m.name)
            .collect();
        assert_eq!(names, vec!["mine"]);
    }

    #[test]
    fn live_machine_count_counts_unmanaged_and_skips_destroyed() {
        let managed = serde_json::json!({"id":"m1","state":"started",
            "config":{"metadata":{"managed-by":"thegn"}}});
        let foreign = serde_json::json!({"id":"m2","state":"started"});
        let gone = serde_json::json!({"id":"m3","state":"destroyed"});
        assert_eq!(live_machine_count(&serde_json::json!([])), Ok(0));
        assert_eq!(live_machine_count(&serde_json::json!([gone])), Ok(0));
        assert_eq!(
            live_machine_count(&serde_json::json!([managed, foreign, gone])),
            Ok(2)
        );
        assert!(live_machine_count(&serde_json::json!({})).is_err());
        assert!(live_machine_count(&serde_json::json!([{"state":"started"}])).is_err());
    }

    #[test]
    fn machine_inventory_complete_keeps_only_managed() {
        let list = serde_json::json!([
            { "id": "a", "name": "mine", "config": { "metadata": { "managed-by": "thegn" } } },
            { "id": "b", "name": "other", "config": { "metadata": { "managed-by": "x" } } }
        ]);
        match machine_inventory(&list) {
            crate::vps::Inventory::Complete(rows) => {
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].name, "mine");
            }
            other => panic!("expected Complete, got {other:?}"),
        }
    }

    #[test]
    fn machine_inventory_non_array_is_unknown() {
        match machine_inventory(&serde_json::json!({"error":"x"})) {
            crate::vps::Inventory::Unknown(reason) => {
                assert_eq!(reason, "machine inventory is malformed")
            }
            other => panic!("expected Unknown, got {other:?}"),
        }
    }

    #[test]
    fn machine_inventory_bad_element_is_unknown() {
        let list = serde_json::json!([{ "name": "broken" }]);
        match machine_inventory(&list) {
            crate::vps::Inventory::Unknown(reason) => {
                assert_eq!(reason, "machine inventory contains a malformed machine")
            }
            other => panic!("expected Unknown, got {other:?}"),
        }
    }

    #[test]
    fn machine_inventory_duplicate_id_is_partial() {
        let list = serde_json::json!([
            { "id": "a", "name": "mine", "config": { "metadata": { "managed-by": "thegn" } } },
            { "id": "a", "name": "mine", "config": { "metadata": { "managed-by": "thegn" } } }
        ]);
        match machine_inventory(&list) {
            crate::vps::Inventory::Partial { rows, reason } => {
                assert_eq!(rows.len(), 1);
                assert!(matches!(reason, crate::vps::PartialReason::DuplicateId));
            }
            other => panic!("expected Partial, got {other:?}"),
        }
    }

    #[test]
    fn machine_list_refuses_a_non_array_envelope() {
        assert_eq!(
            parse_machine_list(&serde_json::json!({"error":"x"})),
            Err("machine inventory is malformed")
        );
    }

    #[test]
    fn machine_list_refuses_an_element_without_an_id() {
        let inventory = serde_json::json!([
            { "id": "a", "config": { "metadata": { "managed-by": "thegn" } } },
            { "name": "broken" }
        ]);
        assert_eq!(
            parse_machine_list(&inventory),
            Err("machine inventory contains a malformed machine")
        );
    }

    #[test]
    fn machine_list_refuses_duplicate_machine_ids() {
        let inventory = serde_json::json!([
            { "id": "a", "config": { "metadata": { "managed-by": "thegn" } } },
            { "id": "a", "config": { "metadata": { "managed-by": "thegn" } } }
        ]);
        assert_eq!(
            parse_machine_list(&inventory),
            Err("machine inventory contains a duplicate machine id")
        );
    }

    #[test]
    fn single_live_managed_machine_picks_the_only_live_one() {
        let inventory = serde_json::json!([
            { "id": "live", "state": "started", "config": { "metadata": { "managed-by": "thegn" } } },
            { "id": "destroyed", "state": "destroyed", "config": { "metadata": { "managed-by": "thegn" } } },
            { "id": "unmanaged", "state": "started", "config": { "metadata": { "managed-by": "other" } } }
        ]);
        let machine = single_live_managed_machine(&inventory).unwrap().unwrap();
        assert_eq!(machine.id, "live");
        assert_eq!(
            single_live_managed_machine(&serde_json::json!([])).unwrap(),
            None
        );
    }

    #[test]
    fn single_live_managed_machine_refuses_two_live_machines() {
        let inventory = serde_json::json!([
            { "id": "started", "state": "started", "config": { "metadata": { "managed-by": "thegn" } } },
            { "id": "stopped", "state": "stopped", "config": { "metadata": { "managed-by": "thegn" } } }
        ]);
        let error = single_live_managed_machine(&inventory).unwrap_err();
        assert!(error.contains("2 live thegn-managed machines"));
    }

    #[test]
    fn sshd_init_fails_closed_on_key_custody_setup_errors() {
        assert!(SSHD_INIT.starts_with("set -e;"));
        assert!(SSHD_INIT.contains("chmod 700 /root/.ssh"));
        assert!(SSHD_INIT.contains("chmod 600 /root/.ssh/authorized_keys"));
        assert!(!SSHD_INIT.contains("chmod 700 /root/.ssh || true"));
        assert!(!SSHD_INIT.contains("chmod 600 /root/.ssh/authorized_keys || true"));
    }

    #[test]
    fn sshd_init_installs_xz_for_the_nix_installer() {
        // THE-2045: the official Nix installer unpacks a `.xz` tarball; the
        // stock image has no `xz`, so env up would fail "Install Nix".
        assert!(
            SSHD_INIT
                .contains("apt-get install -y -qq openssh-server curl ca-certificates xz-utils"),
            "{SSHD_INIT}"
        );
    }
}
