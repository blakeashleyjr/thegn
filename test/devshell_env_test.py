#!/usr/bin/env python3
"""The dev-shell hook keeps sccache and leaves workspace incremental on (THE-4233)."""

from pathlib import Path
import re
import unittest

FLAKE = Path(__file__).resolve().parent.parent / "flake.nix"
FORCED_OFF = re.compile(r"^(export\s+)?CARGO_INCREMENTAL\s*=\s*[\"']?0")


def dev_shell_hook(flake):
    """Return the body of `devShellHook = '' ... '';`."""
    m = re.search(r"devShellHook\s*=\s*''(.*?)\n\s*'';", flake, re.S)
    if not m:
        raise AssertionError("flake.nix has no devShellHook = '' ... ''; block")
    return m.group(1)


def code_lines(hook):
    return [l.strip() for l in hook.splitlines()
            if l.strip() and not l.strip().startswith("#")]


def forced_off_lines(hook):
    return [l for l in code_lines(hook) if FORCED_OFF.match(l)]


class DevShellEnvTests(unittest.TestCase):
    def setUp(self):
        self.hook = dev_shell_hook(FLAKE.read_text())

    def test_hook_is_found(self):
        self.assertIn("export THEGN_PRE_COMMIT_CONFIG", self.hook)

    def test_rustc_wrapper_is_sccache(self):
        self.assertIn("export RUSTC_WRAPPER=sccache", code_lines(self.hook))

    def test_incremental_not_forced_off(self):
        self.assertEqual(
            forced_off_lines(self.hook), [],
            "devShellHook must not force CARGO_INCREMENTAL=0; "
            "workspace crates build incrementally (THE-4233)")

    def test_detector_rejects_forced_off_fixture(self):
        fixture = ("devShellHook = ''\n  export THEGN_PRE_COMMIT_CONFIG=x\n"
                   "  export RUSTC_WRAPPER=sccache\n  export CARGO_INCREMENTAL=0\n'';\n")
        self.assertEqual(forced_off_lines(dev_shell_hook(fixture)),
                         ["export CARGO_INCREMENTAL=0"])
        commented = fixture.replace("export CARGO_INCREMENTAL=0", "# CARGO_INCREMENTAL=0")
        self.assertEqual(forced_off_lines(dev_shell_hook(commented)), [])


if __name__ == "__main__":
    unittest.main()
