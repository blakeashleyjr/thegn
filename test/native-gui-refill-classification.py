#!/usr/bin/env python3
"""Contract tests for native GUI refill dispatch classification."""

import importlib.util
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("native_gui_refill", ROOT / "scripts/native_gui_refill.py")
assert SPEC and SPEC.loader
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)


def test_terminal_dispatch_does_not_block_but_live_does() -> None:
    rows = [
        {"id": 1, "issue_id": "linear:THE-1", "status": "done", "liveness": "exited-unverified"},
        {"id": 2, "issue_id": "linear:THE-1", "status": "running", "liveness": "live"},
        {"id": 3, "issue_id": "linear:THE-1", "status": "keep", "liveness": "closed"},
    ]
    result = MODULE.classify(rows, "linear:THE-1")
    assert result["state"] == "active"
    assert result["reason"] == "issue_has_live_dispatch"
    assert [row["dispatch_id"] for row in result["dispatches"]] == [2]
    assert result["dependency_checks_required"] is False
    assert result["refill_started"] is False


def test_held_and_unknown_rows_remain_blocked() -> None:
    cases = [
        ("exited-unverified", "waiting_on_proof", "issue_waiting_on_dispatch_proof"),
        ("parked", "waiting_on_review", "issue_waiting_on_review_or_human"),
        (None, "unknown_open_state", "issue_has_open_or_unknown_dispatch"),
        ({"unexpected": "shape"}, "unknown_open_state", "issue_has_open_or_unknown_dispatch"),
        ("future-value", "unknown_open_state", "issue_has_open_or_unknown_dispatch"),
    ]
    for liveness, state, reason in cases:
        result = MODULE.classify(
            [{"id": 11, "issue_id": "THE-2", "status": "running", "liveness": liveness}],
            "THE-2",
        )
        assert (result["state"], result["reason"]) == (state, reason)
        assert result["dependency_checks_required"] is False


def test_clear_issue_only_advances_to_dependency_check() -> None:
    result = MODULE.classify(
        [{"id": 7, "issue_id": "THE-elsewhere", "status": "running", "liveness": "live"}],
        "THE-3",
    )
    assert result["state"] == "clear"
    assert result["dependency_checks_required"] is True
    assert result["refill_started"] is False


def test_duplicate_ids_and_malformed_snapshot_fail_closed() -> None:
    for rows in (
        [{"id": 1, "issue_id": "THE-4"}, {"id": 1, "issue_id": "THE-4"}],
        {"id": 1, "issue_id": "THE-4"},
    ):
        try:
            MODULE.classify(rows, "THE-4")
        except ValueError:
            pass
        else:
            raise AssertionError("invalid dispatch snapshot was admitted")


if __name__ == "__main__":
    tests = [value for name, value in globals().items() if name.startswith("test_")]
    for test in tests:
        test()
    print(f"{len(tests)} native GUI refill classification tests passed")
