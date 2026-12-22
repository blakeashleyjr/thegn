#!/usr/bin/env python3
"""Keep the lint formatting gate cache-proof."""

import re
import sys
from pathlib import Path


def main() -> int:
    root = Path(__file__).resolve().parent.parent
    justfile = (root / "justfile").read_text(encoding="utf-8")
    lint = re.search(r"(?ms)^lint:.*?(?=^[^ \t#]|\Z)", justfile)
    if lint is None:
        print("ERROR: treefmt-cache-guard: justfile lint recipe is missing", file=sys.stderr)
        return 1

    invocations = re.findall(r"(?m)^\s+treefmt\s+([^\n]+)$", lint.group(0))
    if len(invocations) != 1:
        print(
            "ERROR: treefmt-cache-guard: lint must have exactly one treefmt invocation",
            file=sys.stderr,
        )
        return 1

    args = invocations[0].split()
    if "--ci" not in args and "--no-cache" not in args:
        print(
            "ERROR: treefmt-cache-guard: lint treefmt invocation must bypass the cache",
            file=sys.stderr,
        )
        return 1

    print("treefmt-cache-guard: clean")
    return 0


if __name__ == "__main__":
    sys.exit(main())
