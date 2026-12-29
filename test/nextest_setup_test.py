#!/usr/bin/env python3
"""Regression tests for the cargo-nextest isolate-state setup script."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import tomllib
import unittest

ROOT = Path(__file__).resolve().parents[1]
CONFIG = ROOT / ".config" / "nextest.toml"


def setup_command():
    with CONFIG.open("rb") as config_file:
        config = tomllib.load(config_file)
    command = config["scripts"]["setup"]["isolate-state"]["command"]
    if (not isinstance(command, list) or len(command) != 3 or
            command[:2] != ["sh", "-c"] or not isinstance(command[2], str)):
        raise AssertionError("isolate-state command must be ['sh', '-c', <script>]")
    return command[2]


def run(script, tmpdir, path_prefix=None, env_path=None):
    env = os.environ.copy()
    path = env.get("PATH", "")
    if path_prefix is not None:
        path = f"{path_prefix}{os.pathsep}{path}"
    if env_path is None:
        env_path = Path(tmpdir) / "env"
    env.update({
        "PATH": path,
        "TMPDIR": str(tmpdir),
        "NEXTEST_ENV": str(env_path),
    })
    return subprocess.run(
        ["sh", "-c", script], env=env, stdout=subprocess.PIPE,
        stderr=subprocess.PIPE, timeout=10,
    )


class NextestSetupTests(unittest.TestCase):
    def temporary_directory(self):
        directory = tempfile.TemporaryDirectory()
        Path(directory.name).chmod(0o700)
        self.addCleanup(directory.cleanup)
        return Path(directory.name)

    def test_vanishing_entry_does_not_fail_setup(self):
        tmpdir = self.temporary_directory()
        stub_dir = tmpdir / "bin"
        stub_dir.mkdir()
        find_stub = stub_dir / "find"
        find_stub.write_text(
            "#!/bin/sh\n"
            'echo "find: \'$TMPDIR/vanished\': No such file or directory" >&2\n'
            "exit 1\n",
            encoding="utf-8",
        )
        find_stub.chmod(0o700)

        result = run(setup_command(), tmpdir, stub_dir)

        self.assertEqual(result.returncode, 0, result.stderr.decode())
        lines = (tmpdir / "env").read_text(encoding="utf-8").splitlines()
        self.assertEqual(len(lines), 7)
        self.assertTrue(lines[0].startswith("XDG_STATE_HOME="))
        state_dir = Path(lines[0].removeprefix("XDG_STATE_HOME="))
        self.assertEqual(state_dir.parent, tmpdir)
        self.assertTrue(state_dir.name.startswith("thegn-nextest-state."))
        # THEGN_STATE_DIR outranks XDG_STATE_HOME: a shared non-empty value would
        # defeat every test that isolates itself with a private XDG_STATE_HOME.
        self.assertEqual(lines[1], "THEGN_STATE_DIR=")
        self.assertEqual(lines[2], "THEGN_SANDBOX_BACKEND=none")
        self.assertEqual(lines[3], "RUST_MIN_STACK=8388608")
        self.assertEqual(lines[4], f"GIT_CONFIG_GLOBAL={state_dir}/gitconfig")
        self.assertEqual(lines[5], "GIT_CONFIG_NOSYSTEM=1")
        self.assertEqual(lines[6], "GIT_TERMINAL_PROMPT=0")
        self.assertTrue(state_dir.is_dir())

    def test_stale_dirs_are_still_swept(self):
        tmpdir = self.temporary_directory()
        stale_dir = tmpdir / "thegn-nextest-state.old"
        fresh_dir = tmpdir / "thegn-nextest-state.new"
        stale_dir.mkdir()
        fresh_dir.mkdir()
        old_time = stale_dir.stat().st_mtime - 2 * 24 * 60 * 60
        os.utime(stale_dir, (old_time, old_time))

        result = run(setup_command(), tmpdir)

        self.assertEqual(result.returncode, 0, result.stderr.decode())
        self.assertFalse(stale_dir.exists())
        self.assertTrue(fresh_dir.is_dir())
        created_dirs = list(tmpdir.glob("thegn-nextest-state.*"))
        self.assertEqual(len(created_dirs), 2)
        env_lines = (tmpdir / "env").read_text(encoding="utf-8").splitlines()
        self.assertEqual(len(env_lines), 7)
        self.assertEqual(env_lines[2], "THEGN_SANDBOX_BACKEND=none")

    def test_isolates_global_git_config(self):
        tmpdir = self.temporary_directory()

        result = run(setup_command(), tmpdir)

        self.assertEqual(result.returncode, 0, result.stderr.decode())
        env_lines = (tmpdir / "env").read_text(encoding="utf-8").splitlines()
        setup_env = dict(line.split("=", 1) for line in env_lines)
        state_dir = Path(setup_env["XDG_STATE_HOME"])
        gitconfig = Path(setup_env["GIT_CONFIG_GLOBAL"])
        self.assertEqual(setup_env["GIT_CONFIG_NOSYSTEM"], "1")
        self.assertEqual(setup_env["GIT_TERMINAL_PROMPT"], "0")
        self.assertEqual(gitconfig.relative_to(state_dir), Path("gitconfig"))
        self.assertTrue(gitconfig.is_file())
        gitconfig_text = gitconfig.read_text(encoding="utf-8")
        self.assertNotIn("gpgsign", gitconfig_text)
        self.assertNotIn("hooksPath", gitconfig_text)

        git = shutil.which("git")
        if git is None:
            self.skipTest("git is unavailable; global config file was checked")
        for key, expected in (
            ("user.email", "test@thegn.invalid"),
            ("init.defaultBranch", "main"),
        ):
            with self.subTest(key=key):
                config_result = subprocess.run(
                    [git, "config", "--file", str(gitconfig), "--get", key],
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                    timeout=10,
                )
                self.assertEqual(config_result.returncode, 0, config_result.stderr)
                self.assertEqual(config_result.stdout.strip(), expected)

    def test_global_gitconfig_overrides_hostile_home(self):
        git = shutil.which("git")
        if git is None:
            self.skipTest("git is unavailable")
        tmpdir = self.temporary_directory()
        fake_home = tmpdir / "home"
        fake_home.mkdir()
        (fake_home / ".gitconfig").write_text(
            "[commit]\n\tgpgsign = true\n[core]\n\thooksPath = /nonexistent\n",
            encoding="utf-8",
        )

        result = run(setup_command(), tmpdir)

        self.assertEqual(result.returncode, 0, result.stderr.decode())
        setup_env = dict(
            line.split("=", 1)
            for line in (tmpdir / "env").read_text(encoding="utf-8").splitlines()
        )
        repo = tmpdir / "repo"
        repo.mkdir()
        env = os.environ.copy()
        env.update(setup_env)
        env["HOME"] = str(fake_home)
        init_result = subprocess.run(
            [git, "init", "-q"],
            cwd=repo,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=10,
        )
        self.assertEqual(init_result.returncode, 0, init_result.stderr)
        commit_result = subprocess.run(
            [git, "commit", "--allow-empty", "-qm", "x"],
            cwd=repo,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=10,
        )
        self.assertEqual(commit_result.returncode, 0, commit_result.stderr)

    def test_mktemp_failure_still_fails(self):
        parent = self.temporary_directory()
        missing_tmpdir = parent / "missing"

        env_path = parent / "env"
        result = run(setup_command(), missing_tmpdir, env_path=env_path)

        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(env_path.exists())

    def test_forces_no_reachable_podman_backend(self):
        tmpdir = self.temporary_directory()

        result = run(setup_command(), tmpdir)

        self.assertEqual(result.returncode, 0, result.stderr.decode())
        env_lines = (tmpdir / "env").read_text(encoding="utf-8").splitlines()
        self.assertIn("THEGN_SANDBOX_BACKEND=none", env_lines)


if __name__ == "__main__":
    unittest.main()
