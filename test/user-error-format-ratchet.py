#!/usr/bin/env python3
"""Reject Rust debug formatting in selected user-visible error emitters."""

from pathlib import Path
import re
import sys


ROOT = Path(__file__).resolve().parents[1]
DEBUG_FORMAT = re.compile(r"\{(?:[A-Za-z_]\w*)?:(?:#)?\?\}|\{(?:#)?\?\}")
EMITTERS = (
    "outln!",
    "msg::error!",
    "msg::warn!",
    "msg::die!",
    "thegn_core::msg::error!",
    "thegn_core::msg::warn!",
    "thegn_core::msg::die!",
    "msg::error(",
    "msg::warn(",
    "msg::die(",
    "thegn_core::msg::error(",
    "thegn_core::msg::warn(",
    "thegn_core::msg::die(",
    "emit_json(",
    "crate::cmd::emit_json(",
)
FILES = (
    "crates/thegn-host/src/main.rs",
    "crates/thegn-host/src/cmd/agent_spawn.rs",
    "crates/thegn-host/src/cmd/doctor_share.rs",
    "crates/thegn-host/src/cmd/inbox.rs",
    "crates/thegn-host/src/config_startup.rs",
)


def emitter_arguments(source: str, marker: str, start: int) -> tuple[str, int] | None:
    open_at = source.find("(", start + len(marker) - 1)
    if open_at < 0:
        return None
    depth = 0
    in_string = False
    escaped = False
    for index in range(open_at, len(source)):
        char = source[index]
        if in_string:
            if escaped:
                escaped = False
            elif char == "\\":
                escaped = True
            elif char == '"':
                in_string = False
            continue
        if char == '"':
            in_string = True
        elif char == "(":
            depth += 1
        elif char == ")":
            depth -= 1
            if depth == 0:
                return source[open_at + 1 : index], index + 1
    return None


def has_debug_format(arguments: str) -> bool:
    return DEBUG_FORMAT.search(arguments) is not None


def violations(source: str) -> list[tuple[int, str]]:
    found = []
    for marker in EMITTERS:
        offset = 0
        while (start := source.find(marker, offset)) >= 0:
            parsed = emitter_arguments(source, marker, start)
            if parsed is None:
                offset = start + len(marker)
                continue
            arguments, end = parsed
            if has_debug_format(arguments):
                line = source.count("\n", 0, start) + 1
                found.append((line, marker))
            offset = end
    return found


def main() -> int:
    # Positive control: this rule must recognize both capture styles and pretty
    # debug formatting, so a future weakening cannot silently disable the guard.
    for sample in (
        'outln!("error: {:?}", error)',
        'msg::warn!("error: {value:?}", value = detail)',
        'msg::error(&format!("error: {value:#?}", value = detail))',
        'emit_json(serde_json::json!({"error": format!("{:#?}", error)}))',
    ):
        if not violations(sample):
            print(f"ERROR: user-error format guard misses positive control: {sample}")
            return 1

    problems = []
    for relative in FILES:
        path = ROOT / relative
        source = path.read_text(encoding="utf-8")
        problems.extend((relative, line, marker) for line, marker in violations(source))
    if problems:
        for path, line, marker in problems:
            print(f"ERROR: debug formatting in {marker} at {path}:{line}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
