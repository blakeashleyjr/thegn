#!/usr/bin/env python3
"""Validate the native remote-view receipt and the profile used by the GUI."""

from __future__ import annotations

import pathlib
import sys
import time


def panel_lines(lines: list[str]) -> list[str]:
    start = next(
        (index for index, line in enumerate(lines) if 'group "Details panel"' in line),
        None,
    )
    if start is None:
        return []
    indent = len(lines[start]) - len(lines[start].lstrip())
    result = []
    for line in lines[start + 1 :]:
        if line.strip() and len(line) - len(line.lstrip()) <= indent:
            break
        result.append(line)
    return result


def receipt_errors(path: pathlib.Path) -> list[str]:
    try:
        lines = path.read_text(encoding="utf-8").splitlines()
    except OSError:
        return ["renderer receipt is not available yet"]
    row = next((line for line in lines if '"Worktree gui-remote,' in line), None)
    if row is None or "selected" not in row:
        return ["renderer receipt does not show gui-remote selected in the sidebar"]
    panel = panel_lines(lines)
    if not panel:
        return ["renderer receipt has no Details panel group"]
    if not any("REMOTE-NOTE.md" in line for line in panel):
        return ["Details panel receipt omits daemon-owned REMOTE-NOTE.md"]
    ci = next((i for i, line in enumerate(panel) if '"CI"' in line), None)
    if ci is None or not any("not configured" in line for line in panel[ci + 1 :]):
        return ["Details panel receipt omits the daemon's unavailable CI field"]
    return []


def wait_for_complete_receipt(path: pathlib.Path, timeout: float) -> bool:
    deadline = time.monotonic() + timeout
    while True:
        if not receipt_errors(path):
            return True
        if time.monotonic() >= deadline:
            return False
        time.sleep(0.1)


def profile_errors(root: pathlib.Path) -> list[str]:
    if not root.is_dir():
        return ["client profile root is missing"]
    errors = []
    for path in root.rglob("*"):
        if path.name == ".git" or (
            path.is_dir() and path.name in {"worktrees", "repositories", ".thegn"}
        ):
            errors.append(f"client profile contains local workspace data: {path}")
        if path.is_file() and path.suffix.lower() in {".db", ".sqlite", ".sqlite3"}:
            errors.append(f"client profile contains a database: {path}")
    return errors


def main(args: list[str]) -> int:
    valid = len(args) == 3 and args[0] == "wait"
    valid |= len(args) == 2 and args[0] in {"complete", "clean-profile"}
    if not valid:
        print(
            "usage: remote_view_receipt.py complete RECEIPT | wait RECEIPT SECONDS | "
            "clean-profile PROFILE",
            file=sys.stderr,
        )
        return 2
    path = pathlib.Path(args[1])
    if args[0] == "wait":
        try:
            timeout = float(args[2])
        except (IndexError, ValueError):
            print("wait timeout must be a number of seconds", file=sys.stderr)
            return 2
        if wait_for_complete_receipt(path, timeout):
            return 0
        errors = receipt_errors(path)
    else:
        errors = profile_errors(path) if args[0] == "clean-profile" else receipt_errors(path)
    for error in errors:
        print(error, file=sys.stderr)
    return 1 if errors else 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
