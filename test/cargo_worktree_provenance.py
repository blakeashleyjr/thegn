#!/usr/bin/env python3
"""Cargo A→B→A provenance probe for worktree-shared target roots.

Run through the Mac build bridge. The fixture uses two private Git worktrees,
one shared target root, distinct Rust API canaries, and records the test binary
hash plus the dep-info source path used by each passing test invocation.
"""

import hashlib
import os
from pathlib import Path
import subprocess
import tempfile


def run(argv, cwd=None, env=None):
    return subprocess.run(
        argv,
        cwd=cwd,
        env=env,
        check=True,
        capture_output=True,
        text=True,
        timeout=300,
    )


def git(repo, *args):
    return run(["git", *args], cwd=repo)


def write_canary(worktree, label):
    source = worktree / "src" / "lib.rs"
    source.write_text(
        f"pub mod canary_{label.lower()} {{ pub const API: &str = \"{label}\"; }}\n"
        f"#[cfg(test)] mod tests {{\n"
        f"    #[test] fn canary_{label.lower()}() {{\n"
        f"        assert_eq!(super::canary_{label.lower()}::API, \"{label}\");\n"
        "    }\n}\n",
        encoding="utf-8",
    )


def build_target(shared_root, worktree, isolated):
    if not isolated:
        return shared_root
    key = hashlib.sha256(os.fsencode(worktree)).hexdigest()[:16]
    return shared_root / f"worktree-{key}"


def exercise(worktree, label, target):
    env = dict(os.environ)
    env["CARGO_TARGET_DIR"] = str(target)
    result = run(
        [
            "cargo",
            "test",
            "--manifest-path",
            str(worktree / "Cargo.toml"),
            "--lib",
            "--",
            "--exact",
            f"tests::canary_{label.lower()}",
            "--nocapture",
        ],
        cwd=worktree,
        env=env,
    )
    output = result.stdout + result.stderr
    expected = f"test tests::canary_{label.lower()} ... ok"
    if expected not in output or "1 passed; 0 failed" not in output:
        raise AssertionError(f"expected one named canary test to pass:\n{output}")

    executables = [
        path
        for path in (target / "debug" / "deps").glob("cargo_worktree_canary-*")
        if path.is_file() and os.access(path, os.X_OK)
    ]
    if not executables:
        raise AssertionError(f"Cargo produced no executable test binary under {target}")
    executable = max(executables, key=lambda path: path.stat().st_mtime_ns)
    digest = hashlib.sha256(executable.read_bytes()).hexdigest()

    depinfos = sorted(
        (target / "debug" / "deps").glob("cargo_worktree_canary-*.d"),
        key=lambda path: path.stat().st_mtime_ns,
        reverse=True,
    )
    expected_source = os.fsencode(worktree / "src" / "lib.rs")
    matching = [path for path in depinfos if expected_source in path.read_bytes()]
    if not matching:
        raise AssertionError(
            f"no crate dep-info under {target} names {worktree / 'src/lib.rs'}"
        )
    depinfo = matching[0]
    print(f"{label}.test: {expected}")
    print(f"{label}.test_binary: {executable}")
    print(f"{label}.test_binary_sha256: {digest}")
    print(f"{label}.crate_depinfo: {depinfo}")
    print(f"{label}.depinfo_checkout: {worktree}")


def main():
    with tempfile.TemporaryDirectory(prefix="thegn-cargo-worktree-provenance-") as temporary:
        root = Path(temporary)
        repository = root / "source"
        repository.mkdir()
        git(repository, "init", "-q")
        git(repository, "config", "user.name", "Cargo Provenance Fixture")
        git(repository, "config", "user.email", "cargo-provenance@example.invalid")

        (repository / "src").mkdir()
        (repository / "Cargo.toml").write_text(
            '[package]\nname = "cargo-worktree-canary"\nversion = "0.1.0"\n'
            'edition = "2021"\n\n[lib]\npath = "src/lib.rs"\n',
            encoding="utf-8",
        )
        (repository / "src" / "lib.rs").write_text("// worktree fixture\n", encoding="utf-8")
        git(repository, "add", "Cargo.toml", "src/lib.rs")
        git(repository, "commit", "-qm", "fixture base")

        worktree_a = root / "worktree-a"
        worktree_b = root / "worktree-b"
        git(repository, "worktree", "add", "-q", str(worktree_a), "HEAD")
        git(repository, "worktree", "add", "-q", str(worktree_b), "HEAD")
        write_canary(worktree_a, "A")
        write_canary(worktree_b, "B")

        shared_root = root / "shared-target"
        print(f"toolchain.rustc: {run(['rustc', '-vV']).stdout.splitlines()[0]}")
        print(f"target.shared_root: {shared_root}")

        print("mode: raw shared CARGO_TARGET_DIR")
        for worktree, label in ((worktree_a, "A"), (worktree_b, "B"), (worktree_a, "A2")):
            # A2 exercises checkout A again with its original named canary.
            canary = "A" if label == "A2" else label
            exercise(worktree, canary, shared_root)

        print("mode: per-worktree target subdirectories under the same shared root")
        for worktree, label in ((worktree_a, "A"), (worktree_b, "B"), (worktree_a, "A2")):
            canary = "A" if label == "A2" else label
            exercise(worktree, canary, build_target(shared_root, worktree, True))

        print("verdict: all A→B→A tests passed with dep-info naming the active checkout")


if __name__ == "__main__":
    main()
