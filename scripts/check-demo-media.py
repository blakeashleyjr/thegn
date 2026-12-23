#!/usr/bin/env python3
"""Validate the checked-in launch media and its privacy manifest."""

from __future__ import annotations

import hashlib
import re
import struct
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
MEDIA = ROOT / "docs/assets/demo"
EXPECTED = {f"{n:02d}-{name}.png" for n, name in enumerate((
    "overview", "worktrees", "palette", "review", "merge-queue", "agent-pane",
    "sandbox", "search", "drawer", "media"), 1)}
ANIMATED = {"hero.gif", "hero.mp4"}


def png_size(path: Path) -> tuple[int, int]:
    data = path.read_bytes()
    if len(data) < 24 or data[:8] != b"\x89PNG\r\n\x1a\n" or data[12:16] != b"IHDR":
        raise ValueError(f"{path.name}: not a PNG")
    return struct.unpack(">II", data[16:24])


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def reviewed_hashes(manifest: str) -> dict[str, str]:
    hashes = {}
    for line in manifest.splitlines():
        if not line.startswith("| `"):
            continue
        cells = [cell.strip() for cell in line.strip("|").split("|")]
        if len(cells) < 4:
            continue
        name = cells[0].strip("`")
        digest = cells[3].strip("`")
        if re.fullmatch(r"[0-9a-f]{64}", digest):
            hashes[name] = digest
    return hashes


def verify_reviewed_hash(path: Path, expected: str) -> None:
    actual = sha256(path)
    if actual != expected:
        raise SystemExit(f"{path.name}: SHA-256 differs from the visually and metadata reviewed file")


def main() -> None:
    manifest = (MEDIA / "README.md").read_text(encoding="utf-8")
    actual = {p.name for p in MEDIA.glob("*.png") if p.name != "social-preview.png"}
    if actual != EXPECTED:
        raise SystemExit(f"unexpected still set: {sorted(actual ^ EXPECTED)}")
    actual_animated = {p.name for p in MEDIA.glob("hero.*") if p.suffix in {".gif", ".mp4"}}
    if actual_animated != ANIMATED:
        raise SystemExit(f"unexpected animated media set: {sorted(actual_animated ^ ANIMATED)}")
    for name in sorted(EXPECTED):
        if png_size(MEDIA / name) != (1280, 720):
            raise SystemExit(f"{name}: expected 1280x720")
    if png_size(MEDIA / "social-preview.png") != (1280, 640):
        raise SystemExit("social-preview.png: expected 1280x640")
    expected_hashes = EXPECTED | {"social-preview.png"} | ANIMATED
    recorded = reviewed_hashes(manifest)
    if set(recorded) != expected_hashes:
        raise SystemExit(f"manifest review hashes do not match media set: {sorted(expected_hashes ^ set(recorded))}")
    for name, digest in sorted(recorded.items()):
        verify_reviewed_hash(MEDIA / name, digest)
    print(
        f"checked {len(EXPECTED)} stills, social-preview.png, and {len(ANIMATED)} "
        "animated assets against reviewed SHA-256 values"
    )


if __name__ == "__main__":
    main()
