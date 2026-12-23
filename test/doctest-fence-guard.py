#!/usr/bin/env python3
"""Reject doc-comment code fences that `cargo test --doc` would compile (THE-4332).

`just ci` does not run `test-doc`, so a compiled doctest would go unchecked
locally. `no_run` and `compile_fail` are rejected too: rustdoc compiles both.
Unknown tags are rejected as well, so a new one has to be considered here.

Known limits: only `///` and `//!` line comments are scanned, and only fences
that start the comment text. Not covered: `#[doc = ...]`, `/** */` and `/*! */`
blocks, fences on a list-marker or blockquote line, and indented code blocks.
"""

from pathlib import Path
import re
import sys


ALLOWED = {"text", "ignore", "sh", "bash", "toml", "json"}
# `////` is an ordinary comment, not a doc comment.
DOC_LINE = re.compile(r"^\s*//[/!](?!/)\s?(.*)$")
# A backtick fence cannot have backticks in its info string (that is inline code).
FENCE = re.compile(r"^\s*(`{3,}(?!.*`)|~{3,})\s*(.*?)\s*$")


def compiled(info: str) -> bool:
    """Whether rustdoc might compile a fence with this info string."""
    tokens = [token for token in re.split(r"[,\s]+", info.lower()) if token]
    if "ignore" in tokens:
        return False
    # Every tag must be allowed: rustdoc still compiles `rust,text`.
    return not tokens or any(token not in ALLOWED for token in tokens)


def violations(source: str, path: str) -> list[str]:
    found = []
    open_fence: str | None = None
    for lineno, line in enumerate(source.splitlines(), 1):
        doc = DOC_LINE.match(line)
        if doc is None:
            open_fence = None
            continue
        fence = FENCE.match(doc.group(1))
        if fence is None:
            continue
        marker, info = fence.groups()
        if open_fence is not None:
            if marker.startswith(open_fence) and not info:
                open_fence = None
            continue
        open_fence = marker
        if compiled(info):
            found.append(
                f"{path}:{lineno}: {marker}{info or '(no info string = Rust)'}"
            )
    return found


def scan(root: Path) -> list[str]:
    found = []
    for path in sorted(root.rglob("*.rs")):
        if "target" not in path.parts:
            found.extend(violations(path.read_text(encoding="utf-8"), str(path)))
    return found


def self_test() -> bool:
    cases = [
        ("rust fence", "/// ```rust\n/// let x = 1;\n/// ```\nfn f() {}\n", 1),
        ("bare fence", "//! ```\n//! assert!(true);\n//! ```\n", 1),
        ("text fence", "/// ```text\n/// a -> b\n/// ```\n", 0),
        ("ignored rust fence", "/// ```rust,ignore\n/// x\n/// ```\n", 0),
        ("rust,text is still compiled", "/// ```rust,text\n/// x\n/// ```\n", 1),
        ("normal comment", "// ```rust\n// let x = 1;\n// ```\n", 0),
        ("quadruple slash", "//// ```rust\n", 0),
        ("no_run is compiled", "/// ```no_run\n/// x\n/// ```\n", 1),
        ("compile_fail is compiled", "/// ```compile_fail\n/// x\n/// ```\n", 1),
        (
            "a closer is not an opener",
            "/// ```text\n/// a\n/// ```\n/// ```text\n/// b\n/// ```\n",
            0,
        ),
        ("fence inside a block", "/// ```text\n/// ```rust\n/// ```\n", 0),
        ("block ends at the item", "/// ```text\nfn f() {}\n/// ```rust\n", 1),
        ("tilde fence", "/// ~~~\n/// x\n/// ~~~\n", 1),
        ("inline code", "/// ```x```\n", 0),
    ]
    ok = True
    for name, source, expected in cases:
        actual = violations(source, "fixture.rs")
        if len(actual) != expected:
            print(f"  {name}: expected {expected} violation(s), got {actual}")
            ok = False
    return ok


def main() -> int:
    if sys.argv[1:] == ["--self-test"]:
        if not self_test():
            print("ERROR: doctest-fence-guard self-test failed")
            return 1
        print("doctest-fence-guard self-test passed")
        return 0

    found = scan(Path("crates"))
    if found:
        print(
            "ERROR: doctest-fence-guard: doc comment code fence(s) that "
            "`cargo test --doc` would compile:",
            *(f"  {violation}" for violation in found),
            "`just ci` no longer runs `test-doc`. Tag the fence "
            "text/ignore/sh/bash/toml/json,",
            "or re-add `test-doc` to the `ci` recipe in justfile and delete this guard.",
            sep="\n",
            file=sys.stderr,
        )
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
