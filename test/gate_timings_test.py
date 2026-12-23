#!/usr/bin/env python3
"""THEGN_GATE_TIMINGS=1 adds timing flags to the gate only when set (THE-4212)."""

import os
from pathlib import Path
import shutil
import subprocess
import tomllib
import unittest

ROOT = Path(__file__).resolve().parents[1]
CONFIG = ROOT / ".config" / "nextest.toml"
CLIPPY = "cargo clippy --workspace --all-targets"
NEXTEST = "cargo nextest run --workspace"


def just_dry_run(recipe, timings):
    just = shutil.which("just")
    if just is None:
        raise AssertionError("just not found on PATH")
    env = os.environ.copy()
    env.pop("THEGN_GATE_TIMINGS", None)
    if timings is not None:
        env["THEGN_GATE_TIMINGS"] = timings
    result = subprocess.run(
        [just, "--justfile", str(ROOT / "justfile"), "--working-directory", str(ROOT),
         "--dry-run", "--no-deps", recipe],
        env=env, capture_output=True, text=True, timeout=30, check=False)
    if result.returncode != 0:
        raise AssertionError(f"just {recipe} failed: {result.stderr}")
    return result.stdout + result.stderr


def line_with(output, needle):
    for line in output.splitlines():
        if needle in line:
            return line
    raise AssertionError(f"no line containing {needle!r} in:\n{output}")


class GateTimingsTest(unittest.TestCase):
    def test_lint_clippy_has_no_timings_by_default(self):
        out = just_dry_run("lint", None)
        self.assertNotIn("--timings", line_with(out, CLIPPY))
        self.assertIn('[ "" = 1 ]', out)
        self.assertNotIn('[ "1" = 1 ]', out)

    def test_lint_clippy_gets_timings_when_set(self):
        out = just_dry_run("lint", "1")
        self.assertIn('[ "1" = 1 ]', out)
        line = line_with(out, CLIPPY)
        self.assertIn("--timings", line)
        self.assertLess(line.index("--timings"), line.index(" -- -D warnings"))

    def test_test_nextest_unchanged_by_default(self):
        line = line_with(just_dry_run("test", None), NEXTEST)
        self.assertNotIn("--profile gate", line)
        self.assertNotIn("--timings", line)

    def test_test_nextest_uses_gate_profile_when_set(self):
        out = just_dry_run("test", "1")
        line = line_with(out, NEXTEST)
        self.assertIn("--profile gate", line)
        self.assertIn("--timings", line)
        self.assertIn('if [ "1" = 1 ]', out)
        self.assertIn("nextest/gate/junit.xml", out)

    def test_test_junit_guard_off_by_default(self):
        out = just_dry_run("test", None)
        self.assertIn('if [ "" = 1 ]', out)
        self.assertNotIn('if [ "1" = 1 ]', out)

    def test_other_values_do_not_enable(self):
        self.assertNotIn("--timings", line_with(just_dry_run("lint", "0"), CLIPPY))

    def test_gate_profile_junit_path(self):
        with CONFIG.open("rb") as config_file:
            config = tomllib.load(config_file)
        self.assertEqual(config["profile"]["gate"]["junit"]["path"], "junit.xml")


if __name__ == "__main__":
    unittest.main()
