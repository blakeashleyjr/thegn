#!/usr/bin/env python3
"""Static parity check: the mobile spike lockfile is a pruned copy of the root Cargo.lock."""

from __future__ import annotations

import argparse
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SPIKE = "thegn-mobile-spike-core"


def identity(package: dict) -> tuple[str, str, str | None]:
    """Cargo package identity. Path crates have no source."""
    return (package["name"], package["version"], package.get("source"))


def problems_for(root: dict, spike: dict) -> list[str]:
    root_packages = {identity(entry): entry for entry in root.get("package", [])}
    root_versions = {key[:2] for key in root_packages}
    problems: list[str] = []
    spike_entry: dict | None = None
    for package in spike.get("package", []):
        name, version = package["name"], package["version"]
        if name == SPIKE:
            spike_entry = package
            continue
        expected = root_packages.get(identity(package))
        if expected is None:
            if (name, version) in root_versions:
                problems.append(
                    f"{name} {version}: source differs from the root Cargo.lock"
                )
            else:
                problems.append(
                    f"{name} {version} is in the spike lock but not the root Cargo.lock; "
                    "regenerate it from the root lock"
                )
        # Path crates have no checksum, in either lock.
        elif package.get("checksum") != expected.get("checksum"):
            problems.append(
                f"{name} {version}: checksum differs from the root Cargo.lock"
            )
    if spike_entry is None:
        problems.append(f"{SPIKE} is missing from mobile/spike/core/Cargo.lock")
    # A lock that predates the thegn-client dependency can still be a subset of
    # the root lock, so the parity rule alone would not catch it (THE-4399).
    elif "thegn-client" not in {
        entry.split()[0] for entry in spike_entry.get("dependencies", [])
    }:
        problems.append(
            f"{SPIKE} does not depend on thegn-client in its lockfile; the lock is stale"
        )
    return problems


def load(path: str) -> dict:
    return tomllib.loads((ROOT / path).read_text(encoding="utf-8"))


def real_problems() -> list[str]:
    return problems_for(load("Cargo.lock"), load("mobile/spike/core/Cargo.lock"))


def package(name: str, version: str, checksum: str = "aa") -> dict:
    return {
        "name": name,
        "version": version,
        "source": "registry+https://github.com/rust-lang/crates.io-index",
        "checksum": checksum,
    }


def selftest() -> list[str]:
    client = {"name": "thegn-client", "version": "0.1.0"}
    entry = {
        "name": SPIKE,
        "version": "0.0.0",
        "dependencies": ["serde", "thegn-client"],
    }
    stale_entry = {**entry, "dependencies": ["serde"]}
    serde = package("serde", "1.0.0")
    root = {"package": [client, serde, package("root-only", "2.0.0")]}
    cases = (
        ("clean", [client, serde, entry], []),
        (
            "version_drift",
            [client, package("serde", "1.0.1"), entry],
            [
                "serde 1.0.1 is in the spike lock but not the root Cargo.lock; "
                "regenerate it from the root lock"
            ],
        ),
        (
            "extra_crate",
            [client, serde, package("spike-only", "3.0.0"), entry],
            [
                "spike-only 3.0.0 is in the spike lock but not the root Cargo.lock; "
                "regenerate it from the root lock"
            ],
        ),
        (
            "checksum_drift",
            [client, package("serde", "1.0.0", "bb"), entry],
            ["serde 1.0.0: checksum differs from the root Cargo.lock"],
        ),
        (
            "source_drift",
            [client, {**serde, "source": "git+https://example.invalid/serde"}, entry],
            ["serde 1.0.0: source differs from the root Cargo.lock"],
        ),
        (
            "stale_lock",
            [serde, stale_entry],
            [
                f"{SPIKE} does not depend on thegn-client in its lockfile; the lock is stale"
            ],
        ),
        (
            "missing_spike",
            [client, serde],
            [f"{SPIKE} is missing from mobile/spike/core/Cargo.lock"],
        ),
    )
    # One name/version from two sources. The git entry comes first, so an index
    # keyed on name/version alone would hide it.
    git_serde = {
        "name": "serde",
        "version": "1.0.0",
        "source": "git+https://example.invalid/serde",
    }
    two_sources = {"package": [client, git_serde, serde]}
    runs = [(name, root, packages, expected) for name, packages, expected in cases]
    runs += [
        (
            "additional_source",
            root,
            [client, git_serde, serde, entry],
            ["serde 1.0.0: source differs from the root Cargo.lock"],
        ),
        ("subset_registry_source", two_sources, [client, serde, entry], []),
        ("subset_git_source", two_sources, [client, git_serde, entry], []),
    ]
    problems: list[str] = []
    for name, root_lock, packages, expected in runs:
        actual = problems_for(root_lock, {"package": packages})
        if actual != expected:
            problems.append(f"selftest_{name}: expected {expected}, got {actual}")
    return problems + real_problems()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--selftest",
        action="store_true",
        help="check that representative lock mismatches fail",
    )
    args = parser.parse_args()
    problems = selftest() if args.selftest else real_problems()
    for problem in problems:
        print(f"ERROR: {problem}", file=sys.stderr)
    return 1 if problems else 0


if __name__ == "__main__":
    raise SystemExit(main())
