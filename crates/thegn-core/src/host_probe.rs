//! The **headroom probe** contract — the pure half of the lightweight
//! "what's actually free on this box right now" sample every reachable host
//! gets (managed and independent alike). The script lives in the service
//! crate next to `PROBE_SCRIPT` (extend both together; the contract test
//! pins script↔parser agreement); this module owns the KEY=VALUE parser and
//! the independent-host capacity math.
//!
//! Role split (the resource-view doctrine): for a MANAGED host the sample is
//! observational (display + ranking hints — the create-time spec is
//! authoritative). For an INDEPENDENT host the sample is the only honest
//! capacity input, so [`independent_effective_ceiling`] compounds the two
//! guesses (declared size, probed size) conservatively: take the pessimist of
//! both, then overcommit, then a safety haircut — an uncontrolled box carries
//! invisible co-workloads and thegn has no eviction lever there.

use serde::{Deserialize, Serialize};

use crate::capacity::HostSpec;

/// Free disk below which a host takes no new placements. A checkout, its image
/// layers and one build do not fit in less, however much CPU and memory is idle.
pub const PLACEMENT_DISK_FLOOR_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// One headroom sample, parsed from the script's KEY=VALUE output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Headroom {
    pub cpus: u32,
    pub mem_total_kb: u64,
    pub mem_available_kb: u64,
    /// 1-minute load average in milli (2.5 ⇒ 2500).
    pub load1_milli: u32,
    /// Whether `LOAD1_MILLI` was present in the probe output.
    /// A zero load is valid, so callers must distinguish it from an unavailable measurement.
    #[serde(default)]
    pub load1_available: bool,
    pub disk_free_bytes: u64,
    /// Whether `DISK_FREE` was present in the probe output. A full disk
    /// reports zero, so callers must distinguish it from an unavailable measurement.
    #[serde(default)]
    pub disk_free_available: bool,
    /// Running containers, when a runtime answered (`0` otherwise).
    pub containers_running: u32,
}

impl Headroom {
    /// The probed machine size as a spec (total, not available).
    pub fn as_spec(&self) -> HostSpec {
        HostSpec {
            cpu_milli: self.cpus.saturating_mul(1000),
            mem_mb: self.mem_total_kb / 1024,
        }
    }

    /// Whether the measured free disk is under [`PLACEMENT_DISK_FLOOR_BYTES`].
    /// An unmeasured disk is not evidence of a full one, so it reads `false`.
    pub fn below_disk_floor(&self) -> bool {
        self.disk_free_available && self.disk_free_bytes < PLACEMENT_DISK_FLOOR_BYTES
    }
}

/// Shell probe for systemd user lingering. Prints `LINGER=yes|no` when
/// `loginctl` can answer, and nothing at all on a non-systemd host.
pub const LINGER_PROBE_SCRIPT: &str = r#"command -v loginctl >/dev/null 2>&1 || exit 0
v=$(loginctl show-user "$(id -un)" -p Linger 2>/dev/null) || exit 0
echo "LINGER=${v#Linger=}""#;

/// Whether systemd keeps this user's processes alive after the last session ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Linger {
    On,
    Off,
    /// Non-systemd host, probe failure, or unparsable output.
    Unknown,
}

/// The one-time notice (with the exact fix command) for a host with linger off.
pub fn linger_notice(host: &str) -> String {
    format!(
        "{host}: systemd may kill agents there when the ssh session ends (user lingering is \
         off). Fix on the host: sudo loginctl enable-linger $USER"
    )
}

/// Parse [`LINGER_PROBE_SCRIPT`] output; anything unexpected is `Unknown`.
pub fn parse_linger(out: &str) -> Linger {
    for line in out.lines() {
        match line.trim() {
            "LINGER=yes" => return Linger::On,
            "LINGER=no" => return Linger::Off,
            _ => {}
        }
    }
    Linger::Unknown
}

/// Parse the headroom script's output. Same discipline as
/// [`crate::host::HostCaps::parse_probe`]: one `KEY=VALUE` per line, unknown
/// keys ignored (script and core evolve independently), required keys
/// (`NPROC`, `MEM_TOTAL_KB`, `MEM_AVAIL_KB`) missing ⇒ `Err`.
pub fn parse_headroom(out: &str) -> Result<Headroom, String> {
    let mut kv = std::collections::BTreeMap::new();
    for line in out.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            kv.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    let num = |k: &str| -> Option<u64> { kv.get(k).and_then(|v| v.parse().ok()) };
    // Counts are u32: an out-of-range value must not wrap to a small one,
    // including a valid decimal too large for u64.
    let count = |k: &str| -> Option<u32> {
        let raw = kv.get(k)?.as_str();
        match raw.parse::<u64>() {
            Ok(value) => Some(u32::try_from(value).unwrap_or(u32::MAX)),
            Err(_) => {
                let digits = raw.strip_prefix('+').unwrap_or(raw);
                (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
                    .then_some(u32::MAX)
            }
        }
    };
    let cpus = num("NPROC").ok_or("headroom: missing NPROC")?;
    let cpus = u32::try_from(cpus).map_err(|_| format!("headroom: NPROC={cpus} out of range"))?;
    if cpus == 0 {
        return Err("headroom: NPROC=0".into());
    }
    let mem_total_kb = num("MEM_TOTAL_KB").ok_or("headroom: missing MEM_TOTAL_KB")?;
    let mem_available_kb = num("MEM_AVAIL_KB").ok_or("headroom: missing MEM_AVAIL_KB")?;
    if mem_total_kb == 0 {
        return Err("headroom: MEM_TOTAL_KB=0".into());
    }
    let load1_milli = count("LOAD1_MILLI");
    let disk_free_bytes = num("DISK_FREE");
    Ok(Headroom {
        cpus,
        mem_total_kb,
        mem_available_kb,
        load1_milli: load1_milli.unwrap_or(0),
        load1_available: load1_milli.is_some(),
        disk_free_bytes: disk_free_bytes.unwrap_or(0),
        disk_free_available: disk_free_bytes.is_some(),
        containers_running: count("CONTAINERS").unwrap_or(0),
    })
}

/// Job-queue counts on a builder, read from its `~/.thegn/jobs` queue files
/// (one per queued or running job).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobCounts {
    /// Jobs holding a run slot (their run directory has a `running` marker).
    pub running: u32,
    /// Jobs waiting in the FIFO for a free slot.
    pub queued: u32,
}

/// One builder status poll: host capacity and SSH runner queue counts from
/// the same headroom script invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuilderSample {
    pub headroom: Headroom,
    pub jobs: JobCounts,
}

/// Parse one complete builder poll. Both halves must be present so a partial
/// script result cannot refresh the heartbeat with incomplete telemetry.
pub fn parse_builder_sample(out: &str) -> Result<BuilderSample, String> {
    Ok(BuilderSample {
        headroom: parse_headroom(out)?,
        jobs: parse_job_counts(out)?,
    })
}

/// Parse the `RUNNING=` and `QUEUED=` keys the headroom script appends. Both
/// are required: a silently missing key would read as an empty queue on a
/// busy builder, the same hazard as a missing `LOAD1_MILLI`.
pub fn parse_job_counts(out: &str) -> Result<JobCounts, String> {
    let mut running = None;
    let mut queued = None;
    for line in out.lines() {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("RUNNING=") {
            running = Some(
                v.parse::<u32>()
                    .map_err(|_| format!("jobs: bad RUNNING={v}"))?,
            );
        } else if let Some(v) = line.strip_prefix("QUEUED=") {
            queued = Some(
                v.parse::<u32>()
                    .map_err(|_| format!("jobs: bad QUEUED={v}"))?,
            );
        }
    }
    Ok(JobCounts {
        running: running.ok_or("jobs: missing RUNNING")?,
        queued: queued.ok_or("jobs: missing QUEUED")?,
    })
}

/// The effective PACKING ceiling for an independent host:
/// `min(declared, probed) × overcommit × safety`, per axis, integer math.
/// `None` when neither a declared capacity nor a probe exists — such a host
/// serves dedicated placements only.
///
/// `safety_pct` (config `[placement] independent_safety_pct`, default 85) is
/// clamped to 1..=100: it may only ever *shrink* the ceiling.
pub fn independent_effective_ceiling(
    declared: Option<HostSpec>,
    probed: Option<&Headroom>,
    overcommit_cpu_pct: u32,
    overcommit_mem_pct: u32,
    safety_pct: u32,
) -> Option<HostSpec> {
    let probed_spec = probed.map(Headroom::as_spec);
    let base = match (declared, probed_spec) {
        (Some(d), Some(p)) => HostSpec {
            cpu_milli: d.cpu_milli.min(p.cpu_milli),
            mem_mb: d.mem_mb.min(p.mem_mb),
        },
        (Some(d), None) => d,
        (None, Some(p)) => p,
        (None, None) => return None,
    };
    let safety = u64::from(safety_pct.clamp(1, 100));
    let oc = |pct: u32| u64::from(if pct == 0 { 100 } else { pct });
    let scale = |base: u64, pct: u32| -> u64 {
        // Preserve the two integer divisions while keeping intermediate products exact.
        let scaled = u128::from(base) * u128::from(oc(pct)) / 100 * u128::from(safety) / 100;
        u64::try_from(scaled).unwrap_or(u64::MAX)
    };
    Some(HostSpec {
        cpu_milli: scale(u64::from(base.cpu_milli), overcommit_cpu_pct).min(u64::from(u32::MAX))
            as u32,
        mem_mb: scale(base.mem_mb, overcommit_mem_pct),
    })
}

/// The live gate that dominates the static arithmetic on a box thegn does
/// not control: pack only while measured available memory (after the safety
/// haircut) covers the requested floor.
pub fn live_mem_gate_ok(probed: &Headroom, safety_pct: u32, req_floor_mb: u64) -> bool {
    let avail_mb = probed.mem_available_kb / 1024;
    avail_mb * u64::from(safety_pct.clamp(1, 100)) / 100 >= req_floor_mb
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = "NPROC=8\nMEM_TOTAL_KB=32768000\nMEM_AVAIL_KB=16384000\n\
                        LOAD1_MILLI=2500\nDISK_FREE=100000000000\nCONTAINERS=3\n";

    #[test]
    fn parses_full_output() {
        let h = parse_headroom(FULL).unwrap();
        assert_eq!(h.cpus, 8);
        assert_eq!(h.mem_total_kb, 32_768_000);
        assert_eq!(h.mem_available_kb, 16_384_000);
        assert_eq!(h.load1_milli, 2500);
        assert_eq!(h.disk_free_bytes, 100_000_000_000);
        assert_eq!(h.containers_running, 3);
        assert_eq!(
            h.as_spec(),
            HostSpec {
                cpu_milli: 8000,
                mem_mb: 32_000
            }
        );
    }

    #[test]
    fn optional_keys_default_and_unknown_keys_ignored() {
        let h =
            parse_headroom("# v1\nNPROC=4\nMEM_TOTAL_KB=8000000\nMEM_AVAIL_KB=4000000\nFUTURE=1\n")
                .unwrap();
        assert_eq!(
            (
                h.load1_milli,
                h.load1_available,
                h.disk_free_bytes,
                h.containers_running
            ),
            (0, false, 0, 0)
        );
        let measured_zero =
            parse_headroom("NPROC=4\nMEM_TOTAL_KB=8000000\nMEM_AVAIL_KB=4000000\nLOAD1_MILLI=0\n")
                .unwrap();
        assert_eq!(measured_zero.load1_milli, 0);
        assert!(measured_zero.load1_available);
    }

    #[test]
    fn disk_floor_needs_a_measured_sample_below_the_boundary() {
        let sample = |disk: &str| {
            parse_headroom(&format!(
                "NPROC=8\nMEM_TOTAL_KB=32768000\nMEM_AVAIL_KB=16384000\n{disk}"
            ))
            .unwrap()
        };
        let free = |bytes: u64| sample(&format!("DISK_FREE={bytes}\n"));
        assert!(free(1024 * 1024 * 1024).below_disk_floor());
        assert!(free(PLACEMENT_DISK_FLOOR_BYTES - 1).below_disk_floor());
        assert!(!free(PLACEMENT_DISK_FLOOR_BYTES).below_disk_floor());
        // A completely full disk is a measurement; a missing key is not.
        assert!(free(0).below_disk_floor());
        assert!(!sample("").below_disk_floor());
        // Samples stored before the availability flag existed stay unmeasured.
        let mut stored = serde_json::to_value(free(0)).unwrap();
        stored
            .as_object_mut()
            .unwrap()
            .remove("disk_free_available");
        let stored: Headroom = serde_json::from_value(stored).unwrap();
        assert!(!stored.below_disk_floor());
    }

    #[test]
    fn missing_or_zero_required_keys_err() {
        for junk in [
            "",
            "NPROC=4\n",
            "NPROC=4\nMEM_TOTAL_KB=1\n",
            "NPROC=0\nMEM_TOTAL_KB=1\nMEM_AVAIL_KB=1\n",
            "NPROC=4\nMEM_TOTAL_KB=0\nMEM_AVAIL_KB=1\n",
            "NPROC=four\nMEM_TOTAL_KB=1\nMEM_AVAIL_KB=1\n",
        ] {
            assert!(parse_headroom(junk).is_err(), "{junk:?}");
        }
    }

    #[test]
    fn out_of_range_counts_do_not_wrap() {
        // 2^32 + 1 must not wrap to 1 CPU, and 2^32 must not read as NPROC=0.
        for nproc in ["4294967297", "4294967296"] {
            let out = format!("NPROC={nproc}\nMEM_TOTAL_KB=1\nMEM_AVAIL_KB=1\n");
            let err = parse_headroom(&out).unwrap_err();
            assert!(err.contains("NPROC"), "{err}");
            assert!(!err.contains("NPROC=0"), "{err}");
        }
        // Optional counters saturate instead of wrapping to a small value,
        // including valid decimals larger than u64.
        let h = parse_headroom(
            "NPROC=4\nMEM_TOTAL_KB=1\nMEM_AVAIL_KB=1\nLOAD1_MILLI=4294967297\nCONTAINERS=4294967297\n",
        )
        .unwrap();
        assert_eq!((h.load1_milli, h.containers_running), (u32::MAX, u32::MAX));
        let h = parse_headroom(
            "NPROC=4\nMEM_TOTAL_KB=1\nMEM_AVAIL_KB=1\nLOAD1_MILLI=18446744073709551616\nCONTAINERS=18446744073709551616\n",
        )
        .unwrap();
        assert_eq!(
            (h.load1_milli, h.load1_available, h.containers_running),
            (u32::MAX, true, u32::MAX)
        );
        // The unsigned syntax also accepts one leading plus.
        let h = parse_headroom(
            "NPROC=4\nMEM_TOTAL_KB=1\nMEM_AVAIL_KB=1\nLOAD1_MILLI=+18446744073709551616\nCONTAINERS=+18446744073709551616\n",
        )
        .unwrap();
        assert_eq!(
            (h.load1_milli, h.load1_available, h.containers_running),
            (u32::MAX, true, u32::MAX)
        );
        // Malformed values remain unavailable.
        for bad in ["junk", "+", "++1", "-1"] {
            let out = format!(
                "NPROC=4\nMEM_TOTAL_KB=1\nMEM_AVAIL_KB=1\nLOAD1_MILLI={bad}\nCONTAINERS={bad}\n"
            );
            let h = parse_headroom(&out).unwrap();
            assert_eq!(
                (h.load1_milli, h.load1_available, h.containers_running),
                (0, false, 0),
                "{bad}"
            );
        }
    }

    fn spec(cpu: u32, mem: u64) -> HostSpec {
        HostSpec {
            cpu_milli: cpu,
            mem_mb: mem,
        }
    }

    #[test]
    fn ceiling_takes_the_pessimist_of_both_claims() {
        let probed = parse_headroom(FULL).unwrap(); // 8 cores / 32000 MiB
        // Declared 16 cores / 64 GiB: the probe caps it.
        let c =
            independent_effective_ceiling(Some(spec(16_000, 65_536)), Some(&probed), 100, 100, 100)
                .unwrap();
        assert_eq!(c, spec(8000, 32_000));
        // Declared smaller than probed: the declaration caps it.
        let c = independent_effective_ceiling(Some(spec(2000, 4096)), Some(&probed), 100, 100, 100)
            .unwrap();
        assert_eq!(c, spec(2000, 4096));
    }

    #[test]
    fn ceiling_single_source_and_none() {
        let probed = parse_headroom(FULL).unwrap();
        assert_eq!(
            independent_effective_ceiling(None, Some(&probed), 100, 100, 100).unwrap(),
            spec(8000, 32_000)
        );
        assert_eq!(
            independent_effective_ceiling(Some(spec(4000, 8192)), None, 100, 100, 100).unwrap(),
            spec(4000, 8192)
        );
        assert_eq!(
            independent_effective_ceiling(None, None, 200, 200, 85),
            None,
            "no source ⇒ dedicated-only"
        );
    }

    #[test]
    fn ceiling_applies_overcommit_then_safety() {
        // 8 cores × 200% × 85% = 13600 milli; 32000 MiB × 100% × 85% = 27200.
        let probed = parse_headroom(FULL).unwrap();
        let c = independent_effective_ceiling(None, Some(&probed), 200, 100, 85).unwrap();
        assert_eq!(c, spec(13_600, 27_200));
        // safety clamps: 0 ⇒ 1%, >100 ⇒ 100%.
        let floor = independent_effective_ceiling(None, Some(&probed), 100, 100, 0).unwrap();
        assert_eq!(floor, spec(80, 320));
        let full = independent_effective_ceiling(None, Some(&probed), 100, 100, 500).unwrap();
        assert_eq!(full, spec(8000, 32_000));
    }

    #[test]
    fn ceiling_widens_probe_memory_before_overcommit() {
        let mem_total_kb = 18_000_000_000_000_000_000;
        let probed = Headroom {
            cpus: 1,
            mem_total_kb,
            mem_available_kb: mem_total_kb,
            load1_milli: 0,
            load1_available: false,
            disk_free_bytes: 0,
            disk_free_available: false,
            containers_running: 0,
        };
        let base_mem_mb = mem_total_kb / 1024;
        let expected = (u128::from(base_mem_mb) * 1600 / 100 * 85 / 100) as u64;
        let ceiling = independent_effective_ceiling(None, Some(&probed), 100, 1600, 85)
            .expect("probe supplies capacity");
        assert_eq!(ceiling.mem_mb, expected);
    }

    #[test]
    fn ceiling_mem_math_saturates_instead_of_overflowing() {
        // A huge declared mem_mb times overcommit must not panic (debug) or
        // wrap to a tiny ceiling (release); the exact u128 product is kept.
        let huge = spec(1000, u64::MAX / 100 + 1);
        let c = independent_effective_ceiling(Some(huge), None, 100, 200, 100).unwrap();
        assert_eq!(c.mem_mb, (u64::MAX / 100 + 1) * 2);
        assert!(c.mem_mb >= u64::MAX / 200, "no wrap to a tiny ceiling");
        let c = independent_effective_ceiling(Some(spec(1000, 1 << 40)), None, 100, u32::MAX, 100)
            .unwrap();
        assert!(c.mem_mb >= 1 << 40, "large overcommit saturates upward");
    }

    #[test]
    fn live_mem_gate_edges() {
        let probed = parse_headroom(FULL).unwrap(); // 16_000_000 KB avail = 15_625 MiB... (16384000/1024=16000)
        // 16000 MiB available × 85% = 13600 MiB budget.
        assert!(live_mem_gate_ok(&probed, 85, 13_600));
        assert!(!live_mem_gate_ok(&probed, 85, 13_601));
        assert!(live_mem_gate_ok(&probed, 100, 16_000));
        assert!(!live_mem_gate_ok(&probed, 100, 16_001));
    }

    #[test]
    fn job_counts_parse_beside_headroom_keys() {
        let out = format!("{FULL}RUNNING=1\nQUEUED=2\n");
        assert_eq!(
            parse_job_counts(&out).unwrap(),
            JobCounts {
                running: 1,
                queued: 2
            }
        );
        // Unknown keys around them are ignored by both parsers.
        assert!(parse_headroom(&out).is_ok());
    }

    #[test]
    fn job_counts_require_both_keys() {
        for junk in ["", "RUNNING=1\n", "QUEUED=1\n", "RUNNING=x\nQUEUED=1\n"] {
            assert!(parse_job_counts(junk).is_err(), "{junk:?}");
        }
    }

    #[test]
    fn builder_sample_requires_headroom_and_job_counts() {
        let out = format!("{FULL}RUNNING=3\nQUEUED=4\n");
        let sample = parse_builder_sample(&out).unwrap();
        assert_eq!(sample.headroom.cpus, 8);
        assert_eq!(sample.headroom.load1_milli, 2500);
        assert!(sample.headroom.load1_available);
        assert_eq!(sample.headroom.disk_free_bytes, 100_000_000_000);
        assert_eq!(
            sample.jobs,
            JobCounts {
                running: 3,
                queued: 4
            }
        );
        assert!(parse_builder_sample(FULL).is_err());
        assert!(parse_builder_sample("RUNNING=3\nQUEUED=4\n").is_err());
    }

    #[test]
    fn headroom_serde_round_trip() {
        let h = parse_headroom(FULL).unwrap();
        let j = serde_json::to_string(&h).unwrap();
        assert_eq!(serde_json::from_str::<Headroom>(&j).unwrap(), h);
    }

    #[test]
    fn linger_parser() {
        assert_eq!(parse_linger("LINGER=no\n"), Linger::Off);
        assert_eq!(parse_linger("motd\nLINGER=yes\n"), Linger::On);
        assert_eq!(parse_linger(""), Linger::Unknown);
        assert_eq!(parse_linger("LINGER=\n"), Linger::Unknown);
        assert!(linger_notice("h").contains("sudo loginctl enable-linger $USER"));
    }
}
