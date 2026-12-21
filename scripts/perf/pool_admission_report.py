#!/usr/bin/env python3
"""THE-655: summarize pool admission matrix evidence as Markdown tables.

    python3 scripts/perf/pool_admission_report.py OUT_DIR

Pools interactive samples across repetitions per (cpus, config, phase), and
compares each configuration with `cur` per repetition (paired by rep index).
Percentiles are nearest-rank over raw samples, in milliseconds.
"""

import csv
import json
import math
import statistics
import sys
from collections import defaultdict
from pathlib import Path

ORDER = ["cur", "bg6", "b16", "ka3", "w8b32", "wpar", "lane"]


def pct(values, p):
    if not values:
        return float("nan")
    s = sorted(values)
    rank = max(1, math.ceil(p / 100 * len(s)))
    return s[min(rank, len(s)) - 1]


def ms(us):
    return "-" if us != us else f"{us / 1000:.1f}"


def main(out):
    out = Path(out)
    runs = [json.loads(l) for l in (out / "runs.jsonl").read_text().splitlines() if l.strip()]
    samples = defaultdict(list)
    per_rep = defaultdict(list)
    with open(out / "samples.csv") as f:
        for row in csv.DictReader(f):
            key = (int(row["cpus"]), row["label"], row["phase"])
            samples[key].append(row)
            per_rep[key + (int(row["rep"]),)].append(int(row["sink_us"]))
    by_key = defaultdict(list)
    for r in runs:
        by_key[(r["cpus"], r["label"], r["phase"])].append(r)
    blocking = {r["label"]: r["blocking"] for r in runs}

    cpus_list = sorted({k[0] for k in samples})
    for phase in ["cold", "warm"]:
        print(f"\n### {phase} phase\n")
        print("| CPUs | config | n | queue p50/p95/p99 | exec p50/p95 | sink p50/p95/p99 | "
              "sat. at submit | queue p95 sat / free | exec OS delay p95 | bg done | bg refused | "
              "direct done | threads peak | thread starts | CPU ms | RSS HWM MiB |")
        print("|" + "---|" * 16)
        for cpus in cpus_list:
            for label in ORDER:
                rows = samples.get((cpus, label, phase))
                if not rows:
                    continue
                q = [int(r["queue_us"]) for r in rows]
                e = [int(r["exec_us"]) for r in rows]
                s = [int(r["sink_us"]) for r in rows]
                sat = [r for r in rows if int(r["busy_at_submit"]) >= blocking[label]]
                free = [r for r in rows if int(r["busy_at_submit"]) < blocking[label]]
                osd = [int(r["exec_os_delay_us"]) for r in rows if r["exec_os_delay_us"] != "null"]
                rs = by_key[(cpus, label, phase)]
                med = lambda k: statistics.median(r[k] for r in rs if r[k] is not None)
                print(
                    f"| {cpus} | {label} | {len(rows)} | "
                    f"{ms(pct(q, 50))}/{ms(pct(q, 95))}/{ms(pct(q, 99))} | "
                    f"{ms(pct(e, 50))}/{ms(pct(e, 95))} | "
                    f"{ms(pct(s, 50))}/{ms(pct(s, 95))}/{ms(pct(s, 99))} | "
                    f"{100 * len(sat) / len(rows):.0f}% | "
                    f"{ms(pct([int(r['queue_us']) for r in sat], 95))} / "
                    f"{ms(pct([int(r['queue_us']) for r in free], 95))} | "
                    f"{ms(pct(osd, 95))} | {med('bg_done'):.0f} | {med('bg_refused'):.0f} | "
                    f"{med('direct_done'):.0f} | {med('threads_peak'):.0f} | "
                    f"{med('threads_started'):.0f} | {med('cpu_ms'):.0f} | "
                    f"{med('rss_kib_hwm') / 1024:.1f} |"
                )

    print("\n### Paired sink p95 versus `cur` (same CPU set, phase and repetition)\n")
    print("| CPUs | phase | config | median paired delta ms | reps better / total |")
    print("|---|---|---|---|---|")
    reps = sorted({k[3] for k in per_rep})
    for cpus in cpus_list:
        for phase in ["cold", "warm"]:
            for label in ORDER[1:]:
                deltas = []
                for rep in reps:
                    a = per_rep.get((cpus, "cur", phase, rep))
                    b = per_rep.get((cpus, label, phase, rep))
                    if a and b:
                        deltas.append(pct(b, 95) - pct(a, 95))
                if deltas:
                    better = sum(1 for d in deltas if d < 0)
                    print(f"| {cpus} | {phase} | {label} | {ms(statistics.median(deltas))} | "
                          f"{better} / {len(deltas)} |")


if __name__ == "__main__":
    main(sys.argv[1])
