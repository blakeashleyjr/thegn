"""Linux host recipe: systemd unit settings, admin environment and verification."""

from __future__ import annotations

import re
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
RECIPE = ROOT / "packaging" / "linux-host"
UNIT = RECIPE / "thegn-serve.service"
README = RECIPE / "README.md"
BINARY = "/usr/local/bin/thegn"


def parse_unit(text: str) -> dict[str, dict[str, list[str]]]:
    """Map section -> key -> values. systemd keys may repeat, so configparser does not fit."""
    sections: dict[str, dict[str, list[str]]] = {}
    current: dict[str, list[str]] | None = None
    for number, raw in enumerate(text.splitlines(), 1):
        line = raw.strip()
        if not line or line[0] in "#;":
            continue
        if line.startswith("[") and line.endswith("]"):
            current = sections.setdefault(line[1:-1], {})
            continue
        key, separator, value = line.partition("=")
        if current is None or not separator or line.endswith("\\"):
            raise ValueError(f"line {number}: unsupported unit syntax: {raw!r}")
        current.setdefault(key.strip(), []).append(value.strip())
    return sections


class LinuxHostRecipeTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.text = UNIT.read_text(encoding="utf-8")
        cls.unit = parse_unit(cls.text)
        cls.readme = README.read_text(encoding="utf-8")

    def one(self, key: str, section: str = "Service") -> str:
        values = self.unit[section].get(key, [])
        self.assertEqual(len(values), 1, f"{key}= must be set exactly once: {values}")
        return values[0]

    def environment(self) -> dict[str, str]:
        return dict(entry.split("=", 1) for entry in self.unit["Service"]["Environment"])

    def test_serves_as_the_thegn_user_without_printing_a_pairing_url(self):
        self.assertEqual(self.one("User"), "thegn")
        self.assertEqual(self.one("ExecStart").split(), [BINARY, "serve", "--no-pair-url"])
        self.assertEqual(self.one("WantedBy", "Install"), "multi-user.target")

    def test_private_directories_match_the_environment(self):
        self.assertEqual(self.one("StateDirectoryMode"), "0700")
        self.assertEqual(self.one("RuntimeDirectoryMode"), "0700")
        # systemd creates these below /var/lib and /run for system units.
        state = f"/var/lib/{self.one('StateDirectory')}"
        runtime = f"/run/{self.one('RuntimeDirectory')}"
        self.assertEqual(
            self.environment(),
            {"HOME": state, "XDG_STATE_HOME": state, "XDG_RUNTIME_DIR": runtime},
        )
        self.assertEqual(self.one("WorkingDirectory"), state)
        self.assertEqual(self.one("UMask"), "0077")

    def test_always_restarts_without_reaching_the_start_limit(self):
        self.assertEqual(self.one("Restart"), "always")
        # systemd's default limit is 5 starts in 10 seconds.
        self.assertGreater(int(self.one("RestartSec")) * 5, 10)
        for section in self.unit.values():
            self.assertFalse([key for key in section if key.startswith("StartLimit")])

    def test_file_and_memory_limits(self):
        soft, hard = map(int, self.one("LimitNOFILE").split(":"))
        self.assertGreaterEqual(soft, 8192)
        self.assertGreaterEqual(hard, soft)
        percent = re.fullmatch(r"(\d+)%", self.one("MemoryHigh"))
        self.assertIsNotNone(percent)
        self.assertTrue(50 <= int(percent[1]) < 100)
        self.assertEqual(self.one("OOMPolicy"), "continue")

    def test_readme_admin_function_uses_the_service_environment(self):
        block = re.search(r"^as_thegn\(\) \{\n(.*?)^\}", self.readme, re.M | re.S)
        self.assertIsNotNone(block)
        body = block[1]
        self.assertEqual(
            dict(re.findall(r"--setenv=(\w+)=(\S+)", body)), self.environment()
        )
        self.assertIn(f"--uid={self.one('User')} ", body)
        self.assertIn(f"--property=UMask={self.one('UMask')} ", body)
        # A transient unit removes its RuntimeDirectory= when it exits.
        self.assertNotIn("RuntimeDirectory", body)

    def test_readme_credential_name_is_consistent(self):
        self.assertIn("systemd-creds encrypt --name=thegn-seal ", self.readme)
        self.assertIn(
            "LoadCredentialEncrypted=thegn-seal:/etc/credstore.encrypted/thegn-seal", self.readme
        )
        self.assertIn("secrets.key_source systemd-creds:thegn-seal", self.readme)

    @unittest.skipUnless(shutil.which("systemd-analyze"), "systemd-analyze is not installed")
    def test_systemd_analyze_verify_passes(self):
        # verify also checks that the ExecStart= binary exists, so point it at a stub.
        with tempfile.TemporaryDirectory() as tmp:
            stub = Path(tmp) / "thegn"
            stub.write_text("#!/bin/sh\n", encoding="utf-8")
            stub.chmod(0o755)
            unit = Path(tmp) / UNIT.name
            unit.write_text(self.text.replace(BINARY, str(stub)), encoding="utf-8")
            result = subprocess.run(
                ["systemd-analyze", "verify", "--man=no", str(unit)],
                capture_output=True,
                text=True,
                check=False,
            )
        self.assertEqual(result.returncode, 0, result.stderr)
        # Unknown keys and bad values are only warnings, but they name the unit file.
        self.assertNotIn(UNIT.name, result.stderr)


if __name__ == "__main__":
    unittest.main()
