#!/usr/bin/env python3
"""Wait for a release workflow run, retrying transient GitHub reads."""

from __future__ import annotations

import os
import re
import subprocess
import sys
import time
from pathlib import Path


def watch(run_id: str) -> int:
    if not re.fullmatch(r"[0-9]{1,20}", run_id):
        print("release-alpha: run ID must contain 1 to 20 decimal digits", file=sys.stderr)
        return 2

    helper = Path(__file__).resolve().parents[1] / ".github/scripts/gh-retry.sh"
    interval = float(os.environ.get("RELEASE_POLL_INTERVAL", "15"))
    if interval < 0:
        print("release-alpha: RELEASE_POLL_INTERVAL must be nonnegative", file=sys.stderr)
        return 2

    while True:
        result = subprocess.run(
            [
                "bash",
                str(helper),
                "gh",
                "run",
                "view",
                run_id,
                "--json",
                "status,conclusion",
                "--jq",
                '.status + "\\t" + (.conclusion // "")',
            ],
            check=False,
            capture_output=True,
            text=True,
        )
        if result.returncode != 0:
            sys.stderr.write(result.stderr)
            return result.returncode

        fields = result.stdout.rstrip("\n").split("\t")
        if len(fields) != 2:
            print("release-alpha: GitHub returned an invalid workflow run state", file=sys.stderr)
            return 1
        status, conclusion = fields
        print(f"release-alpha: run {run_id} is {status}" + (f" ({conclusion})" if conclusion else ""))
        if status == "completed":
            if conclusion == "success":
                return 0
            print(f"release-alpha: release run {run_id} concluded {conclusion or 'unknown'}", file=sys.stderr)
            return 1
        if status not in {"queued", "in_progress", "waiting", "requested", "pending"}:
            print(f"release-alpha: unexpected workflow run status {status!r}", file=sys.stderr)
            return 1
        time.sleep(interval)


def main(argv: list[str]) -> int:
    if len(argv) != 2 or argv[0] != "watch":
        print(f"usage: {Path(sys.argv[0]).name} watch <run-id>", file=sys.stderr)
        return 2
    return watch(argv[1])


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
