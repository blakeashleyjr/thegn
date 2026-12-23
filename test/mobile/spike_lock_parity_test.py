#!/usr/bin/env python3
"""Static parity check: the mobile spike lockfile is a pruned copy of the root Cargo.lock."""

from __future__ import annotations

import argparse
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SPIKE = "thegn-mobile-spike-core"


def index(lock: dict) -> dict[tuple[str, str], dict]:
    return {
        (package["name"], package["version"]): package
        for package in lock.get("package", [])
    }


def problems_for(root: dict, spike: dict) -> list[str]:
    root_packages = index(root)
    problems: list[str] = []
    spike_entry: dict | None = None
    for (name, version), package in index(spike).items():
        if name == SPIKE:
            spike_entry = package
            continue
        expected = root_packages.get((name, version))
        if expected is None:
            problems.append(
                f"{name} {version} is in the spike lock but not the root Cargo.lock; "
                "regenerate it from the root lock"
            )
            continue
        # Path crates have neither field, in either lock.
        for field in ("source", "checksum"):
            if package.get(field) != expected.get(field):
                problems.append(
                    f"{name} {version}: {field} differs from the root Cargo.lock"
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
    problems: list[str] = []
    for name, packages, expected in cases:
        actual = problems_for(root, {"package": packages})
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
