#!/usr/bin/env bash
# THE-655: run the pool admission matrix and write raw evidence.
#
#   scripts/perf/pool-admission-matrix.sh OUT_DIR [REPS] [CPU_SETS...]
#
# Builds the release harness once, then for every repetition runs every
# configuration under each CPU set (taskset), rotating the configuration order
# per repetition so drift does not line up with one configuration. Runs with
# the same repetition index form a pair across configurations. Writes
# OUT_DIR/runs.jsonl (one line per run phase), OUT_DIR/samples.csv (one row per
# interactive request) and OUT_DIR/manifest.json. Linux only (taskset, /proc).
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."

out=${1:?usage: pool-admission-matrix.sh OUT_DIR [REPS] [CPU_SETS...]}
reps=${2:-5}
shift $(($# > 1 ? 2 : 1))
cpu_sets=("$@")
[[ ${#cpu_sets[@]} -gt 0 ]] || cpu_sets=(0 0-1 0-3)

# label workers blocking bg keep_alive_ms [--lane]
configs=(
  "cur 4 8 8 45000"
  "bg6 4 8 6 45000"
  "b16 4 16 8 45000"
  "ka3 4 8 8 3000"
  "w8b32 8 32 8 3000"
  "wpar par 8 8 45000"
  "lane 4 8 8 45000 --lane"
)

source_head=$(git rev-parse HEAD)
source_dirty=$(git status --porcelain --untracked-files=no)
cargo build --release --locked -p thegn-host --example pool_admission_matrix
bin=${CARGO_TARGET_DIR:-target}/release/examples/pool_admission_matrix
mkdir -p "$out"
: >"$out/runs.jsonl"
rm -f "$out/samples.csv"

n=${#configs[@]}
for ((rep = 1; rep <= reps; rep++)); do
  for cpus in "${cpu_sets[@]}"; do
    ncpu=$(taskset -c "$cpus" nproc)
    for ((i = 0; i < n; i++)); do
      read -r label workers blocking bg ka lane <<<"${configs[$(((i + rep) % n))]}"
      [[ $workers == par ]] && workers=$ncpu
      taskset -c "$cpus" "$bin" --label "$label" --workers "$workers" \
        --blocking "$blocking" --bg "$bg" --keep-alive-ms "$ka" ${lane:+"$lane"} \
        --rep "$rep" --samples "$out/samples.csv" >>"$out/runs.jsonl"
      echo "rep $rep cpus $cpus $label done" >&2
    done
  done
done

SOURCE_HEAD="$source_head" SOURCE_DIRTY="$source_dirty" \
  python3 -B - "$out" "$reps" "${cpu_sets[@]}" <<'PY'
import json, os, platform, subprocess, sys
out, reps, cpu_sets = sys.argv[1], int(sys.argv[2]), sys.argv[3:]
def sh(*a):
    try:
        return subprocess.run(a, capture_output=True, text=True, check=True).stdout.strip()
    except Exception:
        return None
def cpuinfo():
    try:
        for line in open("/proc/cpuinfo"):
            if line.startswith("model name"):
                return line.split(":", 1)[1].strip()
    except OSError:
        return None
def meminfo():
    try:
        return open("/proc/meminfo").readline().split(":", 1)[1].strip()
    except OSError:
        return None
manifest = {
    "issue": "THE-655",
    "harness": "crates/thegn-host/examples/pool_admission_matrix.rs",
    "driver": "scripts/perf/pool-admission-matrix.sh",
    "source_head": os.environ["SOURCE_HEAD"],
    "source_dirty": bool(os.environ["SOURCE_DIRTY"]),
    "rustc": sh("rustc", "--version"),
    "profile": "release (workspace profile), --locked",
    "platform": platform.platform(),
    "cpu": cpuinfo(),
    "online_cpus": os.cpu_count(),
    "memory": meminfo(),
    "cgroup_cpu_max": (open("/sys/fs/cgroup/cpu.max").read().strip()
                       if os.path.exists("/sys/fs/cgroup/cpu.max") else None),
    "reps": reps,
    "cpu_sets": cpu_sets,
    "phases": ["cold", "warm"],
    "phase_ms": 3000,
    "gap_ms": 4000,
    "configs": {
        "cur": "4 workers / 8 blocking / 8 bg permits / 45 s keep-alive (production)",
        "bg6": "4 / 8 / 6 bg / 45 s: two blocking threads not reachable by bg work",
        "b16": "4 / 16 / 8 bg / 45 s: headroom by more blocking threads",
        "ka3": "4 / 8 / 8 / 3 s keep-alive: keep-alive churn only",
        "w8b32": "8 / 32 / 8 / 3 s: the values the issue text cites",
        "wpar": "workers = available parallelism / 8 / 8 / 45 s",
        "lane": "production pool, interactive on one dedicated thread (separate-runtime proxy)",
    },
    "workload": {
        "interactive": "every 40 ms +-25% deterministic jitter; 1.5M-iteration CPU loop + 10 ms blocking wait; direct spawn_blocking; result to event-loop channel",
    "background": "fixed 200 ms burst arrivals, 10 attempts per burst, job class chosen from attempt index before try_acquire; 3/5 offered jobs are 500 ms blocking waits, 2/5 submit 8 x 20M-iteration scans to the native scan pool and wait",
    "direct": "fixed 50 ms arrivals, one 30 ms blocking wait per arrival via spawn_blocking outside the cap",
        "scan_pool_cap": "clamp(available_parallelism / 2, 1, 2), persistent threads",
    },
}
with open(os.path.join(out, "manifest.json"), "w") as f:
    json.dump(manifest, f, indent=2)
    f.write("\n")
PY
echo "wrote $out" >&2
