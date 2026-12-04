#!/usr/bin/env python3
"""Keep the UI Tokio thread budget attached to the production runtime builder."""

from pathlib import Path
import re
import sys


SOURCE = Path("crates/thegn-host/src/main.rs")


def production_builder(source: str) -> str:
    start = source.find("let rt = tokio::runtime::Builder::new_multi_thread()")
    if start < 0:
        raise ValueError("production runtime builder not found")
    end = source.find(".build()", start)
    if end < 0:
        raise ValueError("production runtime builder has no .build()")
    return source[start:end]


def without_comments(source: str) -> str:
    return re.sub(r"(?m)//.*$", "", source)


def valid(source: str) -> bool:
    try:
        builder = without_comments(production_builder(source))
    except ValueError:
        return False
    return (
        builder.count(".worker_threads(CLIENT_RUNTIME_WORKER_THREADS)") == 1
        and builder.count(
            ".max_blocking_threads(CLIENT_RUNTIME_MAX_BLOCKING_THREADS)"
        )
        == 1
        and len(re.findall(r"\.worker_threads\s*\(", builder)) == 1
        and len(re.findall(r"\.max_blocking_threads\s*\(", builder)) == 1
    )


def self_test() -> bool:
    good = "let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(CLIENT_RUNTIME_WORKER_THREADS).max_blocking_threads(CLIENT_RUNTIME_MAX_BLOCKING_THREADS).build()"
    comment_only = "let rt = tokio::runtime::Builder::new_multi_thread() // .worker_threads(CLIENT_RUNTIME_WORKER_THREADS)\n.build()"
    overridden = good.replace(
        ".max_blocking_threads(CLIENT_RUNTIME_MAX_BLOCKING_THREADS)",
        ".max_blocking_threads(CLIENT_RUNTIME_MAX_BLOCKING_THREADS).max_blocking_threads(64)",
    )
    return valid(good) and not valid(comment_only) and not valid(overridden)


if not self_test():
    print("ERROR: runtime builder guard self-test failed")
    raise SystemExit(1)

if not valid(SOURCE.read_text()):
    print("ERROR: production UI runtime builder must set each bounded pool exactly once")
    raise SystemExit(1)

if len(sys.argv) > 1 and sys.argv[1] == "--self-test":
    print("runtime builder guard self-test passed")
