#!/usr/bin/env python3
"""Keep Nix and release package identity and license metadata in sync with Cargo."""

from __future__ import annotations

import argparse
import json
import posixpath
import re
import sys
import tempfile
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SPDX_TO_NIX = {"MIT": "mit", "Apache-2.0": "asl20"}
LICENSE_FILES = {"LICENSE-MIT", "LICENSE-APACHE"}
RAW_STRING = re.compile(r'(?:br|r)(#*)"')
# A char literal, never a lifetime: exactly one (possibly escaped) char, then `'`.
CHAR_LITERAL = re.compile(r"'(?:\\(?:u\{[0-9a-fA-F_]+\}|x[0-9a-fA-F]{2}|.)|[^\\'\n])'")
ATTRIBUTE = re.compile(r"#(!?)\s*\[")
# What a test attribute may gate. Fields, arms and expressions are left out: their end
# is not found reliably, so their includes count as shipped.
ITEM_START = re.compile(
    r"\s*(?:\{|(?:pub(?:\s*\([^)]*\))?\s+)?"
    r"(?:(?:const|static|fn|async|unsafe|extern|mod|use|impl|struct|enum|union|trait|type|let)\b"
    r"|(?:macro_rules|thread_local)\s*!))"
)
MODULE = re.compile(
    r"(?P<attributes>(?:#\[[^\]]*\]\s*)*)"
    r"(?:pub(?:\([^)]*\))?\s+)?\bmod\s+(?P<name>\w+)\s*(?P<end>[;{])"
)
RUST_INCLUDE = re.compile(r"\binclude\s*!\s*[\(\[\{]")
PATH_ATTRIBUTE = re.compile(r'\bpath\s*=\s*"([^"]+)"')
DIRECT_PATH_ATTRIBUTE = re.compile(r"#\[\s*path\s*=")
# Package roots that cargo or nix uses without a Rust `include_*!`. Every other root
# must be included by shipped code, or it only churns the package hash.
NON_INCLUDE_ROOTS = {
    ".cargo",
    "Cargo.lock",
    "Cargo.toml",
    "LICENSE-APACHE",
    "LICENSE-MIT",
    "crates",
    "nix/batteries.nix",
    "vendor/alacritty_terminal",
    "vendor/termwiz",
}
RELEASE_TEMPLATES = {
    "nfpm.yaml.tmpl": ("packaging/nfpm.yaml.tmpl", "@@VERSION@@", "MIT OR Apache-2.0"),
    "scoop/thegn.json.tmpl": ("packaging/scoop/thegn.json.tmpl", "@@VERSION@@", "MIT OR Apache-2.0"),
    "winget/thegn.yaml.tmpl": ("packaging/winget/thegn.yaml.tmpl", "@@VERSION@@", "MIT OR Apache-2.0"),
    "homebrew/thegn.rb.tmpl": ("packaging/homebrew/thegn.rb.tmpl", "@@VERSION@@", 'any_of: ["MIT", "Apache-2.0"]'),
    "aur/PKGBUILD.tmpl": ("packaging/aur/PKGBUILD.tmpl", "@@PKGVER@@", "('MIT' 'Apache-2.0')"),
}
PACKAGE_TOPOLOGY = {
    "default": ("defaultPkg", "adjacent `thegn-musl`"),
    "thegn": ("defaultPkg", "adjacent `thegn-musl`"),
    "thegn-nobridge": ("thegn", "no bridge"),
    "batteries": ("batteries", "no bridge"),
    "dev": ("thegnDev", "THEGN_BRIDGE_BINARY"),
    "thegn-dev": ("thegnDev", "THEGN_BRIDGE_BINARY"),
    "thegn-musl": ("thegnMusl", "the bridge itself"),
}


def block_after(source: str, marker: str) -> str | None:
    """Return the brace-delimited expression immediately following marker."""
    start = source.find(marker)
    if start < 0:
        return None
    opening = source.find("{", start + len(marker))
    if opening < 0:
        return None
    depth = 0
    for index in range(opening, len(source)):
        if source[index] == "{":
            depth += 1
        elif source[index] == "}":
            depth -= 1
            if depth == 0:
                return source[opening + 1 : index]
    return None


def mask_rust_comments_and_strings(source: str) -> str:
    """Replace Rust comments, string and char literals with spaces, preserving offsets."""
    masked = list(source)
    index = 0
    while index < len(source):
        if source.startswith("//", index):
            end = source.find("\n", index)
            end = len(source) if end < 0 else end
        elif source.startswith("/*", index):
            depth = 1
            end = index + 2
            while end < len(source) and depth:
                if source.startswith("/*", end):
                    depth += 1
                    end += 2
                elif source.startswith("*/", end):
                    depth -= 1
                    end += 2
                else:
                    end += 1
        else:
            raw = RAW_STRING.match(source, index)
            if raw:
                terminator = '"' + raw.group(1)
                found = source.find(terminator, raw.end())
                end = len(source) if found < 0 else found + len(terminator)
            elif source.startswith('b"', index) or source[index] == '"':
                quote = index + 1 if source.startswith('b"', index) else index
                end = quote + 1
                escaped = False
                while end < len(source):
                    char = source[end]
                    end += 1
                    if escaped:
                        escaped = False
                    elif char == "\\":
                        escaped = True
                    elif char == '"':
                        break
            elif char_literal := CHAR_LITERAL.match(source, index):
                # `'"'` must not open a string, nor `'{'` a block.
                end = char_literal.end()
            else:
                index += 1
                continue
        for position in range(index, end):
            if masked[position] != "\n":
                masked[position] = " "
        index = end
    return "".join(masked)


def strip_rust_comments(source: str) -> str:
    """Remove Rust comments while leaving literals available to expression parsing."""
    masked = list(source)
    index = 0
    while index < len(source):
        if source.startswith("//", index):
            end = source.find("\n", index)
            end = len(source) if end < 0 else end
        elif source.startswith("/*", index):
            depth = 1
            end = index + 2
            while end < len(source) and depth:
                if source.startswith("/*", end):
                    depth += 1
                    end += 2
                elif source.startswith("*/", end):
                    depth -= 1
                    end += 2
                else:
                    end += 1
        else:
            raw = RAW_STRING.match(source, index)
            if raw:
                terminator = '"' + raw.group(1)
                found = source.find(terminator, raw.end())
                index = len(source) if found < 0 else found + len(terminator)
                continue
            if source.startswith('b"', index) or source[index] == '"':
                quote = index + 1 if source.startswith('b"', index) else index
                end = quote + 1
                escaped = False
                while end < len(source):
                    char = source[end]
                    end += 1
                    if escaped:
                        escaped = False
                    elif char == "\\":
                        escaped = True
                    elif char == '"':
                        break
                index = end
                continue
            index += 1
            continue
        for position in range(index, end):
            if masked[position] != "\n":
                masked[position] = " "
        index = end
    return "".join(masked)


def rust_macro_arguments(source: str, macro_match: re.Match[str]) -> str | None:
    """Return the contents of a balanced Rust macro delimiter after its bang."""
    pairs = {"(": ")", "[": "]", "{": "}"}
    opening = macro_match.group(1)
    stack = [pairs[opening]]
    start = macro_match.end()
    index = start
    while index < len(source):
        if source.startswith("//", index):
            end = source.find("\n", index)
            index = len(source) if end < 0 else end
            continue
        if source.startswith("/*", index):
            depth = 1
            index += 2
            while index < len(source) and depth:
                if source.startswith("/*", index):
                    depth += 1
                    index += 2
                elif source.startswith("*/", index):
                    depth -= 1
                    index += 2
                else:
                    index += 1
            continue
        raw = RAW_STRING.match(source, index)
        if raw:
            terminator = '"' + raw.group(1)
            found = source.find(terminator, raw.end())
            index = len(source) if found < 0 else found + len(terminator)
            continue
        if source.startswith('b"', index) or source[index] == '"':
            quote = index + 1 if source.startswith('b"', index) else index
            index = quote + 1
            escaped = False
            while index < len(source):
                char = source[index]
                index += 1
                if escaped:
                    escaped = False
                elif char == "\\":
                    escaped = True
                elif char == '"':
                    break
            continue
        char = source[index]
        if char in pairs:
            stack.append(pairs[char])
        elif char in ")]}":
            if not stack or char != stack.pop():
                return None
            if not stack:
                return source[start:index]
        index += 1
    return None


def rust_string_literals(expression: str) -> list[str] | None:
    """Decode ordinary Rust string literals in a deliberately small expression."""
    values = re.findall(r'"((?:[^"\\]|\\.)*)"', expression)
    if not values:
        return None
    decoded: list[str] = []
    for value in values:
        try:
            decoded.append(json.loads(f'"{value}"'))
        except json.JSONDecodeError:
            return None
    return decoded


def manifest_dir_for(source_path: str) -> str | None:
    parts = source_path.split("/")
    if len(parts) >= 3 and parts[0] in {"crates", "vendor"}:
        return "/".join(parts[:2])
    return None


def nix_string_list(source: str, name: str) -> set[str] | None:
    """Return the quoted entries of `name = [ ... ];`, or None when it is missing."""
    found = re.search(rf"\b{name}\s*=\s*\[(.*?)\];", source, re.DOTALL)
    return set(re.findall(r'"([^"]+)"', found.group(1))) if found else None


def under_any(target: str, roots: set[str]) -> bool:
    return any(target == item or target.startswith(item + "/") for item in roots)


def end_of(code: str, start: int) -> int | None:
    """Return where the item or block starting at `start` ends in masked code."""
    depth = 0
    for token in re.compile(r"[()\[\]{};]").finditer(code, start):
        char = token.group()
        if char in "([{":
            depth += 1
        elif char in ")]}":
            depth -= 1
            if depth < 0:
                return token.start()
            if depth == 0 and char == "}":
                return token.end()
        elif depth == 0:
            return token.end()
    return None


def implies_test(predicate: str) -> bool:
    """Whether a `cfg` predicate can only hold under `cfg(test)`."""
    predicate = predicate.strip()
    if predicate == "test":
        return True
    group = re.fullmatch(r"(all|any)\s*\((.*)\)", predicate, re.DOTALL)
    if group is None:
        return False
    children: list[str] = []
    depth = 0
    child = ""
    for char in group.group(2):
        depth += {"(": 1, ")": -1}.get(char, 0)
        if char == "," and depth == 0:
            children.append(child)
            child = ""
        else:
            child += char
    children.append(child)
    results = [implies_test(item) for item in children if item.strip()]
    if group.group(1) == "all":
        return any(results)
    return bool(results) and all(results)


def attribute_end(code: str, opening: int) -> int | None:
    """Return the offset after the `]` closing the attribute whose `[` is at `opening`."""
    depth = 0
    for token in re.compile(r"[\[\]]").finditer(code, opening):
        depth += 1 if token.group() == "[" else -1
        if depth == 0:
            return token.end()
    return None


def test_spans(code: str) -> list[tuple[int, int]]:
    """Return the offsets of the items only `cfg(test)` compiles, in masked code."""
    spans: list[tuple[int, int]] = []
    for attribute in ATTRIBUTE.finditer(code):
        end = attribute_end(code, attribute.end() - 1)
        if end is None:
            continue
        body = code[attribute.end() : end - 1].strip()
        cfg = re.fullmatch(r"cfg\s*\((.*)\)", body, re.DOTALL)
        if cfg:
            if not implies_test(cfg.group(1)):
                continue
        elif not re.fullmatch(r"(?:\w+::)*test\b\s*(?:\(.*\))?", body, re.DOTALL):
            continue
        if attribute.group(1):
            # `#![cfg(test)]` outside any block gates the whole file.
            before = code[: attribute.start()]
            if cfg and before.count("{") == before.count("}"):
                spans.append((0, len(code)))
            continue
        while following := re.compile(r"\s*#\s*\[").match(code, end):
            end = attribute_end(code, following.end() - 1) or len(code)
        if ITEM_START.match(code, end) is None:
            continue
        item_end = end_of(code, end)
        # An unterminated item yields no span, so its includes count as shipped.
        if item_end is not None:
            spans.append((attribute.start(), item_end))
    return spans


def within(offset: int, spans: list[tuple[int, int]]) -> bool:
    return any(start <= offset < end for start, end in spans)


def module_references(
    source_path: str, rust_text: str, code: str, known: set[str]
) -> list[tuple[str, int]]:
    """Return (file, offset) for each `mod x;` or `include!` that pulls a Rust file in."""
    parent, _, filename = source_path.rpartition("/")
    stem = filename.removesuffix(".rs")
    parts = source_path.split("/")
    crate_root = (
        stem in {"lib", "main", "mod", "build"}
        or parent.endswith("/src/bin")
        or (len(parts) == 4 and parts[2] in {"tests", "benches", "examples"})
    )
    directory = parent if crate_root else f"{parent}/{stem}"
    references: list[tuple[str, int]] = []
    inline: list[tuple[int, int, str]] = []
    for module in MODULE.finditer(code):
        offset = module.start("name")
        name = module.group("name")
        if module.group("end") == "{":
            end = end_of(code, module.start("end"))
            inline.append((offset, len(code) if end is None else end, name))
            continue
        stack = [outer for start, end, outer in inline if start <= offset < end]
        nested = "/".join([directory, *stack])
        # The mask blanked the `path = "..."` literals, so read the original text.
        attributes = rust_text[slice(*module.span("attributes"))]
        targets = [
            posixpath.join(nested if stack else parent, path)
            for path in PATH_ATTRIBUTE.findall(attributes)
        ]
        # A `cfg_attr` path is conditional, so the default location stays reachable too.
        if not DIRECT_PATH_ATTRIBUTE.search(attributes):
            targets += [f"{nested}/{name}.rs", f"{nested}/{name}/mod.rs"]
            if not any(target in known for target in targets):
                targets.append(f"{parent}/{name}.rs")
        references += [(posixpath.normpath(target), offset) for target in targets]
    for include in RUST_INCLUDE.finditer(code):
        # The mask blanked the literal too.
        literal = re.compile(r'\s*"([^"\\]*)"').match(rust_text, include.end())
        if literal:
            target = posixpath.join(parent, literal.group(1))
            references.append((posixpath.normpath(target), include.start()))
    return [(target, offset) for target, offset in references if target in known]


def test_only_files(
    rust_texts: dict[str, str],
    masked_sources: dict[str, str],
    spans: dict[str, list[tuple[int, int]]],
) -> set[str]:
    """Return the Rust files (repo-relative) that only `cargo test`/`--all-targets` compiles.

    A file is test-only when every module reference to it is test-gated or comes from a
    test-only file. Without any reference, only cargo's own test targets qualify.
    """
    known = set(rust_texts)
    references: dict[str, list[tuple[str, bool]]] = {}
    for source_path, code in masked_sources.items():
        for target, offset in module_references(
            source_path, rust_texts[source_path], code, known
        ):
            gated = within(offset, spans[source_path])
            references.setdefault(target, []).append((source_path, gated))
    # Cargo's own test targets sit below crates/<name>/ or vendor/<name>/.
    targets = {
        source_path
        for source_path in known
        if source_path.split("/")[2] in {"tests", "benches", "examples"}
    }
    test_files: set[str] = set()
    while True:
        found = {
            source_path
            for source_path in known - test_files
            if (source_path in targets or source_path in references)
            and all(
                gated or declarer in test_files
                for declarer, gated in references.get(source_path, [])
            )
        }
        if not found:
            return test_files
        test_files |= found


def validate_include_source_roots(root: Path) -> list[str]:
    """Check external Rust compile-time includes against the lists in nix/source.nix.

    Shipped code may only include paths under `roots`. An include reached only from
    `#[cfg(test)]` code belongs in `testRoots`, so it stays out of the package hash.
    """
    source = (root / "nix/source.nix").read_text()
    active_source = re.sub(r"(?m)#.*$", "", source)
    roots = nix_string_list(active_source, "roots")
    allowed = roots or set()
    test_allowed = nix_string_list(active_source, "testRoots") or set()
    problems: list[str] = []
    if roots is None:
        problems.append("nix/source.nix has no readable roots list")
    for both in sorted(allowed & test_allowed):
        problems.append(f"nix/source.nix lists {both} in both roots and testRoots")
    rust_sources = [*root.glob("crates/**/*.rs"), *root.glob("vendor/**/*.rs")]
    rust_texts = {
        rust_file.relative_to(root).as_posix(): rust_file.read_text(errors="replace")
        for rust_file in rust_sources
    }
    masked_sources = {
        source_path: mask_rust_comments_and_strings(rust_text)
        for source_path, rust_text in rust_texts.items()
    }
    spans = {source_path: test_spans(code) for source_path, code in masked_sources.items()}
    test_files = test_only_files(rust_texts, masked_sources, spans)
    # (external target, whether only test code includes it there)
    includes: list[tuple[str, bool]] = []
    pattern = re.compile(r"include_(?:str|bytes)\s*!\s*([\(\[\{])")
    for source_path, rust_text in rust_texts.items():
        code = masked_sources[source_path]
        for include in pattern.finditer(code):
            argument = rust_macro_arguments(rust_text, include)
            if argument is None:
                problems.append(f"{source_path} has an unterminated compile-time include")
                continue
            argument_code = strip_rust_comments(argument)
            strings = rust_string_literals(argument_code)
            normalized = re.sub(r"\s+", "", argument_code)
            manifest_concat = 'concat!(env!("CARGO_MANIFEST_DIR"),'
            if normalized.startswith(manifest_concat) and normalized.endswith(")"):
                manifest_dir = manifest_dir_for(source_path)
                if manifest_dir is None or strings is None or len(strings) != 2:
                    problems.append(
                        f"{source_path} has an unresolved compile-time include expression: "
                        f"{argument.strip()}"
                    )
                    continue
                target = posixpath.normpath(manifest_dir + strings[1])
            elif re.fullmatch(r'"(?:[^"\\]|\\.)*"', normalized) and strings is not None:
                target = posixpath.normpath(
                    posixpath.join(posixpath.dirname(source_path), strings[0])
                )
            else:
                problems.append(
                    f"{source_path} has an unresolved compile-time include expression: "
                    f"{argument.strip()}"
                )
                continue
            if target.startswith("crates/"):
                continue
            is_test = source_path in test_files or within(include.start(), spans[source_path])
            includes.append((target, is_test))
            if under_any(target, allowed) or (is_test and under_any(target, test_allowed)):
                continue
            if is_test:
                problems.append(
                    f"{source_path} includes external path {target} from test code, which "
                    "nix/source.nix allowlists in neither roots nor testRoots"
                )
            else:
                problems.append(
                    f"{source_path} includes external path {target}, which nix/source.nix "
                    "does not allowlist"
                )
    for item in sorted(allowed - NON_INCLUDE_ROOTS):
        users = [is_test for target, is_test in includes if under_any(target, {item})]
        if not users:
            problems.append(f"nix/source.nix root {item} is not included by any Rust source")
        elif all(users):
            problems.append(
                f"nix/source.nix root {item} is referenced only from #[cfg(test)] code; "
                "move it to testRoots"
            )
    return problems


def validate_topology(flake: str, docs: str) -> list[str]:
    problems: list[str] = []
    package_block = block_after(flake, "packages =")
    linux_block = block_after(flake, "optionalAttrs pkgs.stdenv.isLinux")
    for name, (binding, _) in PACKAGE_TOPOLOGY.items():
        block = linux_block if name == "thegn-musl" else package_block
        clean_block = re.sub(r"(?m)#.*$", "", block or "")
        found = re.search(
            rf"(?m)^\s*{re.escape(name)}\s*=\s*([A-Za-z_][\w]*)\s*;",
            clean_block,
        )
        if found is None:
            problems.append(f"flake.nix packages.{name} is missing")
        elif found.group(1) != binding:
            problems.append(
                f"flake.nix packages.{name} must be {binding} (found {found.group(1)})"
            )

    if not re.search(
        r'defaultPkg\s*=\s*if\s+system\s*==\s*"x86_64-linux"\s+'
        r'then\s+thegn\.overrideAttrs.*?install\s+-Dm755\s+'
        r'\$\{thegnMusl\}/bin/thegn\s+\$out/bin/thegn-musl.*?else\s+thegn\s*;',
        flake,
        re.DOTALL,
    ):
        problems.append(
            "defaultPkg must install the adjacent thegn-musl only on x86_64-linux "
            "and fall back to thegn elsewhere"
        )

    if not docs.strip():
        problems.append("docs/nix-packages.md is missing or empty")
    for name, (_, phrase) in PACKAGE_TOPOLOGY.items():
        row = next(
            (
                line
                for line in docs.splitlines()
                if line.startswith("|") and f"`.#{name}`" in line
            ),
            None,
        )
        if row is None:
            problems.append(f"docs/nix-packages.md has no row for .#{name}")
        elif phrase not in row:
            problems.append(
                f"docs/nix-packages.md row for .#{name} does not state '{phrase}'"
            )
    return problems


def validate_run_entrypoint(flake: str, package: str, docs: str) -> list[str]:
    """The bare `nix run github:…/thegn` entrypoint must be a declared app."""
    problems: list[str] = []
    apps_block = block_after(flake, "apps =")
    if apps_block is None:
        problems.append(
            "flake.nix has no apps output for the bare `nix run` entrypoint"
        )
    else:
        default_app = block_after(apps_block, "default =")
        if default_app is None:
            problems.append("flake.nix apps.default is missing")
        else:
            if 'type = "app"' not in default_app:
                problems.append('flake.nix apps.default must declare type = "app"')
            if 'program = "${defaultPkg}/bin/thegn";' not in default_app:
                problems.append(
                    "flake.nix apps.default must run ${defaultPkg}/bin/thegn "
                    "(the stable binary documented for the bare run)"
                )
    if not re.search(
        r'binName\s*=\s*if\s+isDev\s+then\s+"thegn-dev"\s+else\s+"thegn"\s*;',
        package,
    ):
        problems.append(
            "nix/package.nix binName no longer names the stable binary thegn, "
            "so apps.default points at a program that does not exist"
        )
    if "mainProgram = binName;" not in package:
        problems.append(
            "nix/package.nix lacks meta.mainProgram = binName, so the "
            "packages.default fallback cannot run the bare reference"
        )
    if not re.search(r"nix run github:blakeashleyjr/thegn(?![#/\w-])", docs):
        problems.append(
            "docs/nix-packages.md does not document `nix run "
            "github:blakeashleyjr/thegn` as the one-command try"
        )
    return problems


LINT_CLIPPY = "cargo clippy --workspace --all-targets -- -D warnings"
# Opt-in `--timings` (THE-4212): a build report, not a different clippy pass.
LINT_TIMINGS = "{{_gate_cargo_timings}} "


def validate_clippy_hook(flake: str, justfile: str) -> list[str]:
    """The pre-push clippy hook must run the same pass as `just lint` (THE-4345)."""
    problems: list[str] = []
    # A whole recipe line, so a comment quoting the command does not satisfy it.
    recipe_line = rf"^[ \t]+{re.escape(LINT_CLIPPY)}[ \t]*$"
    if not re.search(recipe_line, justfile.replace(LINT_TIMINGS, ""), re.MULTILINE):
        problems.append(
            f"justfile lint no longer runs `{LINT_CLIPPY}`; update the clippy hook to match"
        )
    # Scoped to `hooks` first: `tools` also binds a `clippy =`.
    hooks = block_after(flake, "hooks =")
    clippy = block_after(hooks, "clippy =") if hooks else None
    if clippy is None:
        return problems + ["flake.nix git-hooks clippy hook block is missing"]
    clippy = "\n".join(line.split("#", 1)[0] for line in clippy.splitlines())
    args = re.search(r'settings\.extraArgs\s*=\s*"([^"]*)"', clippy)
    tokens = args.group(1).split() if args else []
    for flag in ("--workspace", "--all-targets"):
        if flag not in tokens:
            problems.append(f"flake.nix clippy hook settings.extraArgs must include {flag}")
    if not re.search(r"settings\.denyWarnings\s*=\s*true\s*;", clippy):
        problems.append("flake.nix clippy hook must set settings.denyWarnings = true")
    if re.search(r"settings\.allFeatures\s*=\s*true", clippy):
        problems.append("flake.nix clippy hook must not set allFeatures; `just lint` does not")
    return problems


def expected_nix_licenses(spdx: str) -> list[str] | None:
    try:
        return [SPDX_TO_NIX[item.strip()] for item in spdx.split(" OR ")]
    except KeyError:
        return None


def validate_texts(
    cargo_text: str,
    flake: str,
    package: str,
    source: str,
    existing_files: set[str],
) -> list[str]:
    problems: list[str] = []
    try:
        identity = tomllib.loads(cargo_text)["workspace"]["package"]
        cargo_version = identity["version"]
        cargo_license = identity["license"]
    except (tomllib.TOMLDecodeError, KeyError, TypeError) as exc:
        return [f"Cargo.toml workspace package identity is unreadable: {exc}"]

    nix_licenses = expected_nix_licenses(cargo_license)
    if not isinstance(cargo_version, str) or not cargo_version:
        problems.append("Cargo workspace package version is missing or invalid")
    if not re.search(
        r"cargoVersion\s*=\s*\(builtins\.fromTOML\s*"
        r"\(builtins\.readFile\s+\./Cargo\.toml\)\)\.workspace\.package\.version\s*;",
        flake,
    ):
        problems.append("flake.nix cargoVersion does not read Cargo.toml workspace.package.version")
    if not re.search(
        r"cargoLicense\s*=\s*\(builtins\.fromTOML\s*"
        r"\(builtins\.readFile\s+\./Cargo\.toml\)\)\.workspace\.package\.license\s*;",
        flake,
    ):
        problems.append("flake.nix cargoLicense does not read Cargo.toml workspace.package.license")
    if nix_licenses is None:
        problems.append(f"unknown Cargo SPDX license expression: {cargo_license!r}")
    else:
        nix_list = "[" + " ".join(nix_licenses) + "]"
        for derivation in ("thegn", "thegnDev"):
            if not re.search(
                rf"assert\s+{derivation}\.meta\.license\s*==\s*"
                rf"\(with\s+pkgs\.lib\.licenses;\s*{re.escape(nix_list)}\)",
                flake,
            ):
                problems.append(f"{derivation} Nix license assertion does not match {nix_list}")
        if not re.search(
            rf'assert\s+\(system\s*!=\s*"x86_64-linux"\s*\|\|\s*'
            rf'thegnMusl\.meta\.license\s*==\s*'
            rf'\(with\s+pkgs\.lib\.licenses;\s*{re.escape(nix_list)}\)\)',
            flake,
        ):
            problems.append(f"thegnMusl Nix license assertion does not match {nix_list}")

    expected_bindings = {"cargoCommonArgs", "thegn", "thegnDev", "thegnMusl"}
    derivation_bindings = re.findall(
        r"^\s*(cargoCommonArgs|thegn\w*)\s*=\s*"
        r"(?=(?:\{|pkgs\.callPackage|muslCraneLib\.buildPackage))",
        flake,
        re.MULTILINE,
    )
    if not expected_bindings.issubset(derivation_bindings):
        problems.append("flake.nix is missing a known Thegn Nix derivation binding")
    for label in derivation_bindings:
        marker = f"{label} ="
        block = block_after(flake, marker)
        if block is None:
            problems.append(f"missing {label} version derivation")
            continue
        if not re.search(r"\bversion\s*=\s*cargoVersion\s*;", block):
            problems.append(f"{label} does not use version = cargoVersion")
        if re.search(r'\bversion\s*=\s*"', block):
            problems.append(f"{label} has a quoted version literal")

    if not re.search(r"cargoArtifacts\s*=\s*craneLib\.buildDepsOnly\s+cargoCommonArgs\s*;", flake):
        problems.append("cargoArtifacts no longer derives from cargoCommonArgs")
    if not re.search(
        r"muslCargoArtifacts\s*=\s*muslCraneLib\.buildDepsOnly\s+muslCommonArgs\s*;", flake
    ):
        problems.append("muslCargoArtifacts no longer derives from muslCommonArgs")
    if not re.search(r"rustMusl\s*=\s*rustStable\.minimal\.override", flake):
        problems.append("rustMusl is not the minimal profile")
    if not re.search(
        r"thegnMusl\s*=\s*muslCraneLib\.buildPackage\s*\(muslCommonArgs\s*//\s*\{"
        r"(?:(?!\}\);).)*cargoArtifacts\s*=\s*muslCargoArtifacts\s*;",
        flake,
        re.DOTALL,
    ):
        problems.append("thegnMusl does not reuse muslCargoArtifacts")
    for version in ("9.9.9", "9.9.9-rc.1"):
        if not re.search(
            rf'assert\s+\(pkgs\.callPackage\s+\./nix/package\.nix\s*\{{'
            rf'(?:(?!\}};).)*version\s*=\s*"{re.escape(version)}";'
            rf'(?:(?!\}};).)*\)\.version\s*==\s*"{re.escape(version)}";',
            flake,
            re.DOTALL,
        ):
            problems.append(f"version-metadata lacks the {version} eval fixture")
    if not re.search(
        r'assert\s+\(pkgs\.callPackage\s+\./nix/package\.nix\s*\{'
        r'(?:(?!\};).)*version\s*=\s*"9\.9\.9-rc\.1";'
        r'(?:(?!\};).)*channel\s*=\s*"dev";'
        r'(?:(?!\};).)*\)\.pname\s*==\s*"thegn-dev";',
        flake,
        re.DOTALL,
    ):
        problems.append("version-metadata lacks the dev-name eval fixture")
    if not re.search(
        r'assert\s+\(pkgs\.callPackage\s+\./nix/package\.nix\s*\{'
        r'(?:(?!\};).)*version\s*=\s*"9\.9\.9";'
        r'(?:(?!\};).)*\)\.pname\s*==\s*"thegn";',
        flake,
        re.DOTALL,
    ):
        problems.append("version-metadata lacks the stable package-name eval fixture")
    if not re.search(
        r'version\s*\?\s*\(builtins\.fromTOML\s*'
        r'\(builtins\.readFile\s+\.\./Cargo\.toml\)\)\.workspace\.package\.version',
        package,
    ):
        problems.append("nix/package.nix version default does not read ../Cargo.toml")

    allowed = nix_string_list(source, "roots") or set()
    for name in LICENSE_FILES:
        if name not in allowed:
            problems.append(f"nix/source.nix does not allowlist {name}")
        if name not in existing_files:
            problems.append(f"{name} is missing from the source tree")
        if not re.search(rf"install\s+-Dm644\s+[^\n]*{name}[^\n]*", package):
            problems.append(f"nix/package.nix does not install {name}")

    musl_start = flake.find("thegnMusl = muslCraneLib.buildPackage")
    musl_end = flake.find("});", musl_start)
    musl = flake[musl_start:musl_end] if musl_start >= 0 and musl_end >= 0 else None
    if musl is None:
        problems.append("missing thegnMusl derivation")
    else:
        for name in LICENSE_FILES:
            if not re.search(rf"install\s+-Dm644\s+[^\n]*{name}[^\n]*", musl):
                problems.append(f"thegnMusl installPhase does not install {name}")

    check_start = flake.find("version-metadata =")
    check_end = flake.find("dev-docker-shim =", check_start)
    check = flake[check_start:check_end] if check_start >= 0 and check_end >= 0 else ""
    if not check:
        problems.append("missing version-metadata check")
    else:
        for command in (
            '${thegn}/bin/thegn --version',
            '${thegnDev}/bin/thegn-dev --version',
            '${thegnMusl}/bin/thegn --version',
        ):
            exact = rf'test\s+"\$\({re.escape(command)}\)"\s*=\s*"thegn \$\{{cargoVersion\}}"'
            if not re.search(exact, check):
                problems.append(f"{command} lacks an exact binary-version assertion")
        if "grep -F" in check:
            problems.append("version-metadata uses substring grep -F instead of exact equality")
        if "file -b ${thegnMusl}/bin/thegn | grep -q 'static'" not in check:
            problems.append("version-metadata does not verify that the musl binary is static")

    if not re.search(r"bridge\s*\?\s*null\s*,", package) or (
        '" --set-default THEGN_BRIDGE_BINARY ${bridge}/bin/thegn"' not in package
    ):
        problems.append("nix/package.nix has no optional bridge reference")

    dev_block = block_after(flake, "thegnDev = pkgs.callPackage ./nix/package.nix")
    if dev_block is None or not re.search(
        r'bridge\s*=\s*if\s+system\s*==\s*"x86_64-linux"\s+'
        r"then\s+thegnMusl\s+else\s+null\s*;",
        dev_block,
    ):
        problems.append("dev package (thegnDev) does not reference the musl bridge on x86_64-linux")

    stable_block = block_after(flake, "thegn = pkgs.callPackage ./nix/package.nix")
    if stable_block is None or "bridge" in stable_block:
        problems.append("stable package (thegn) must not carry a bridge reference")

    if not re.search(
        r"(?m)^\s*grep\s+-q\s+['\"]THEGN_BRIDGE_BINARY['\"]\s+"
        r"\$\{thegnDev\}/bin/thegn-dev\s*$",
        check,
    ) or not re.search(
        r"(?m)^\s*grep\s+-q\s+['\"]\$\{thegnMusl\}/bin/thegn['\"]\s+"
        r"\$\{thegnDev\}/bin/thegn-dev\s*$",
        check,
    ):
        problems.append("version-metadata does not verify the dev bridge reference")

    return problems


def validate_release_texts(
    cargo_text: str,
    release_yml: str,
    release_json: str,
    templates: dict[str, str],
) -> list[str]:
    problems: list[str] = []
    try:
        license_expr = tomllib.loads(cargo_text)["workspace"]["package"]["license"]
        targets = json.loads(release_json)["targets"]
        enabled_targets = {
            target for target, metadata in targets.items() if metadata.get("enabled") is True
        }
        archive_files = set(json.loads(release_json)["archive"]["root_files"])
    except (tomllib.TOMLDecodeError, json.JSONDecodeError, KeyError, TypeError, AttributeError) as exc:
        return [f"release metadata is unreadable: {exc}"]

    license_parts = [part.strip() for part in license_expr.split(" OR ")]
    if not license_parts or any(part not in SPDX_TO_NIX for part in license_parts):
        problems.append(f"unknown Cargo SPDX license expression for release templates: {license_expr!r}")
    else:
        spdx_text = " OR ".join(license_parts)
        homebrew = "any_of: [" + ", ".join(f'"{part}"' for part in license_parts) + "]"
        aur = "(" + " ".join(f"'{part}'" for part in license_parts) + ")"
        expected_licenses = {
            "nfpm.yaml.tmpl": spdx_text,
            "scoop/thegn.json.tmpl": spdx_text,
            "winget/thegn.yaml.tmpl": spdx_text,
            "homebrew/thegn.rb.tmpl": homebrew,
            "aur/PKGBUILD.tmpl": aur,
        }
        for name, expected in expected_licenses.items():
            text = templates.get(name, "")
            if expected not in text:
                problems.append(f"{name} license spelling does not match Cargo license {license_expr!r}")

    for name, (_, placeholder, _) in RELEASE_TEMPLATES.items():
        text = templates.get(name, "")
        if placeholder not in text:
            problems.append(f"{name} is missing version placeholder {placeholder}")
        if re.search(r"[\"']v?\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?[\"']", text):
            problems.append(f"{name} contains a quoted semver literal")

    matrix_targets = set(re.findall(r"^\s*-\s+target:\s*([A-Za-z0-9_-]+)\s*$", release_yml, re.MULTILINE))
    if matrix_targets != enabled_targets:
        problems.append(
            "release.yml upload matrix targets differ from packaging/release.json enabled targets: "
            f"matrix-only={sorted(matrix_targets - enabled_targets)}, "
            f"manifest-only={sorted(enabled_targets - matrix_targets)}"
        )

    upload_step = re.search(r"^[ \t]*- id: upload[ \t]*$", release_yml, re.MULTILINE)
    upload_config = release_yml[upload_step.end() :] if upload_step else ""
    next_step = re.search(r"\n[ \t]*- (?:name:|id:|uses:)", upload_config)
    if next_step:
        upload_config = upload_config[: next_step.start()]
    include_match = re.search(r"^\s*include:\s*([^\n#]+)", upload_config, re.MULTILINE)
    include_files = (
        {part.strip() for part in include_match.group(1).split(",") if part.strip()}
        if include_match
        else set()
    )
    missing_licenses = sorted(LICENSE_FILES - include_files)
    if missing_licenses:
        problems.append(f"release.yml upload include is missing license files: {missing_licenses}")
    missing_archive = sorted(LICENSE_FILES - archive_files)
    if missing_archive:
        problems.append(f"packaging/release.json archive root_files is missing license files: {missing_archive}")
    return problems


def validate_release_package(release: str, package: str) -> list[str]:
    problems: list[str] = []
    runtime_deps = "runtimeDeps = [git fzf gum lazygit yazi delta gh gdu coreutils dumbpipe] ++ yaziDeps;"
    if runtime_deps not in release:
        problems.append("nix/release-package.nix runtimeDeps drifted from nix/package.nix")
    if runtime_deps not in package:
        problems.append("nix/package.nix runtimeDeps is missing or drifted")
    if not re.search(r"installCheckPhase\s*=\s*.*--version", release, re.DOTALL):
        problems.append("nix/release-package.nix lacks an installCheckPhase --version check")
    if "share/applications" not in release:
        problems.append("nix/release-package.nix does not install a desktop entry")
    if "share/applications" not in package:
        problems.append("nix/package.nix does not install a desktop entry")
    return problems


README_RECIPE_HEADING = "### Nix / home-manager (recommended)"


def validate_readme_release_recipe(readme: str) -> list[str]:
    """The README home-manager recipe must call releasePackage on a flake = false archive input."""
    section = readme.split(README_RECIPE_HEADING, 1)
    if len(section) != 2:
        return [f"README.md lacks the '{README_RECIPE_HEADING}' section"]
    body = re.split(r"\n#{2,3} ", section[1], maxsplit=1)[0]
    problems: list[str] = []
    if "flake = false" not in body:
        problems.append(
            "README.md home-manager recipe: thegn-release must be a `flake = false` input"
        )
    if "releasePackage inputs.thegn-release" not in body:
        problems.append(
            "README.md home-manager recipe: package must be `releasePackage inputs.thegn-release`"
        )
    if "inputs.thegn-release.legacyPackages" in body:
        problems.append(
            "README.md home-manager recipe reads legacyPackages from thegn-release "
            "(a non-flake archive)"
        )
    if "x86_64-unknown-linux-gnu.tar.gz" not in body:
        problems.append(
            "README.md home-manager recipe: thegn-release must point at the gnu release archive"
        )
    return problems


TOOLCHAIN_CHANNEL = re.compile(r"^\d+\.\d+\.\d+$")


def validate_rust_toolchain(
    toolchain_toml: str | None, flake: str, release_yml: str
) -> list[str]:
    problems: list[str] = []
    if toolchain_toml is None:
        problems.append("rust-toolchain.toml is missing")
    else:
        try:
            channel = tomllib.loads(toolchain_toml)["toolchain"]["channel"]
        except (tomllib.TOMLDecodeError, KeyError, TypeError) as exc:
            problems.append(f"rust-toolchain.toml is unreadable: {exc}")
        else:
            if not isinstance(channel, str) or not TOOLCHAIN_CHANNEL.fullmatch(channel):
                problems.append(
                    f"rust-toolchain.toml channel {channel!r} is not an exact x.y.z version"
                )

    if "builtins.readFile ./rust-toolchain.toml" not in flake:
        problems.append("flake.nix does not read rust-toolchain.toml's channel")
    for match in re.findall(r"rust-bin\.(?:stable\.latest|beta|nightly)\S*", flake):
        problems.append(f"flake.nix uses a floating rust-overlay toolchain: {match}")
    if re.search(r"^\s*toolchain:\s*stable\b", release_yml, re.MULTILINE):
        problems.append("release.yml installs a floating Rust toolchain (toolchain: stable)")
    if release_yml.count("Install the pinned Rust toolchain (rust-toolchain.toml)") < 3:
        problems.append("release.yml does not install the rust-toolchain.toml channel")
    return problems


def validate(root: Path = ROOT) -> list[str]:
    cargo_text = (root / "Cargo.toml").read_text()
    flake = (root / "flake.nix").read_text()
    package = (root / "nix/package.nix").read_text()
    nix_problems = validate_texts(
        cargo_text,
        flake,
        package,
        (root / "nix/source.nix").read_text(),
        {name for name in LICENSE_FILES if (root / name).is_file()},
    )
    nix_problems += validate_release_package(
        (root / "nix/release-package.nix").read_text(), package
    )
    nix_problems += validate_readme_release_recipe((root / "README.md").read_text())
    toolchain_path = root / "rust-toolchain.toml"
    toolchain_toml = toolchain_path.read_text() if toolchain_path.is_file() else None
    nix_problems += validate_rust_toolchain(
        toolchain_toml, flake, (root / ".github/workflows/release.yml").read_text()
    )
    if "legacyPackages" not in flake or "releasePackage" not in flake:
        nix_problems.append("flake.nix lacks the legacyPackages.releasePackage output")
    if "manageConfig" not in (root / "nix/hm-module.nix").read_text():
        nix_problems.append("nix/hm-module.nix lacks the manageConfig option")
    templates = {
        name: (root / path).read_text()
        for name, (path, _, _) in RELEASE_TEMPLATES.items()
    }
    docs_path = root / "docs/nix-packages.md"
    docs = docs_path.read_text() if docs_path.is_file() else ""
    nix_problems += validate_clippy_hook(flake, (root / "justfile").read_text())
    return nix_problems + validate_include_source_roots(root) + validate_release_texts(
        cargo_text,
        (root / ".github/workflows/release.yml").read_text(),
        (root / "packaging/release.json").read_text(),
        templates,
    ) + validate_topology(flake, docs) + validate_run_entrypoint(flake, package, docs)


def include_source_roots_fixture_problem() -> str | None:
    with tempfile.TemporaryDirectory() as temp:
        fixture_root = Path(temp)
        rust_file = fixture_root / "crates/demo/src/lib.rs"
        rust_file.parent.mkdir(parents=True)
        rust_file.write_text(
            '// include_str!("../../../commented.txt")\n'
            'const TEXT: &str = "include_bytes!(\\"../../../string.txt\\")";\n'
            'const INPUT: &[u8] = include_bytes!["../../../layout.txt"];\n'
            'const DYNAMIC: &str = include_str!(env!("SOURCE_FILE"));\n'
        )
        vendor_file = fixture_root / "vendor/termwiz/src/lib.rs"
        vendor_file.parent.mkdir(parents=True)
        vendor_file.write_text(
            'const INPUT: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), '
            '"/../../layout.txt"));\n'
        )
        source_file = fixture_root / "nix/source.nix"
        source_file.parent.mkdir(parents=True)
        source_file.write_text('roots = [ "crates" # "layout.txt"\n ];\n')
        problems = validate_include_source_roots(fixture_root)
        if not any(
            "crates/demo/src/lib.rs includes external path layout.txt" in item
            for item in problems
        ):
            return f"unallowlisted include was not reported: {problems}"
        if not any(
            "vendor/termwiz/src/lib.rs includes external path layout.txt" in item
            for item in problems
        ):
            return f"vendor CARGO_MANIFEST_DIR include was not resolved: {problems}"
        if not any("unresolved compile-time include expression" in item for item in problems):
            return f"unresolved include expression was not reported: {problems}"
        if any("commented.txt" in item or "string.txt" in item for item in problems):
            return f"comment or string literal was treated as an include: {problems}"

        source_file.write_text('roots = [ "crates"\n # "layout.txt"\n "layout.txt" ];\n')
        problems = validate_include_source_roots(fixture_root)
        if len(problems) != 1 or "unresolved compile-time include expression" not in problems[0]:
            return f"allowlisted literal or vendor concat include was rejected: {problems}"
    return test_only_include_fixture_problem()


def test_only_include_fixture_problem() -> str | None:
    """Includes reached only from test code belong in testRoots, never in roots."""
    with tempfile.TemporaryDirectory() as temp:
        fixture_root = Path(temp)
        source_file = fixture_root / "nix/source.nix"
        source_file.parent.mkdir(parents=True)
        lib_file = fixture_root / "crates/demo/src/lib.rs"
        lib_file.parent.mkdir(parents=True)
        # The char literals would unbalance the module's braces and strings if unmasked.
        test_code = (
            "#[cfg(test)]\nmod tests {\n"
            "    const OPEN: char = '}';\n    const QUOTE: char = '\"';\n"
            '    const X: &str = include_str!("../../../fixture.json");\n}\n'
            "#[cfg(test)]\nmod ratchet;\n"
            '#[cfg(all(test, unix))]\n#[path = "elsewhere/moved_tests.rs"]\nmod moved;\n'
        )
        lib_file.write_text(test_code)
        (lib_file.parent / "ratchet.rs").write_text(
            'const X: &str = include_str!("../../../ratchet.txt");\n'
        )
        moved = lib_file.parent / "elsewhere/moved_tests.rs"
        moved.parent.mkdir()
        moved.write_text('const X: &str = include_str!("../../../../moved.json");\n')
        integration = fixture_root / "crates/demo/tests/wire.rs"
        integration.parent.mkdir()
        integration.write_text('const X: &str = include_str!("../../../wire.json");\n')
        targets = ("fixture.json", "ratchet.txt", "moved.json", "wire.json")
        quoted = " ".join(f'"{target}"' for target in targets)

        def check(roots: str, test_roots: str) -> list[str]:
            # testRoots comes first: reading `roots` must not match inside its name.
            source_file.write_text(f"testRoots = [ {test_roots} ];\nroots = [ {roots} ];\n")
            return validate_include_source_roots(fixture_root)

        def mismatch(problems: list[str], phrase: str) -> bool:
            return len(problems) != len(targets) or not all(
                any(target in item and phrase in item for item in problems)
                for target in targets
            )

        problems = check(f'"crates" {quoted}', "")
        if mismatch(problems, "is referenced only from #[cfg(test)] code"):
            return f"test-only package root was not reported: {problems}"
        problems = check('"crates"', quoted)
        if problems:
            return f"testRoots entry was rejected: {problems}"
        problems = check('"crates"', "")
        if mismatch(problems, "from test code, which nix/source.nix allowlists in neither"):
            return f"unlisted test include was not reported: {problems}"
        problems = check(f'"crates" {quoted}', quoted)
        if not any("lists fixture.json in both roots and testRoots" in item for item in problems):
            return f"root in both lists was not reported: {problems}"
        problems = check('"crates" "unused.txt"', quoted)
        if problems != ["nix/source.nix root unused.txt is not included by any Rust source"]:
            return f"unreferenced package root was not reported: {problems}"

        # Shipped code after the test module needs `roots`; testRoots is not enough.
        lib_file.write_text(
            test_code + 'const SHIPPED: &str = include_str!("../../../layout.txt");\n'
        )
        problems = check('"crates"', f'{quoted} "layout.txt"')
        if len(problems) != 1 or not problems[0].endswith(
            "includes external path layout.txt, which nix/source.nix does not allowlist"
        ):
            return f"shipped include listed only in testRoots was accepted: {problems}"
        problems = check('"crates" "layout.txt"', quoted)
        if problems:
            return f"shipped include under roots was rejected: {problems}"
    return test_item_include_fixture_problem()


def test_item_include_fixture_problem() -> str | None:
    """Test-gated items count as test-only; a module shared with shipped code does not."""
    with tempfile.TemporaryDirectory() as temp:
        fixture_root = Path(temp)
        source_file = fixture_root / "nix/source.nix"
        source_file.parent.mkdir(parents=True)
        demo = fixture_root / "crates/demo"
        (demo / "src").mkdir(parents=True)
        (demo / "src/lib.rs").write_text(
            "#[cfg(test)]\n"
            'const FIXTURE: &[u8; 3] = include_bytes!("../../../const.json");\n'
            "#[test]\n#[ignore]\n"
            'fn standalone() { let _x = include_str!("../../../fn.json"); }\n'
            "#[cfg(all(unix, test))]\nmod gated {\n"
            '    const X: &str = include_str!("../../../gated.json");\n}\n'
            '#[cfg(all(test, unix))]\n#[path = "shared.rs"]\nmod shared;\n'
        )
        # The build script declares the same file unconditionally.
        (demo / "build.rs").write_text('#[path = "src/shared.rs"]\nmod shared;\n')
        shared = demo / "src/shared.rs"
        shared_text = (
            "#[cfg(test)]\n"
            'const X: &str = include_str!("../../../shared_test.json");\n'
        )
        shared.write_text(shared_text)
        targets = ("const.json", "fn.json", "gated.json", "shared_test.json")
        quoted = " ".join(f'"{target}"' for target in targets)

        def check(roots: str, test_roots: str) -> list[str]:
            source_file.write_text(f"testRoots = [ {test_roots} ];\nroots = [ {roots} ];\n")
            return validate_include_source_roots(fixture_root)

        problems = check(f'"crates" {quoted}', "")
        if len(problems) != len(targets) or not all(
            any(target in item and "only from #[cfg(test)] code" in item for item in problems)
            for target in targets
        ):
            return f"test-only item was accepted as a package root: {problems}"
        problems = check('"crates"', quoted)
        if problems:
            return f"test-only item was rejected from testRoots: {problems}"

        # `any(test, ..)` and an include outside a gated item in a shared file both ship.
        for shipped in ("#[cfg(any(test, unix))]\n", ""):
            shared.write_text(
                shared_text
                + shipped
                + 'const Y: &str = include_str!("../../../shipped.json");\n'
            )
            problems = check('"crates"', f'{quoted} "shipped.json"')
            if len(problems) != 1 or not problems[0].endswith(
                "includes external path shipped.json, which nix/source.nix does not allowlist"
            ):
                return f"shared module include was accepted in testRoots: {problems}"
            problems = check('"crates" "shipped.json"', quoted)
            if problems:
                return f"shared module include was rejected from roots: {problems}"
    return None


def main(root: Path = ROOT) -> int:
    fixture_problem = include_source_roots_fixture_problem()
    if fixture_problem:
        print(f"FAIL: Nix source include check regression: {fixture_problem}")
        return 1
    problems = validate(root)
    if problems:
        print("FAIL: Nix package metadata drift:")
        for problem in problems:
            print(f"  {problem}")
        return 1
    print(
        "OK: Nix package metadata, release templates, upload matrix, archive files, "
        "and the bare-run app entrypoint follow Cargo and packaging metadata; "
        "the pre-push clippy hook matches `just lint`"
    )
    return 0


def fixture(version: str) -> tuple[str, str, str, str, set[str]]:
    cargo = (
        "[workspace.package]\n"
        f'version = "{version}"\n'
        'license = "MIT OR Apache-2.0"\n'
    )
    flake = '''
      cargoVersion = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;
      cargoLicense = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.license;
      cargoCommonArgs = { pname = "thegn"; version = cargoVersion; };
      cargoArtifacts = craneLib.buildDepsOnly cargoCommonArgs;
      thegn = pkgs.callPackage ./nix/package.nix { version = cargoVersion; };
      thegnDev = pkgs.callPackage ./nix/package.nix {
        version = cargoVersion; channel = "dev";
        bridge = if system == "x86_64-linux" then thegnMusl else null;
      };
      rustMusl = rustStable.minimal.override { targets = [muslTarget]; };
      muslCommonArgs = { pname = "thegn-musl"; version = cargoVersion; };
      muslCargoArtifacts = muslCraneLib.buildDepsOnly muslCommonArgs;
      thegnMusl = muslCraneLib.buildPackage (muslCommonArgs // {
        version = cargoVersion;
        cargoArtifacts = muslCargoArtifacts;
        installPhaseCommand = ''
          install -Dm644 ${src}/LICENSE-MIT $out/share/licenses/thegn-musl/LICENSE-MIT
          install -Dm644 ${src}/LICENSE-APACHE $out/share/licenses/thegn-musl/LICENSE-APACHE
        '';
      });
      checks = {
        version-metadata = assert cargoLicense == "MIT OR Apache-2.0";
        assert thegn.meta.license == (with pkgs.lib.licenses; [mit asl20]);
        assert thegnDev.meta.license == (with pkgs.lib.licenses; [mit asl20]);
        assert (system != "x86_64-linux" || thegnMusl.meta.license == (with pkgs.lib.licenses; [mit asl20]));
        assert (pkgs.callPackage ./nix/package.nix {
          src = thegnSrc;
          yazi = yaziPinned;
          inherit yaziDeps craneLib cargoArtifacts;
          version = "9.9.9";
        }).version == "9.9.9";
        assert (pkgs.callPackage ./nix/package.nix {
          src = thegnSrc;
          yazi = yaziPinned;
          inherit yaziDeps craneLib cargoArtifacts;
          version = "9.9.9";
        }).pname == "thegn";
        assert (pkgs.callPackage ./nix/package.nix {
          src = thegnSrc;
          yazi = yaziPinned;
          inherit yaziDeps craneLib cargoArtifacts;
          version = "9.9.9-rc.1";
          channel = "dev";
        }).version == "9.9.9-rc.1";
        assert (pkgs.callPackage ./nix/package.nix {
          src = thegnSrc;
          yazi = yaziPinned;
          inherit yaziDeps craneLib cargoArtifacts;
          version = "9.9.9-rc.1";
          channel = "dev";
        }).pname == "thegn-dev";
        pkgs.runCommand "metadata" {} ''
          test "$(${thegn}/bin/thegn --version)" = "thegn ${cargoVersion}"
          test "$(${thegnDev}/bin/thegn-dev --version)" = "thegn ${cargoVersion}"
          test "$(${thegnMusl}/bin/thegn --version)" = "thegn ${cargoVersion}"
          grep -q 'THEGN_BRIDGE_BINARY' ${thegnDev}/bin/thegn-dev
          grep -q '${thegnMusl}/bin/thegn' ${thegnDev}/bin/thegn-dev
          ${pkgs.file}/bin/file -b ${thegnMusl}/bin/thegn | grep -q 'static'
        '';
      };
      dev-docker-shim = null;
    '''
    package = '''
      bridge ? null,
      version ? (builtins.fromTOML (builtins.readFile ../Cargo.toml)).workspace.package.version,
      lib.optionalString (bridge != null)
      " --set-default THEGN_BRIDGE_BINARY ${bridge}/bin/thegn"
      install -Dm644 ${src}/LICENSE-MIT $out/share/licenses/thegn/LICENSE-MIT
      install -Dm644 ${src}/LICENSE-APACHE $out/share/licenses/thegn/LICENSE-APACHE
    '''
    source = '''
      roots = [ "Cargo.toml" "LICENSE-MIT" "LICENSE-APACHE" ];
    '''
    return cargo, flake, package, source, set(LICENSE_FILES)


def topology_fixture() -> tuple[str, str]:
    flake = '''
      packages = {
        default = defaultPkg;
        thegn = defaultPkg;
        thegn-nobridge = thegn;
        batteries = batteries;
        dev = thegnDev;
        thegn-dev = thegnDev;
      } // pkgs.lib.optionalAttrs pkgs.stdenv.isLinux {
        thegn-musl = thegnMusl;
      };
      defaultPkg = if system == "x86_64-linux" then thegn.overrideAttrs (old: {
        postInstall = (old.postInstall or "") + ''
          install -Dm755 ${thegnMusl}/bin/thegn $out/bin/thegn-musl
        '';
      }) else thegn;
    '''
    docs = "\n".join(
        f"| `.#{name}` | Package | {phrase} |"
        for name, (_, phrase) in PACKAGE_TOPOLOGY.items()
    )
    return flake, docs


def run_fixture() -> tuple[str, str, str]:
    """A minimal flake/package/docs triple with a valid bare-run entrypoint."""
    flake = '''
      apps = {
        default = {
          type = "app";
          program = "${defaultPkg}/bin/thegn";
        };
      };
    '''
    package = '''
      binName =
        if isDev
        then "thegn-dev"
        else "thegn";
      meta = {
        mainProgram = binName;
      };
    '''
    docs = "```sh\nnix run github:blakeashleyjr/thegn\n```\n"
    return flake, package, docs


def release_fixture() -> tuple[str, str, str, dict[str, str]]:
    cargo = '[workspace.package]\nversion = "1.0.0"\nlicense = "MIT OR Apache-2.0"\n'
    release_yml = '''
        - target: x86_64-unknown-linux-gnu
        - target: aarch64-apple-darwin
        - id: upload
        uses: taiki-e/upload-rust-binary-action
        include: LICENSE-MIT,LICENSE-APACHE,README.md
    '''
    release_json = json.dumps(
        {
            "archive": {"root_files": ["thegn", "LICENSE-MIT", "LICENSE-APACHE", "README.md"]},
            "targets": {
                "x86_64-unknown-linux-gnu": {"enabled": True},
                "aarch64-apple-darwin": {"enabled": True},
                "x86_64-pc-windows-msvc": {"enabled": False},
            },
        }
    )
    templates = {
        "nfpm.yaml.tmpl": 'version: "@@VERSION@@"\nlicense: MIT OR Apache-2.0\n',
        "scoop/thegn.json.tmpl": '"version": "@@VERSION@@",\n"license": "MIT OR Apache-2.0"\n',
        "winget/thegn.yaml.tmpl": 'PackageVersion: "@@VERSION@@"\nLicense: MIT OR Apache-2.0\n',
        "homebrew/thegn.rb.tmpl": 'version "@@VERSION@@"\nlicense any_of: ["MIT", "Apache-2.0"]\n',
        "aur/PKGBUILD.tmpl": 'pkgver=@@PKGVER@@\nlicense=(\'MIT\' \'Apache-2.0\')\n',
    }
    return cargo, release_yml, release_json, templates


def readme_recipe_fixture() -> str:
    return (
        f"# thegn\n\n{README_RECIPE_HEADING}\n\n"
        "thegn-release = {\n"
        '  url = "https://example.invalid/thegn-v1.0.0-x86_64-unknown-linux-gnu.tar.gz";\n'
        "  flake = false;\n"
        "};\n"
        "package = inputs.thegn.legacyPackages.x.releasePackage inputs.thegn-release;\n"
        "\n## Next section\n\n"
        "other = { flake = false; };\n"
    )


def toolchain_fixture() -> tuple[str, str, str]:
    toolchain_toml = '[toolchain]\nchannel = "1.100.1"\nprofile = "minimal"\n'
    flake = '''
      rustChannel = (builtins.fromTOML (builtins.readFile ./rust-toolchain.toml)).toolchain.channel;
      rustToolchain = rustStable.default.override {};
    '''
    step = "Install the pinned Rust toolchain (rust-toolchain.toml)"
    release_yml = "\n".join(f"      - name: {step}" for _ in range(3))
    return toolchain_toml, flake, release_yml


def clippy_hook_fixture() -> tuple[str, str]:
    """A minimal flake/justfile pair whose clippy hook matches lint."""
    flake = '''
      tools = {
        clippy = rustToolchain;
      };
      hooks = {
        clippy = {
          enable = true;
          settings.offline = false;
          settings.extraArgs = "--workspace --all-targets";
          settings.denyWarnings = true;
        };
      };
    '''
    justfile = f"lint:\n    {LINT_CLIPPY}\n"
    return flake, justfile


def self_test() -> int:
    fixture_problem = include_source_roots_fixture_problem()
    if fixture_problem:
        print(f"SELF-TEST FAIL: {fixture_problem}")
        return 1
    print("SELF-TEST OK: rejected external include missing from nix/source.nix roots")
    print("SELF-TEST OK: rejected test-only include listed as a package root")

    cases = [fixture("1.0.0"), fixture("1.0.0-alpha.2")]
    for cargo, flake, package, source, files in cases:
        problems = validate_texts(cargo, flake, package, source, files)
        if problems:
            print(f"SELF-TEST FAIL: good version fixture rejected: {problems}")
            return 1

    topology_good = topology_fixture()
    topology_problems = validate_topology(*topology_good)
    if topology_problems:
        print(f"SELF-TEST FAIL: good topology fixture rejected: {topology_problems}")
        return 1
    print("SELF-TEST OK: accepted package topology fixture")
    topology_cases = (
        (
            topology_good[0].replace("dev = thegnDev;", "dev = thegn;", 1),
            topology_good[1],
            "dev binding",
            "flake.nix packages.dev must be thegnDev (found thegn)",
        ),
        (
            topology_good[0].replace("default = defaultPkg;", "default = thegn;", 1),
            topology_good[1],
            "default binding",
            "flake.nix packages.default must be defaultPkg (found thegn)",
        ),
        (
            topology_good[0].replace("else thegn;", ";", 1),
            topology_good[1],
            "defaultPkg platform fallback",
            "defaultPkg must install the adjacent thegn-musl only on x86_64-linux and fall back to thegn elsewhere",
        ),
        (
            topology_good[0].replace("        thegn-musl = thegnMusl;\n", "", 1),
            topology_good[1],
            "thegn-musl binding",
            "flake.nix packages.thegn-musl is missing",
        ),
        (
            topology_good[0],
            topology_good[1].replace(
                "| `.#dev` | Package | THEGN_BRIDGE_BINARY |\n", "", 1
            ),
            "dev docs row",
            "docs/nix-packages.md has no row for .#dev",
        ),
        (
            topology_good[0],
            topology_good[1].replace(
                "| `.#thegn-nobridge` | Package | no bridge |",
                "| `.#thegn-nobridge` | Package | bridge reference |",
                1,
            ),
            "nobridge docs posture",
            "docs/nix-packages.md row for .#thegn-nobridge does not state 'no bridge'",
        ),
    )
    for flake, docs, label, expected_problem in topology_cases:
        problems = validate_topology(flake, docs)
        if expected_problem not in problems:
            print(
                f"SELF-TEST FAIL: {label} drift did not produce the expected problem: "
                f"{expected_problem!r}; got {problems!r}"
            )
            return 1
        print(f"SELF-TEST OK: rejected {label} drift")

    readme_good = readme_recipe_fixture()
    problems = validate_readme_release_recipe(readme_good)
    if problems:
        print(f"SELF-TEST FAIL: good README recipe fixture rejected: {problems}")
        return 1
    print("SELF-TEST OK: accepted the README release-package recipe fixture")
    old_recipe = (
        f"{README_RECIPE_HEADING}\n\n"
        'thegn-release.url = "github:blakeashleyjr/thegn/v1.0.0";\n'
        "package = inputs.thegn-release.legacyPackages.x.releasePackage;\n"
    )
    non_flake_problem = "thegn-release must be a `flake = false` input"
    readme_cases = (
        (old_recipe, "README recipe with a flake release input", non_flake_problem),
        (
            old_recipe,
            "README recipe reading legacyPackages from the archive",
            "reads legacyPackages from thegn-release (a non-flake archive)",
        ),
        (
            old_recipe,
            "README recipe not calling releasePackage",
            "package must be `releasePackage inputs.thegn-release`",
        ),
        (
            old_recipe,
            "README recipe without the gnu archive",
            "thegn-release must point at the gnu release archive",
        ),
        (
            # The next section still says `flake = false`; it must not count.
            readme_good.replace("  flake = false;\n", "", 1),
            "README recipe without flake = false",
            non_flake_problem,
        ),
        (
            readme_good.replace(README_RECIPE_HEADING, "### Nix", 1),
            "README without the recipe section",
            f"lacks the '{README_RECIPE_HEADING}' section",
        ),
    )
    for readme, label, expected_problem in readme_cases:
        problems = validate_readme_release_recipe(readme)
        if not any(expected_problem in problem for problem in problems):
            print(
                f"SELF-TEST FAIL: {label} did not produce the expected problem: "
                f"{expected_problem!r}; got {problems!r}"
            )
            return 1
        print(f"SELF-TEST OK: rejected {label}")

    toolchain_good = toolchain_fixture()
    toolchain_problems = validate_rust_toolchain(*toolchain_good)
    if toolchain_problems:
        print(f"SELF-TEST FAIL: good Rust toolchain fixture rejected: {toolchain_problems}")
        return 1
    print("SELF-TEST OK: accepted the pinned Rust toolchain fixture")
    toolchain_cases = (
        (
            "[toolchain\n",
            toolchain_good[1],
            toolchain_good[2],
            "rust-toolchain.toml is unreadable:",
            "malformed toolchain TOML",
        ),
        (
            toolchain_good[0].replace('channel = "1.100.1"', 'channel = "stable"'),
            toolchain_good[1],
            toolchain_good[2],
            "rust-toolchain.toml channel 'stable' is not an exact x.y.z version",
            "floating toolchain channel",
        ),
        (
            None,
            toolchain_good[1],
            toolchain_good[2],
            "rust-toolchain.toml is missing",
            "missing toolchain file",
        ),
        (
            toolchain_good[0],
            toolchain_good[1] + "\n      rustOther = pkgs.rust-bin.stable.latest.minimal;\n",
            toolchain_good[2],
            "flake.nix uses a floating rust-overlay toolchain: rust-bin.stable.latest.minimal",
            "floating Nix toolchain",
        ),
        (
            toolchain_good[0],
            toolchain_good[1].replace(
                "builtins.readFile ./rust-toolchain.toml", "builtins.readFile ./Cargo.toml"
            ),
            toolchain_good[2],
            "flake.nix does not read rust-toolchain.toml's channel",
            "flake not reading toolchain file",
        ),
        (
            toolchain_good[0],
            toolchain_good[1],
            toolchain_good[2] + "\n      toolchain: stable\n",
            "release.yml installs a floating Rust toolchain (toolchain: stable)",
            "floating release toolchain",
        ),
        (
            toolchain_good[0],
            toolchain_good[1],
            toolchain_good[2].replace("\n      - name:", "", 1),
            "release.yml does not install the rust-toolchain.toml channel",
            "missing release toolchain install",
        ),
    )
    for toolchain_toml, flake, release_yml, expected_problem, label in toolchain_cases:
        problems = validate_rust_toolchain(toolchain_toml, flake, release_yml)
        if expected_problem not in "\n".join(problems):
            print(
                f"SELF-TEST FAIL: {label} did not produce the expected problem: "
                f"{expected_problem!r}; got {problems!r}"
            )
            return 1
        print(f"SELF-TEST OK: rejected {label}")

    hook_flake, hook_justfile = clippy_hook_fixture()
    hook_problems = validate_clippy_hook(hook_flake, hook_justfile)
    if hook_problems:
        print(f"SELF-TEST FAIL: good clippy hook fixture rejected: {hook_problems}")
        return 1
    print("SELF-TEST OK: accepted the clippy hook fixture")
    timed_justfile = hook_justfile.replace("-- -D", f"{LINT_TIMINGS}-- -D", 1)
    hook_problems = validate_clippy_hook(hook_flake, timed_justfile)
    if timed_justfile == hook_justfile or hook_problems:
        print(f"SELF-TEST FAIL: lint with opt-in timings rejected: {hook_problems}")
        return 1
    print("SELF-TEST OK: accepted lint with opt-in timings")
    deny = "settings.denyWarnings = true;"
    hook_cases = (
        (
            hook_flake.replace(" --all-targets", "", 1),
            hook_justfile,
            "must include --all-targets",
            "clippy hook without --all-targets",
        ),
        (
            hook_flake.replace(deny, "settings.denyWarnings = false;", 1),
            hook_justfile,
            "denyWarnings = true",
            "clippy hook allowing warnings",
        ),
        (
            hook_flake.replace(deny, f"# {deny}", 1),
            hook_justfile,
            "denyWarnings = true",
            "commented-out denyWarnings",
        ),
        (
            hook_flake.replace(deny, f"{deny}\n          settings.allFeatures = true;", 1),
            hook_justfile,
            "must not set allFeatures",
            "clippy hook with allFeatures",
        ),
        (
            hook_flake,
            f"# {LINT_CLIPPY}\n",
            "justfile lint no longer runs",
            "lint recipe drift",
        ),
    )
    for flake, justfile, expected_problem, label in hook_cases:
        problems = validate_clippy_hook(flake, justfile)
        if expected_problem not in "\n".join(problems):
            print(
                f"SELF-TEST FAIL: {label} did not produce the expected problem: "
                f"{expected_problem!r}; got {problems!r}"
            )
            return 1
        print(f"SELF-TEST OK: rejected {label}")

    run_good = run_fixture()
    run_problems = validate_run_entrypoint(*run_good)
    if run_problems:
        print(f"SELF-TEST FAIL: good run entrypoint fixture rejected: {run_problems}")
        return 1
    print("SELF-TEST OK: accepted the bare-run app entrypoint fixture")
    run_cases = (
        (
            run_good[0].replace("apps = {", "outputs = {", 1),
            run_good[1],
            run_good[2],
            "missing default app",
            "flake.nix has no apps output for the bare `nix run` entrypoint",
        ),
        (
            run_good[0].replace(
                'program = "${defaultPkg}/bin/thegn";',
                'program = "${thegnDev}/bin/thegn-dev";',
                1,
            ),
            run_good[1],
            run_good[2],
            "default app running the dev binary",
            "flake.nix apps.default must run ${defaultPkg}/bin/thegn "
            "(the stable binary documented for the bare run)",
        ),
        (
            run_good[0],
            run_good[1].replace('else "thegn";', 'else "tg";', 1),
            run_good[2],
            "renamed stable binary",
            "nix/package.nix binName no longer names the stable binary thegn, "
            "so apps.default points at a program that does not exist",
        ),
        (
            run_good[0],
            run_good[1],
            "```sh\nnix run github:blakeashleyjr/thegn#batteries\n```\n",
            "undocumented bare run",
            "docs/nix-packages.md does not document `nix run "
            "github:blakeashleyjr/thegn` as the one-command try",
        ),
    )
    for flake, package, docs, label, expected_problem in run_cases:
        problems = validate_run_entrypoint(flake, package, docs)
        if expected_problem not in problems:
            print(
                f"SELF-TEST FAIL: {label} drift did not produce the expected problem: "
                f"{expected_problem!r}; got {problems!r}"
            )
            return 1
        print(f"SELF-TEST OK: rejected {label} drift")

    good = cases[0]
    bad_fixtures = (
        (
            good[1].replace('version = cargoVersion;', 'version = "1.0.0";', 1),
            good[2],
            "quoted version",
            "cargoCommonArgs does not use version = cargoVersion",
        ),
        (
            good[1].replace("[mit asl20]", "[mit]"),
            good[2],
            "MIT-only license",
            "thegn Nix license assertion does not match [mit asl20]",
        ),
        (
            good[1],
            good[2].replace("install -Dm644 ${src}/LICENSE-APACHE", "# omitted"),
            "missing license install",
            "nix/package.nix does not install LICENSE-APACHE",
        ),
        (
            good[1].replace(
                'test "$(${thegn}/bin/thegn --version)" = "thegn ${cargoVersion}"',
                '${thegn}/bin/thegn --version | grep -F ${cargoVersion}',
            ),
            good[2],
            "substring version check",
            "version-metadata uses substring grep -F instead of exact equality",
        ),
        (
            good[1].replace(
                '        bridge = if system == "x86_64-linux" then thegnMusl else null;\n',
                "",
                1,
            ),
            good[2],
            "dev package without bridge reference",
            "dev package (thegnDev) does not reference the musl bridge on x86_64-linux",
        ),
        (
            good[1].replace(
                'thegn = pkgs.callPackage ./nix/package.nix { version = cargoVersion; };',
                'thegn = pkgs.callPackage ./nix/package.nix '
                '{ version = cargoVersion; bridge = thegnMusl; };',
                1,
            ),
            good[2],
            "stable package with bridge reference",
            "stable package (thegn) must not carry a bridge reference",
        ),
        (
            good[1].replace(
                "muslCargoArtifacts = muslCraneLib.buildDepsOnly muslCommonArgs;",
                "muslCargoArtifacts = null;",
                1,
            ),
            good[2],
            "musl dependencies not cached separately",
            "muslCargoArtifacts no longer derives from muslCommonArgs",
        ),
        (
            good[1].replace(
                "cargoArtifacts = muslCargoArtifacts;",
                "cargoArtifacts = null;",
                1,
            ),
            good[2],
            "musl package not reusing dependencies",
            "thegnMusl does not reuse muslCargoArtifacts",
        ),
        (
            good[1].replace("rustStable.minimal.override", "rustStable.default.override", 1),
            good[2],
            "musl toolchain profile drift",
            "rustMusl is not the minimal profile",
        ),
        (
            good[1].replace(
                "${pkgs.file}/bin/file -b ${thegnMusl}/bin/thegn | grep -q 'static'\n",
                "",
                1,
            ),
            good[2],
            "missing static musl assertion",
            "version-metadata does not verify that the musl binary is static",
        ),
    )
    for flake, package, label, expected_problem in bad_fixtures:
        problems = validate_texts(good[0], flake, package, good[3], good[4])
        if expected_problem not in problems:
            print(
                f"SELF-TEST FAIL: {label} drift did not produce the expected problem: "
                f"{expected_problem!r}; got {problems!r}"
            )
            return 1
        print(f"SELF-TEST OK: rejected {label} drift")

    release_good = release_fixture()
    problems = validate_release_texts(*release_good)
    if problems:
        print(f"SELF-TEST FAIL: good release fixture rejected: {problems}")
        return 1
    release_package_good = (
        "runtimeDeps = [git fzf gum lazygit yazi delta gh gdu coreutils] ++ yaziDeps;\n"
        "installCheckPhase = ''$out/bin/thegn --version | grep -F -- \\\"1.0.0\\\"'';\n"
        "install -Dm644 $out/share/applications/thegn.desktop\n"
    )
    package_good = (
        "runtimeDeps = [git fzf gum lazygit yazi delta gh gdu coreutils] ++ yaziDeps;\n"
        "install -Dm644 $out/share/applications/thegn.desktop\n"
    )
    problems = validate_release_package(release_package_good, package_good)
    if problems:
        print(f"SELF-TEST FAIL: good release package fixture rejected: {problems}")
        return 1
    problems = validate_release_package(
        release_package_good.replace("installCheckPhase", "checkPhase", 1), package_good
    )
    if not any("installCheckPhase" in problem for problem in problems):
        print(f"SELF-TEST FAIL: missing release install check was not reported: {problems}")
        return 1
    print("SELF-TEST OK: accepted release package fixture and rejected missing install check")
    spaced_include = release_good[1].replace(
        "LICENSE-MIT,LICENSE-APACHE", "LICENSE-MIT, LICENSE-APACHE"
    )
    problems = validate_release_texts(
        release_good[0], spaced_include, release_good[2], release_good[3]
    )
    if problems:
        print(f"SELF-TEST FAIL: spaced include list rejected: {problems}")
        return 1
    blank_before_upload = release_good[1].replace(
        "        - id: upload", "\n        - id: upload"
    )
    problems = validate_release_texts(
        release_good[0], blank_before_upload, release_good[2], release_good[3]
    )
    if problems:
        print(f"SELF-TEST FAIL: blank line before upload step rejected: {problems}")
        return 1
    malformed_targets = json.dumps(
        {
            "archive": {"root_files": ["LICENSE-MIT", "LICENSE-APACHE"]},
            "targets": {"x86_64-unknown-linux-gnu": None},
        }
    )
    problems = validate_release_texts(
        release_good[0], release_good[1], malformed_targets, release_good[3]
    )
    if not any(problem.startswith("release metadata is unreadable:") for problem in problems):
        print(f"SELF-TEST FAIL: malformed target metadata was not reported: {problems}")
        return 1
    bad_release_fixtures = (
        (
            release_good[3]
            | {"scoop/thegn.json.tmpl": release_good[3]["scoop/thegn.json.tmpl"].replace(
                "MIT OR Apache-2.0", "MIT"
            )},
            release_good[1],
            release_good[2],
            "MIT-only template license",
        ),
        (
            release_good[3],
            release_good[1].replace("aarch64-apple-darwin", "x86_64-unknown-linux-musl"),
            release_good[2],
            "matrix target missing from manifest",
        ),
        (
            release_good[3],
            release_good[1].replace(",LICENSE-APACHE", ""),
            release_good[2],
            "upload include missing LICENSE-APACHE",
        ),
    )
    for templates, release_yml, release_json, label in bad_release_fixtures:
        problems = validate_release_texts(release_good[0], release_yml, release_json, templates)
        if not problems:
            print(f"SELF-TEST FAIL: {label} drift was accepted")
            return 1
        print(f"SELF-TEST OK: rejected {label}")

    print("SELF-TEST OK: stable and prerelease identity fixtures")
    return 0


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=ROOT, help=argparse.SUPPRESS)
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    sys.exit(self_test() if args.self_test else main(args.root.resolve()))
