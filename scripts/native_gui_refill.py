#!/usr/bin/env python3
"""Classify issue dispatches before a native-GUI worker refill is considered.

This is a read-only preflight. It does not start workers or decide whether
dependency receipts and platform gates are satisfied.
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path
from typing import Any


TERMINAL = {"done", "failed", "abandoned", "merged", "landed", "superseded", "keep"}
LIVENESS = {
    "live": ("active", "issue_has_live_dispatch"),
    "exited-unverified": ("waiting_on_proof", "issue_waiting_on_dispatch_proof"),
    "parked": ("waiting_on_review", "issue_waiting_on_review_or_human"),
}


def classify(rows: Any, issue_id: str) -> dict[str, Any]:
    """Fail closed if any dispatch for the issue is nonterminal or unknown."""
    if not isinstance(rows, list):
        raise ValueError("dispatch snapshot must be a JSON array")
    relevant: list[dict[str, Any]] = []
    seen: set[int] = set()
    for row in rows:
        if not isinstance(row, dict) or not isinstance(row.get("id"), int) or isinstance(row.get("id"), bool):
            raise ValueError("dispatch snapshot contains a row without an integer id")
        if row["id"] in seen:
            raise ValueError(f"dispatch snapshot repeats row id {row['id']}")
        seen.add(row["id"])
        if row.get("issue_id") == issue_id and row.get("status") not in TERMINAL:
            live = row.get("liveness")
            disposition, reason = (
                LIVENESS.get(live, ("unknown_open_state", "issue_has_open_or_unknown_dispatch"))
                if isinstance(live, str)
                else ("unknown_open_state", "issue_has_open_or_unknown_dispatch")
            )
            relevant.append({
                "dispatch_id": row["id"],
                "status": row.get("status"),
                "liveness": live,
                "disposition": disposition,
                "reason": reason,
            })
    # Unknown evidence wins; otherwise report the most actionable held state.
    order = ("unknown_open_state", "active", "waiting_on_proof", "waiting_on_review")
    dispositions = {item["disposition"] for item in relevant}
    state = next((value for value in order if value in dispositions), "clear")
    reason = next((item["reason"] for item in relevant if item["disposition"] == state), None)
    return {
        "issue_id": issue_id,
        "state": state,
        "reason": reason,
        "dispatches": relevant,
        "dependency_checks_required": state == "clear",
        "refill_started": False,
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dispatch-snapshot", required=True, type=Path)
    parser.add_argument("--issue", required=True)
    args = parser.parse_args(argv)
    try:
        result = classify(json.loads(args.dispatch_snapshot.read_text(encoding="utf-8")), args.issue)
    except (OSError, json.JSONDecodeError, ValueError) as error:
        print(json.dumps({"error": str(error)}), file=sys.stderr)
        return 2
    print(json.dumps(result, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
