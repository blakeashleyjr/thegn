//! `thegn doctor` execution placement diagnostics.

use std::path::Path;
use thegn_core::cgroup_placement::{CgroupFiles, PlacementHost, parse_placement};
use thegn_core::outln;

fn host() -> PlacementHost {
    match thegn_core::sandbox_backend::host_os() {
        thegn_core::sandbox_backend::HostOs::Linux => PlacementHost::Linux,
        thegn_core::sandbox_backend::HostOs::MacOs => PlacementHost::MacOs,
        _ => PlacementHost::Other,
    }
}

fn unified_path(cgroup: &str) -> Option<&str> {
    cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .map(str::trim)
}

fn read_optional(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|text| text.trim().to_string())
}

fn nice_level() -> Option<i32> {
    if host() != PlacementHost::MacOs {
        return None;
    }
    crate::platform::current_nice()
}

fn placement() -> thegn_core::cgroup_placement::CgroupPlacement {
    let self_cgroup = (host() == PlacementHost::Linux)
        .then(|| std::fs::read_to_string("/proc/self/cgroup").ok())
        .flatten();
    let file_path = self_cgroup.as_deref().and_then(unified_path);
    let dir = file_path.map(|path| Path::new("/sys/fs/cgroup").join(path.trim_start_matches('/')));
    let controllers = dir
        .as_deref()
        .and_then(|dir| read_optional(&dir.join("cgroup.controllers")));
    let cpu_max = dir
        .as_deref()
        .and_then(|dir| read_optional(&dir.join("cpu.max")));
    let cpu_weight = dir
        .as_deref()
        .and_then(|dir| read_optional(&dir.join("cpu.weight")));
    let cpu_stat = dir
        .as_deref()
        .and_then(|dir| read_optional(&dir.join("cpu.stat")));
    let files = file_path.map(|path| CgroupFiles {
        path,
        controllers: controllers.as_deref(),
        cpu_max: cpu_max.as_deref(),
        cpu_weight: cpu_weight.as_deref(),
        cpu_stat: cpu_stat.as_deref(),
    });
    let file_refs: Vec<CgroupFiles<'_>> = files.into_iter().collect();
    parse_placement(host(), self_cgroup.as_deref(), &file_refs, nice_level())
}

/// Whether this process's cgroup v2 carries the `memory` controller, which is
/// what makes a systemd `MemoryMax`/`MemoryHigh` bite. `None` when the cgroup
/// files cannot be read.
pub(super) fn memory_controller() -> Option<bool> {
    let cgroup = read_optional(Path::new("/proc/self/cgroup"))?;
    // A v1-only host has no unified line, so systemd user scopes get no memory
    // controller there.
    let Some(path) = unified_path(&cgroup) else {
        return Some(false);
    };
    let dir = Path::new("/sys/fs/cgroup").join(path.trim_start_matches('/'));
    let controllers = read_optional(&dir.join("cgroup.controllers"))?;
    Some(controllers.split_whitespace().any(|name| name == "memory"))
}

pub(crate) fn json() -> serde_json::Value {
    let placement = placement();
    serde_json::json!({
        "host": match placement.host {
            PlacementHost::Linux => "linux",
            PlacementHost::MacOs => "macos",
            PlacementHost::Other => "other",
        },
        "cgroup": placement.path,
        "delegated_v2_cpu": placement.delegated_v2,
        "cpu_max": placement.cpu_max,
        "cpu_weight": placement.cpu_weight,
        "nr_throttled": placement.nr_throttled,
        "throttled_usec": placement.throttled_usec,
        "nice_level": placement.nice_level,
    })
}

pub(crate) fn report() {
    let value = json();
    let host = value["host"].as_str().unwrap_or("other");
    if host == "linux" {
        outln!(
            concat!(
                "Execution placement\n",
                "  cgroup        {}\n",
                "  delegated cpu {}\n",
                "  cpu.max       {}\n",
                "  cpu.weight    {}\n",
                "  throttling    {} events / {} usec"
            ),
            value["cgroup"].as_str().unwrap_or("(unavailable)"),
            value["delegated_v2_cpu"].as_bool().unwrap_or(false),
            value["cpu_max"].as_str().unwrap_or("(unavailable)"),
            value["cpu_weight"].as_str().unwrap_or("(unavailable)"),
            value["nr_throttled"]
                .as_u64()
                .map(|n| n.to_string())
                .unwrap_or_else(|| "(unavailable)".into()),
            value["throttled_usec"]
                .as_u64()
                .map(|n| n.to_string())
                .unwrap_or_else(|| "(unavailable)".into()),
        );
    } else if host == "macos" {
        outln!(
            "Execution placement\n  nice level    {}",
            value["nice_level"]
                .as_i64()
                .map(|n| n.to_string())
                .unwrap_or_else(|| "(unavailable)".into()),
        );
    }
}
