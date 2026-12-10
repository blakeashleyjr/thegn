#!/usr/bin/env python3
"""Validate the checked-in launch media and its privacy manifest."""

from __future__ import annotations

import struct
import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
MEDIA = ROOT / "docs/assets/demo"
EXPECTED = {f"{n:02d}-{name}.png" for n, name in enumerate((
    "overview", "worktrees", "palette", "review", "merge-queue", "agent-pane",
    "sandbox", "search", "drawer", "media"), 1)}


def png_size(path: Path) -> tuple[int, int]:
    data = path.read_bytes()
    if len(data) < 24 or data[:8] != b"\x89PNG\r\n\x1a\n" or data[12:16] != b"IHDR":
        raise ValueError(f"{path.name}: not a PNG")
    return struct.unpack(">II", data[16:24])


def main() -> None:
    manifest = (MEDIA / "README.md").read_text(encoding="utf-8")
    if "privacy scan: passed" not in manifest.lower():
        raise SystemExit("media manifest does not record a passing privacy scan")
    source = (ROOT / "scripts/generate-demo-media.py").read_text(encoding="utf-8")
    private_patterns = (
        r"/[Hh]ome/|/[Uu]sers/", r"[\w.+-]+@[\w.-]+\.[A-Za-z]{2,}",
        r"\b(?:\d{1,3}\.){3}\d{1,3}\b", r"(?:sk-|ghp_|xox[baprs]-)[A-Za-z0-9_-]+",
    )
    for pattern in private_patterns:
        if re.search(pattern, source) or re.search(pattern, manifest):
            raise SystemExit(f"privacy scan found source text matching {pattern!r}")
    actual = {p.name for p in MEDIA.glob("*.png") if p.name != "social-preview.png"}
    if actual != EXPECTED:
        raise SystemExit(f"unexpected still set: {sorted(actual ^ EXPECTED)}")
    for name in sorted(EXPECTED):
        if png_size(MEDIA / name) != (1280, 720):
            raise SystemExit(f"{name}: expected 1280x720")
    if png_size(MEDIA / "social-preview.png") != (1280, 640):
        raise SystemExit("social-preview.png: expected 1280x640")
    print(f"checked {len(EXPECTED)} stills and social-preview.png; privacy scan: passed")


if __name__ == "__main__":
    main()
