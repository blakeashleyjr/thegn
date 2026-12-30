#!/usr/bin/env python3
"""Generate config/config.toml.example from the fragments in config/example/.

The output is the byte-for-byte concatenation of config/example/NNN-<section>.toml
in name order. Edit the fragments, never the output, then run `just config-example`.
"""

import argparse
from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parents[1]
FRAGMENTS = ROOT / "config" / "example"
OUTPUT = ROOT / "config" / "config.toml.example"
NAME = re.compile(r"[0-9]{3}-[a-z0-9_]+\.toml")


class FragmentError(Exception):
    """The fragment directory cannot be rendered."""


def fragment_paths(directory: Path) -> list[Path]:
    """Return the fragments in output order, rejecting ambiguous names."""
    paths = sorted(directory.glob("*.toml"), key=lambda path: path.name)
    if not paths:
        raise FragmentError(f"no fragments in {directory}")
    for path in paths:
        if not NAME.fullmatch(path.name):
            raise FragmentError(f"{path.name}: fragment names must be NNN-<section>.toml")
    for first, second in zip(paths, paths[1:]):
        prefix = first.name[:3]
        if second.name[:3] == prefix:
            raise FragmentError(f"{first.name} and {second.name} share order prefix {prefix}")
    return paths


def render(directory: Path) -> bytes:
    """Concatenate the fragments without adding or translating any byte."""
    parts = []
    for path in fragment_paths(directory):
        data = path.read_bytes()
        if not data.endswith(b"\n"):
            raise FragmentError(f"{path.name}: fragment must end with a newline")
        parts.append(data)
    return b"".join(parts)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Generate config/config.toml.example from config/example/*.toml.")
    parser.add_argument("--check", action="store_true", help="fail if the output is stale instead of writing it")
    parser.add_argument("--fragments", type=Path, default=FRAGMENTS, help="fragment directory (for tests)")
    parser.add_argument("--output", type=Path, default=OUTPUT, help="generated file (for tests)")
    args = parser.parse_args(argv)

    try:
        rendered = render(args.fragments)
    except FragmentError as error:
        print(f"gen_config_example: {error}", file=sys.stderr)
        return 2

    current = args.output.read_bytes() if args.output.exists() else None
    if current == rendered:
        return 0
    if args.check:
        # "ERROR" is what the ratchet summaries grep for.
        print("ERROR: config/config.toml.example is stale; run `just config-example`", file=sys.stderr)
        return 1
    args.output.write_bytes(rendered)
    return 0


if __name__ == "__main__":
    sys.exit(main())
