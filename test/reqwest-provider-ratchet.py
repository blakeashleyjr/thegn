#!/usr/bin/env python3
"""Require reqwest client construction to use the shared TLS builders."""

from pathlib import Path
import re
import sys


allowed = Path("crates/thegn-svc/src/lib.rs")
errors = []
comment = re.compile(r"//[^\n]*|/\*.*?\*/", re.DOTALL)
direct_construction = re.compile(
    r"\breqwest\s*::\s*(?:blocking\s*::\s*)?"
    r"(?:Client\s*::\s*(?:builder|new|default)|ClientBuilder\s*::\s*default)\s*\("
    r"|\breqwest\s*::\s*(?:blocking\s*::\s*)?get\s*\("
)

for path in Path("crates").rglob("*.rs"):
    source = comment.sub("", path.read_text())
    if path == allowed:
        expected = (
            "reqwest::Client::builder()",
            "reqwest::blocking::Client::builder()",
        )
        for construction in expected:
            if source.count(construction) != 1:
                errors.append(f"{path}: expected one shared construction site: {construction}")
            source = source.replace(construction, "")
        unqualified = re.compile(
            r"(?<![\w:])(?:Client\s*::\s*(?:builder|new|default)"
            r"|ClientBuilder\s*::\s*default)\s*\("
        )
        if direct_construction.search(source) or unqualified.search(source):
            errors.append(f"{path}: unexpected reqwest client construction outside shared builders")
        continue

    aliases = {"Client", "ClientBuilder"}
    for imported in re.finditer(r"use\s+reqwest\s*::\s*(?:blocking\s*::\s*)?\{([^}]+)\}", source):
        for item in imported.group(1).split(","):
            match = re.fullmatch(
                r"\s*(?:blocking\s*::\s*)?(Client|ClientBuilder)"
                r"(?:\s+as\s+(\w+))?\s*",
                item,
            )
            if match:
                aliases.add(match.group(2) or match.group(1))
    for imported in re.finditer(
        r"use\s+reqwest\s*::\s*(?:blocking\s*::\s*)?(Client|ClientBuilder)"
        r"(?:\s+as\s+(\w+))?\s*;",
        source,
    ):
        aliases.add(imported.group(2) or imported.group(1))

    patterns = [direct_construction]
    for alias in aliases:
        methods = r"(?:builder|new|default)" if alias != "ClientBuilder" else "default"
        patterns.append(re.compile(rf"(?<![\w:]){re.escape(alias)}\s*::\s*{methods}\s*\("))

    for pattern in patterns:
        match = pattern.search(source)
        if match:
            line = source.count("\n", 0, match.start()) + 1
            errors.append(f"{path}:{line}: use the shared reqwest client builder")
            break

if errors:
    print("\n".join(f"ERROR: {error}" for error in errors), file=sys.stderr)
    raise SystemExit(1)

print("reqwest provider ratchet: clean")
