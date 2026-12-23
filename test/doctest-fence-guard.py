#!/usr/bin/env python3
"""Reject doc-comment code fences that `cargo test --doc` would compile (THE-4332).

`just ci` does not run `test-doc`, so a compiled doctest would go unchecked by
that recipe. The guard scans Rust line doc comments, including Markdown fences
inside blockquotes and list items. `no_run` and `compile_fail` remain allowed
because they are explicit rustdoc fence modes. Unknown tags are rejected so
new modes have to be considered here.
"""

from pathlib import Path
import re
import sys


ALLOWED = {"text", "ignore", "sh", "bash", "toml", "json", "no_run", "compile_fail"}
# A backtick fence cannot have backticks in its info string (that is inline code).
FENCE = re.compile(r"^\s*(`{3,}(?!.*`)|~{3,})\s*(.*?)\s*$")
DOC_PREFIX = re.compile(r"^(\s*//[/!])(?!/)(.*)$")


def doc_comment_texts(source: str):
    """Yield (line number, text) for actual Rust `///` and `//!` comments."""
    block_depth = 0
    raw_end: str | None = None
    in_string = False

    for lineno, line in enumerate(source.splitlines(), 1):
        in_code = block_depth == 0 and raw_end is None and not in_string
        prefix = DOC_PREFIX.match(line) if in_code else None
        if prefix is not None:
            yield lineno, prefix.group(2)
            continue

        index = 0
        while index < len(line):
            if raw_end is not None:
                end = line.find(raw_end, index)
                if end < 0:
                    break
                index = end + len(raw_end)
                raw_end = None
                continue
            if in_string:
                if line[index] == "\\":
                    index += 2
                elif line[index] == '"':
                    in_string = False
                    index += 1
                else:
                    index += 1
                continue
            if block_depth:
                if line.startswith("/*", index):
                    block_depth += 1
                    index += 2
                elif line.startswith("*/", index):
                    block_depth -= 1
                    index += 2
                else:
                    index += 1
                continue
            if line.startswith("//", index):
                break
            if line.startswith("/*", index):
                block_depth = 1
                index += 2
                continue

            raw_start = re.match(r'(?:br|r)(#*)"', line[index:])
            if raw_start is not None:
                raw_end = '"' + raw_start.group(1)
                index += raw_start.end()
                continue
            if line[index] == '"' or line.startswith('b"', index):
                in_string = True
                index += 2 if line.startswith('b"', index) else 1
                continue
            if line[index] == "'":
                # Character literals cannot span lines; lifetimes have no closing quote.
                close = index + 1
                escaped = False
                while close < len(line):
                    if line[close] == "'" and not escaped:
                        index = close + 1
                        break
                    if line[close] == "\\" and not escaped:
                        escaped = True
                    else:
                        escaped = False
                    close += 1
                else:
                    index += 1
                continue
            index += 1


def markdown_content(text: str) -> str:
    """Remove Markdown blockquote/list containers before matching a fence."""
    content = text
    while True:
        stripped = content.lstrip()
        if stripped.startswith(">"):
            content = stripped[1:].lstrip()
            continue
        container = re.match(r"(?:[-+*]|\d+[.)])(?:\s+|$)(.*)$", stripped)
        if container is not None:
            content = container.group(1)
            continue
        return content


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
    previous_line = 0
    for lineno, text in doc_comment_texts(source):
        if lineno != previous_line + 1:
            open_fence = None
        previous_line = lineno
        fence = FENCE.match(markdown_content(text))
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
        ("no_run is allowed", "/// ```no_run\n/// x\n/// ```\n", 0),
        ("compile_fail is allowed", "/// ```compile_fail\n/// x\n/// ```\n", 0),
        ("normal comment", "// ```rust\n// let x = 1;\n// ```\n", 0),
        ("quadruple slash", "//// ```rust\n", 0),
        ("blockquote fence", "/// > ~~~rust\n/// > assert!(true);\n/// > ~~~\nfn f() {}\n", 1),
        ("list fence", "/// - ~~~rust\n///   assert!(true);\n///   ~~~\nfn f() {}\n", 1),
        ("normal block comment", "/*\n/// ~~~rust\n/// ~~~\n*/\n", 0),
        ("multiline raw string", 'let s = r#"\n/// ~~~rust\n/// ~~~\n"#;\n', 0),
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
            "`just ci` does not run `test-doc`. Tag the fence "
            "text/ignore/sh/bash/toml/json/no_run/compile_fail,",
            "or re-add `test-doc` to the `ci` recipe in justfile and delete this guard.",
            sep="\n",
            file=sys.stderr,
        )
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
