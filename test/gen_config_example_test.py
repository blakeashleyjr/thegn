#!/usr/bin/env python3
"""Hermetic tests for scripts/gen_config_example.py."""

import contextlib
import importlib.util
import io
from pathlib import Path
import shutil
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts" / "gen_config_example.py"
SPEC = importlib.util.spec_from_file_location("gen_config_example", SCRIPT)
generator = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(generator)


class GenConfigExampleTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.fragments = Path(temporary.name) / "example"
        self.output = Path(temporary.name) / "config.toml.example"

    def run_main(self, *flags):
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            code = generator.main([*flags, "--fragments", str(self.fragments), "--output", str(self.output)])
        return code, stderr.getvalue()

    def write_fragments(self, **contents):
        self.fragments.mkdir()
        for name, data in contents.items():
            (self.fragments / f"{name.removeprefix('f').replace('__', '-')}.toml").write_bytes(data)

    def assert_rejected(self, message):
        for flags in ([], ["--check"]):
            code, stderr = self.run_main(*flags)
            self.assertEqual(code, 2)
            self.assertEqual(stderr, f"gen_config_example: {message}\n")
        self.assertFalse(self.output.exists())

    def test_clean_tree_check_passes(self):
        self.assertEqual(generator.main(["--check"]), 0)

    def test_mutated_fragment_check_fails(self):
        shutil.copytree(generator.FRAGMENTS, self.fragments)
        self.assertEqual(self.run_main(), (0, ""))
        self.assertEqual(self.run_main("--check"), (0, ""))
        before = self.output.read_bytes()
        victim = sorted(self.fragments.iterdir())[3]
        victim.write_bytes(victim.read_bytes() + b"# drift\n")
        code, stderr = self.run_main("--check")
        self.assertEqual(code, 1)
        self.assertIn("is stale; run `just config-example`", stderr)
        self.assertEqual(self.output.read_bytes(), before, "--check must not write")

    def test_missing_output_is_stale(self):
        self.write_fragments(f000__preamble=b"a = 1\n")
        self.assertEqual(self.run_main("--check")[0], 1)
        self.assertFalse(self.output.exists())

    def test_write_then_check_round_trips(self):
        # Created out of order, with bytes text mode would translate.
        self.write_fragments(f010__ui=b"[ui]\r\n# \xe2\x94\x80\n", f000__preamble=b"a = 1\n\n")
        self.assertEqual(self.run_main(), (0, ""))
        self.assertEqual(self.output.read_bytes(), b"a = 1\n\n[ui]\r\n# \xe2\x94\x80\n")
        self.assertEqual(self.run_main("--check"), (0, ""))

    def test_rejects_empty_directory(self):
        self.write_fragments()
        self.assert_rejected(f"no fragments in {self.fragments}")

    def test_rejects_missing_trailing_newline(self):
        self.write_fragments(f000__preamble=b"a = 1")
        self.assert_rejected("000-preamble.toml: fragment must end with a newline")

    def test_rejects_duplicate_prefix(self):
        self.write_fragments(f010__log=b"[log]\n", f010__ui=b"[ui]\n")
        self.assert_rejected("010-log.toml and 010-ui.toml share order prefix 010")

    def test_rejects_misnamed_fragment(self):
        self.write_fragments(f10__ui=b"[ui]\n")
        self.assert_rejected("10-ui.toml: fragment names must be NNN-<section>.toml")


if __name__ == "__main__":
    unittest.main()
