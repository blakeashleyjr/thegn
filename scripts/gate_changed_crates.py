#!/usr/bin/env python3
"""Print the nextest filterset `just gate-fast` runs for a diff against `base`.

Changes confined to workspace crates select those crates and their reverse
dependencies, plus the ratchet and contract tests. Any change outside
`crates/<member>/` selects every test: crate sources pull docs, OpenSpec and
config files in through `include_str!`, so none of those is safe to narrow.

The diff covers commits since the merge base, the working tree and untracked
files, so an autofix round can run the gate before committing.

Run `python3 -B scripts/gate_changed_crates.py <base>`; `--self-test` checks
the pure parts without calling git or cargo.
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
ALWAYS = "test(/ratchet/) | binary(/plugin_api_wire|control_schema/)"
EVERYTHING = "all()"


def members_from_metadata(meta: dict, root: Path) -> dict[str, str]:
    """Map each repo-relative workspace member directory to its package name."""
    ids = set(meta["workspace_members"])
    return {
        Path(package["manifest_path"]).parent.relative_to(root).as_posix(): package[
            "name"
        ]
        for package in meta["packages"]
        if package["id"] in ids
    }


def filter_for(changed: list[str], members: dict[str, str]) -> str:
    """Return the nextest filterset for the changed repo-relative paths."""
    names: set[str] = set()
    for path in changed:
        parts = path.split("/")
        if parts[0] != "crates":
            return EVERYTHING
        name = members.get("/".join(parts[:2]))
        if name is None:
            return EVERYTHING
        names.add(name)
    return " | ".join([f"rdeps(={name})" for name in sorted(names)] + [ALWAYS])


def run(command: list[str]) -> str:
    """Run `command` at the repo root and return stdout; exit 2 if it fails."""
    try:
        result = subprocess.run(
            command, cwd=ROOT, stdout=subprocess.PIPE, text=True, check=False
        )
    except OSError as error:
        print(f"gate_changed_crates: {command[0]}: {error}", file=sys.stderr)
        raise SystemExit(2) from error
    if result.returncode != 0:
        print(
            f"gate_changed_crates: `{' '.join(command)}` failed "
            f"(exit {result.returncode})",
            file=sys.stderr,
        )
        raise SystemExit(2)
    return result.stdout


def changed_paths(base: str) -> list[str]:
    """Paths changed since the merge base with `base`, including uncommitted ones.

    `--no-renames` keeps the old path of a move, so a file leaving `crates/`
    (or a crate) is still seen.
    """
    diff = ["git", "diff", "--name-only", "--no-renames", "-z"]
    output = (
        run(diff + [f"{base}...HEAD", "--"])
        + run(diff + ["HEAD", "--"])
        + run(["git", "ls-files", "--others", "--exclude-standard", "-z"])
    )
    return sorted({path for path in output.split("\0") if path})


def self_test() -> int:
    members = {"crates/thegn-core": "thegn-core", "crates/thegn-host": "thegn-host"}
    core = "crates/thegn-core/src/lib.rs"
    host = "crates/thegn-host/src/main.rs"
    only_core = f"rdeps(=thegn-core) | {ALWAYS}"
    both = f"rdeps(=thegn-core) | rdeps(=thegn-host) | {ALWAYS}"
    metadata = {
        "workspace_members": ["member-id"],
        "packages": [
            {
                "id": "member-id",
                "name": "thegn-core",
                "manifest_path": "/fake/repo/crates/thegn-core/Cargo.toml",
            },
            {
                "id": "other-id",
                "name": "termwiz",
                "manifest_path": "/fake/repo/vendor/termwiz/Cargo.toml",
            },
        ],
    }
    cases = [
        ("core_only", filter_for([core], members), only_core),
        ("two_crates_sorted", filter_for([host, core, core], members), both),
        ("docs_only", filter_for(["docs/just-recipes.md"], members), EVERYTHING),
        ("cargo_lock", filter_for(["Cargo.lock"], members), EVERYTHING),
        ("cargo_toml", filter_for(["Cargo.toml"], members), EVERYTHING),
        ("nextest_config", filter_for([".config/nextest.toml"], members), EVERYTHING),
        ("test_dir", filter_for(["test/x.py"], members), EVERYTHING),
        (
            "unknown_crate_dir",
            filter_for(["crates/gtui-app/src/main.rs"], members),
            EVERYTHING,
        ),
        (
            "mixed_crate_and_root",
            filter_for([core, "Cargo.lock"], members),
            EVERYTHING,
        ),
        ("empty", filter_for([], members), ALWAYS),
        # THE-4732: a fold must never narrow away the control wire snapshot.
        (
            "control_schema_always_runs",
            "binary(/plugin_api_wire|control_schema/)" in filter_for([], members),
            True,
        ),
        (
            "metadata_mapping",
            members_from_metadata(metadata, Path("/fake/repo")),
            {"crates/thegn-core": "thegn-core"},
        ),
    ]
    for name, actual, expected in cases:
        if actual != expected:
            print(
                f"FAIL {name}: expected {expected!r}, got {actual!r}", file=sys.stderr
            )
            return 1
    print(f"OK: {len(cases)} gate-changed-crates self-tests")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("base", nargs="?", help="git ref to diff against")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        return self_test()
    if not args.base:
        parser.error("a base ref is required")
    verify = subprocess.run(
        ["git", "rev-parse", "--verify", "--quiet", f"{args.base}^{{commit}}"],
        cwd=ROOT,
        stdout=subprocess.DEVNULL,
        check=False,
    )
    if verify.returncode != 0:
        print(f"gate_changed_crates: base ref not found: {args.base}", file=sys.stderr)
        return 2
    metadata = json.loads(
        run(["cargo", "metadata", "--no-deps", "--format-version", "1", "--locked"])
    )
    print(filter_for(changed_paths(args.base), members_from_metadata(metadata, ROOT)))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
