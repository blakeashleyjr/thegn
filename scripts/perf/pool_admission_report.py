#!/usr/bin/env python3
"""Summarize current THE-655 pool admission evidence from JSONL and CSV."""

import csv
import json
import math
import statistics
import sys
from collections import defaultdict
from pathlib import Path


def pct(values, p):
    if not values:
        return float("nan")
    ordered = sorted(values)
    return ordered[min(len(ordered) - 1, max(0, math.ceil(p * len(ordered)) - 1))]


def main(out):
    out = Path(out)
    runs = [json.loads(line) for line in (out / "runs.jsonl").read_text().splitlines() if line.strip()]
    with (out / "samples.csv").open() as stream:
        samples = list(csv.DictReader(stream))
    required = {"arrival_to_submit_us", "submit_to_start_us", "active_at_submit", "queued_at_submit"}
    missing = required - set(samples[0] if samples else ())
    if missing:
        raise SystemExit("evidence uses an older schema; rerun the matrix: " + ", ".join(sorted(missing)))

    grouped = defaultdict(list)
    for row in samples:
        grouped[(int(row["cpus"]), row["label"], row["phase"])].append(row)
    print("| CPUs | config | phase | n | arrival→submit p95 ms | submit→start p95 ms | sink p95 ms | active / queued at submit (median) |")
    print("|---:|---|---|---:|---:|---:|---:|---:|")
    for key in sorted(grouped):
        rows = grouped[key]
        to_ms = lambda name: [int(row[name]) / 1000 for row in rows]
        active = statistics.median(int(row["active_at_submit"]) for row in rows)
        queued = statistics.median(int(row["queued_at_submit"]) for row in rows)
        print(f"| {key[0]} | {key[1]} | {key[2]} | {len(rows)} | {pct(to_ms('arrival_to_submit_us'), .95):.1f} | "
              f"{pct(to_ms('submit_to_start_us'), .95):.1f} | {pct(to_ms('sink_us'), .95):.1f} | {active:.0f} / {queued:.0f} |")

    print("\n| CPUs | config | phase | I/O offered / refused / done | scans offered / refused / done | direct offered / done | RSS phase peak / cumulative HWM KiB |")
    print("|---:|---|---|---:|---:|---:|---:|")
    for run in sorted(runs, key=lambda row: (row["cpus"], row["label"], row["phase"])):
        print(f"| {run['cpus']} | {run['label']} | {run['phase']} | "
              f"{run['io_offered']} / {run['io_refused']} / {run['io_done']} | "
              f"{run['scan_offered']} / {run['scan_refused']} / {run['scan_done']} | "
              f"{run['direct_offered']} / {run['direct_done']} | "
              f"{run['rss_kib_phase_peak']} / {run['rss_kib_hwm_cumulative']} |")


if __name__ == "__main__":
    main(sys.argv[1])
