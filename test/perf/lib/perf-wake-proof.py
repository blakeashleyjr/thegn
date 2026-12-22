#!/usr/bin/env python3
"""Summarize idle wake-rate evidence from the native perf rollup log."""

import json
import math
import re
import sys
from pathlib import Path


def field(line, name):
    match = re.search(rf"(?:^|[\s{{,]){re.escape(name)}(?:=|\s*:\s*)([0-9]+(?:\.[0-9]+)?)", line)
    return float(match.group(1)) if match else None


def check_lines(lines, ceiling, frame_budget_us):
    rolls = []
    stalls = []
    for line in lines:
        if "perf rollup" in line:
            wakes, idle = field(line, "wakes_per_s"), field(line, "idle_ratio")
            if wakes is None or idle is None:
                raise ValueError("perf rollup is missing numeric wakes_per_s or idle_ratio")
            if not math.isfinite(wakes) or wakes < 0 or not math.isfinite(idle) or not 0 <= idle <= 1:
                raise ValueError("perf rollup has out-of-range wakes_per_s or idle_ratio")
            if idle > 0.95:
                render_p50 = field(line, "render_p50_us")
                if render_p50 is None or not math.isfinite(render_p50) or render_p50 < 0:
                    raise ValueError("perf rollup is missing numeric render_p50_us")
                rolls.append((wakes, idle))
                if render_p50 > frame_budget_us:
                    stalls.append({"render_p50_us": render_p50, "budget_us": frame_budget_us})
        if "slow frames: submission-path p50 over budget" in line:
            p50, budget = field(line, "render_p50_us"), field(line, "budget_us")
            if p50 is None or budget is None:
                raise ValueError("slow-frame warning is missing numeric render_p50_us or budget_us")
            if not math.isfinite(p50) or not math.isfinite(budget) or budget <= 0:
                raise ValueError("slow-frame warning has invalid render_p50_us or budget_us")
            stalls.append({"render_p50_us": p50, "budget_us": budget})
    if not rolls:
        raise ValueError("no idle perf rollup was captured for the measured window")
    maximum = max(wakes for wakes, _ in rolls)
    if maximum > ceiling:
        raise ValueError(f"idle wake rate {maximum:g}/s exceeds fixed ceiling {ceiling:g}/s")
    if stalls:
        worst = max(stalls, key=lambda stall: stall["render_p50_us"] - stall["budget_us"])
        raise ValueError(
            "genuine slow-frame stall: submission-path p50 "
            f"{worst['render_p50_us']:g}us exceeds {worst['budget_us']:g}us budget"
        )
    return {
        "status": "ok",
        "idle_rollups": len(rolls),
        "max_idle_wakes_per_s": maximum,
        "idle_ratio_min": min(idle for _, idle in rolls),
        "ceiling_per_s": ceiling,
        "slow_frame_warnings": len(stalls),
    }


def check(path, ceiling, frame_budget_us):
    return check_lines(
        Path(path).read_text(encoding="utf-8", errors="strict").splitlines(),
        ceiling,
        frame_budget_us,
    )


def fixture_self_test():
    quiet = "INFO thegn::perf perf rollup wakes_per_s=4.5 idle_ratio=0.98 render_p50_us=100"
    busy = "INFO thegn::perf perf rollup wakes_per_s=90 idle_ratio=0.70 render_p50_us=200"
    result = check_lines([busy, quiet], 20, 16000)
    assert result["idle_rollups"] == 1 and result["max_idle_wakes_per_s"] == 4.5
    assert result["slow_frame_warnings"] == 0
    cases = [
        (["INFO thegn::perf perf rollup wakes_per_s=not-a-number idle_ratio=0.98"], "numeric"),
        (["INFO thegn::perf perf rollup wakes_per_s=4 idle_ratio=1.2"], "out-of-range"),
        (["INFO thegn::perf perf rollup wakes_per_s=22 idle_ratio=0.99 render_p50_us=100"], "exceeds fixed ceiling"),
        ([quiet, "WARN thegn::perf render_p50_us=24000 budget_us=16000 slow frames: submission-path p50 over budget"], "genuine slow-frame stall"),
    ]
    for lines, expected in cases:
        try:
            check_lines(lines, 20, 16000)
        except ValueError as error:
            if expected not in str(error):
                raise AssertionError(f"expected {expected!r} failure, got {error!r}") from error
        else:
            raise AssertionError(f"fixture unexpectedly passed: {lines}")
    print(f"perf wake fixtures: PASS ({len(cases) + 1} cases)")


def main():
    if sys.argv[1:] == ["self-test"]:
        fixture_self_test()
        return
    if len(sys.argv) != 4:
        raise ValueError("usage: perf-wake-proof.py self-test | LOG CEILING FRAME_BUDGET_US")
    result = check(sys.argv[1], float(sys.argv[2]), float(sys.argv[3]))
    print(json.dumps(result, separators=(",", ":")))


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError) as error:
        print(error, file=sys.stderr)
        raise SystemExit(1)
