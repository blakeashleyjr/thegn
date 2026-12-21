#!/usr/bin/env python3
"""Stage a deterministic portable Windows GUI + matching daemon ZIP."""

from __future__ import annotations

import argparse
import hashlib
import json
import stat
import zipfile
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
EPOCH = (1980, 1, 1, 0, 0, 0)


def _entry(name: str, content: bytes, mode: int) -> tuple[str, bytes, int]:
    return name, content, mode


def stage(
    gui: Path, daemon: Path, output: Path, version: str, *, root: Path = ROOT
) -> dict[str, object]:
    """Write a byte-reproducible ZIP and return its manifest."""
    inputs = [
        ("bin/thegn-gui.exe", gui),
        ("bin/thegn.exe", daemon),
        ("LICENSE-APACHE", root / "LICENSE-APACHE"),
        ("LICENSE-MIT", root / "LICENSE-MIT"),
        ("THIRD_PARTY_NOTICES.md", root / "THIRD_PARTY_NOTICES.md"),
        ("licenses/DejaVu", root / "gui" / "thegn-gfx" / "fonts" / "LICENSE-DejaVu"),
        ("licenses/TwemojiMozilla.md", root / "gui" / "thegn-gfx" / "fonts" / "LICENSE-Twemoji.md"),
        ("README.txt", root / "packaging" / "windows-gui-README.txt"),
    ]
    entries: list[tuple[str, bytes, int]] = []
    for name, path in inputs:
        if not path.is_file():
            raise FileNotFoundError(f"required Windows package input is missing: {path}")
        content = path.read_bytes()
        if not name.startswith("bin/"):
            # Text assets must not inherit core.autocrlf differences from the
            # checkout used to stage the package.
            content = content.replace(b"\r\n", b"\n").replace(b"\r", b"\n")
        entries.append(_entry(name, content, 0o755 if name.startswith("bin/") else 0o644))

    files = [
        {"path": name, "size": len(data), "sha256": hashlib.sha256(data).hexdigest()}
        for name, data, _ in sorted(entries)
    ]
    manifest: dict[str, object] = {
        "schema_version": 1,
        "version": version,
        "platform": "windows-x86_64",
        "files": files,
    }
    entries.append(
        _entry(
            "MANIFEST.json",
            (json.dumps(manifest, indent=2, sort_keys=True) + "\n").encode(),
            0o644,
        )
    )

    output.parent.mkdir(parents=True, exist_ok=True)
    # Store payload bytes verbatim. This avoids platform/zlib-version-specific
    # compressor output and makes the ZIP byte-identical across build hosts.
    with zipfile.ZipFile(
        output, "w", compression=zipfile.ZIP_STORED
    ) as archive:
        for name, content, mode in sorted(entries):
            info = zipfile.ZipInfo(name, EPOCH)
            info.compress_type = zipfile.ZIP_STORED
            info.create_system = 3
            info.external_attr = (stat.S_IFREG | mode) << 16
            info.flag_bits |= 0x800
            archive.writestr(
                info, content, compress_type=zipfile.ZIP_STORED
            )
    return manifest


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--gui", type=Path, required=True, help="Windows thegn-gui.exe")
    parser.add_argument("--daemon", type=Path, required=True, help="matching Windows thegn.exe")
    parser.add_argument("--output", type=Path, required=True, help="output ZIP path")
    parser.add_argument("--version", required=True)
    args = parser.parse_args()
    manifest = stage(args.gui, args.daemon, args.output, args.version)
    print(f"staged {args.output} ({len(manifest['files'])} payload files)")


if __name__ == "__main__":
    main()
