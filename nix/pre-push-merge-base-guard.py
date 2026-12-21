#!/usr/bin/env python3
"""Refuse branch pushes that have no history in common with origin/main.

Run as a Git pre-push hook before prek so all updates arrive on stdin. If the
origin/main comparison ref is unavailable, the named override is required.
"""

from __future__ import annotations

import os
import re
import subprocess
import sys
from collections.abc import Mapping
from typing import NamedTuple, TextIO


OVERRIDE_ENV = "THEGN_ALLOW_UNRELATED_PUSH"
ZERO = re.compile(r"^0+$")


class Update(NamedTuple):
    local_ref: str
    local_sha: str
    remote_ref: str


def collect_updates(stdin_text: str, env: Mapping[str, str]) -> list[Update]:
    """Read Git's pre-push protocol, or the single update exposed by prek."""

    lines = [line for line in stdin_text.splitlines() if line.strip()]
    if lines:
        updates = []
        for line in lines:
            fields = line.split()
            if len(fields) != 4:
                raise ValueError(f"malformed pre-push update: {line!r}")
            local_ref, local_sha, remote_ref, _remote_sha = fields
            updates.append(Update(local_ref, local_sha, remote_ref))
        return updates

    local_sha = env.get("PRE_COMMIT_TO_REF", "")
    if local_sha:
        return [
            Update(
                env.get("PRE_COMMIT_LOCAL_BRANCH") or "?",
                local_sha,
                env.get("PRE_COMMIT_REMOTE_BRANCH") or "",
            )
        ]
    return []


def git(*args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["git", *args], text=True, capture_output=True, check=False, timeout=10
    )


def main_ref() -> str | None:
    result = git("rev-parse", "--verify", "--quiet", "refs/remotes/origin/main^{commit}")
    return result.stdout.strip() if result.returncode == 0 else None


def is_exempt(update: Update) -> bool:
    return (
        bool(ZERO.fullmatch(update.local_sha))
        or update.remote_ref.startswith("refs/tags/")
    )


def is_commit(sha: str) -> bool:
    result = git("cat-file", "-t", sha)
    if result.returncode != 0:
        raise RuntimeError(result.stderr.strip() or f"git cat-file failed for {sha}")
    return result.stdout.strip() == "commit"


def has_merge_base(sha: str, base: str) -> bool:
    result = git("merge-base", sha, base)
    if result.returncode == 0:
        return True
    if result.returncode == 1 and not result.stdout.strip():
        return False
    detail = result.stderr.strip() or f"git merge-base exited {result.returncode}"
    raise RuntimeError(detail)


def main(stdin: TextIO = sys.stdin, env: Mapping[str, str] = os.environ) -> int:
    if "--self-test" in sys.argv[1:]:
        return self_test()
    if env.get(OVERRIDE_ENV) == "1":
        print(f"thegn pre-push: {OVERRIDE_ENV}=1; allowing unrelated history", file=sys.stderr)
        return 0

    try:
        updates = collect_updates(stdin.read(), env)
        branches = []
        for update in updates:
            if is_exempt(update) or not is_commit(update.local_sha):
                continue
            branches.append(update)
        if not branches:
            return 0

        base = main_ref()
        if base is None:
            for update in branches:
                ref = update.remote_ref or update.local_ref
                print(
                    f"thegn pre-push: refusing {ref}: cannot verify history because "
                    "origin/main is unavailable.",
                    file=sys.stderr,
                )
            print(f"Set {OVERRIDE_ENV}=1 to push it on purpose.", file=sys.stderr)
            return 1

        offending = []
        for update in branches:
            if not has_merge_base(update.local_sha, base):
                ref = update.remote_ref or update.local_ref
                offending.append((ref, update.local_sha[:12]))
        if not offending:
            return 0
        for ref, short_sha in offending:
            print(
                f"thegn pre-push: refusing {ref} ({short_sha}): "
                "it shares no history with origin/main.",
                file=sys.stderr,
            )
        print(f"Set {OVERRIDE_ENV}=1 to push it on purpose.", file=sys.stderr)
        return 1
    except (OSError, subprocess.SubprocessError, RuntimeError, ValueError) as error:
        print(f"thegn pre-push: merge-base check failed: {error}", file=sys.stderr)
        return 1


def self_test() -> int:
    assert collect_updates(
        "refs/heads/main " + "0" * 40 + " refs/heads/main " + "a" * 40 + "\n", {}
    ) == [Update("refs/heads/main", "0" * 40, "refs/heads/main")]
    assert collect_updates(
        "refs/tags/v1 " + "a" * 40 + " refs/tags/v1 " + "0" * 40 + "\n", {}
    ) == [Update("refs/tags/v1", "a" * 40, "refs/tags/v1")]
    try:
        collect_updates("malformed\n", {})
    except ValueError:
        pass
    else:
        raise AssertionError("malformed pre-push input was accepted")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
