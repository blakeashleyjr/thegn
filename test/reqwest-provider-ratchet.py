#!/usr/bin/env python3
"""Require ring provider setup immediately before every reqwest client build."""

from pathlib import Path
import sys


patterns = (
    "reqwest::Client::builder()",
    "reqwest::Client::new()",
    "reqwest::blocking::Client::builder()",
    "reqwest::blocking::Client::new()",
    "reqwest::get(",
    "reqwest::blocking::get(",
)
alias_builder_files = {
    Path("crates/thegn-svc/src/http.rs"),
    Path("crates/thegn-svc/src/issue/http.rs"),
    Path("crates/thegn-svc/src/issue/kaneo_auth.rs"),
}
errors = []

for path in Path("crates").rglob("*.rs"):
    lines = path.read_text().splitlines()
    for index, line in enumerate(lines):
        if line.lstrip().startswith("//"):
            continue
        construction = any(pattern in line for pattern in patterns)
        if path in alias_builder_files and "Client::builder()" in line:
            construction = True
        provider_setup_nearby = any(
            "install_ring_crypto_provider();" in prior_line
            for prior_line in lines[max(0, index - 10) : index]
        )
        if construction and not provider_setup_nearby:
            errors.append(f"{path}:{index + 1}: reqwest construction lacks preceding provider setup")

if errors:
    print("\n".join(f"ERROR: {error}" for error in errors), file=sys.stderr)
    raise SystemExit(1)

print("reqwest provider ratchet: clean")
