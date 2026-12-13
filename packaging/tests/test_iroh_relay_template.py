"""Self-hosted iroh-relay packaging: template rendering, version pin and unit hardening.

The relay pin must track the `iroh-relay` crate in Cargo.lock: bumping iroh there
fails `test_relay_pin_matches_cargo_lock` until packaging/iroh-relay is bumped too.
"""

from __future__ import annotations

import configparser
import importlib.util
import re
import subprocess
import sys
import tomllib
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
RELAY = ROOT / "packaging" / "iroh-relay"
TEMPLATE = RELAY / "config.toml.tmpl"
UNIT = RELAY / "iroh-relay.service"
README = RELAY / "README.md"
RENDER = RELAY / "render.py"


def load_render():
    spec = importlib.util.spec_from_file_location("iroh_relay_render", RENDER)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def lock_version(name: str) -> str:
    lock = tomllib.loads((ROOT / "Cargo.lock").read_text(encoding="utf-8"))
    versions = [
        package["version"]
        for package in lock.get("package", [])
        if package["name"] == name and package.get("source", "").startswith("registry+")
    ]
    if len(versions) != 1:
        raise AssertionError(f"expected exactly one registry {name} in Cargo.lock, found {versions}")
    return versions[0]


class IrohRelayTemplateTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.render = load_render()
        cls.template = TEMPLATE.read_text(encoding="utf-8")

    def rendered(self) -> str:
        return self.render.render(self.template, "relay.example.net", "ops@example.net")

    def test_renders_with_hostname(self):
        config = tomllib.loads(self.rendered())
        self.assertEqual(config["tls"]["hostname"], "relay.example.net")
        self.assertEqual(config["tls"]["contact"], "ops@example.net")
        self.assertEqual(config["tls"]["cert_mode"], "LetsEncrypt")
        self.assertEqual(config["relay_urls"], ["https://relay.example.net/"])
        self.assertIs(config["enable_quic_addr_discovery"], True)
        self.assertTrue(config["metrics_bind_addr"].startswith("127.0.0.1:"))
        self.assertEqual(
            config["limits"]["client"]["rx"],
            {"bytes_per_second": 1048576, "max_burst_bytes": 5242880},
        )
        # Default access (everyone); any lock-down is an explicit owner choice.
        self.assertNotIn("access", config)

    def test_shared_token_mode_requires_environment_secret(self):
        token_template = self.template.replace("# access.shared_token = []", "access.shared_token = []")
        config = tomllib.loads(self.render.render(token_template, "relay.example.net", "ops@example.net"))
        self.assertEqual(config["access"]["shared_token"], [])
        self.assertIn("EnvironmentFile=-/etc/iroh-relay/env", UNIT.read_text(encoding="utf-8"))
        self.assertIn("refuses to start if the secret is missing", self.template)

    def test_no_placeholder_left(self):
        self.assertNotIn("@@", self.rendered())
        self.assertEqual(set(re.findall(r"@@([A-Z_]+)@@", self.template)), {"HOSTNAME", "CONTACT"})

    def test_rejects_bad_input(self):
        for hostname in ("", "https://x", "x:443", "a b", 'x"y', "1.2.3.4", "relay", "relay.example.com/", "::1"):
            with self.subTest(hostname=hostname), self.assertRaises(ValueError):
                self.render.render(self.template, hostname, "ops@example.net")
        for contact in ("ops.example.net", "a@b@c", "o ps@example.net", 'o"ps@example.net', ""):
            with self.subTest(contact=contact), self.assertRaises(ValueError):
                self.render.render(self.template, "relay.example.net", contact)

    def test_leftover_placeholder_raises(self):
        with self.assertRaisesRegex(ValueError, "@@OTHER@@"):
            self.render.render(self.template + '\nextra = "@@OTHER@@"\n', "relay.example.net", "ops@example.net")

    def test_cli_renders_to_stdout(self):
        ok = subprocess.run(
            [sys.executable, "-B", str(RENDER), "--hostname", "relay.example.net", "--contact", "ops@example.net"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(ok.returncode, 0, ok.stderr)
        self.assertEqual(tomllib.loads(ok.stdout)["tls"]["hostname"], "relay.example.net")

        bad = subprocess.run(
            [sys.executable, "-B", str(RENDER), "--hostname", "https://x", "--contact", "ops@example.net"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(bad.returncode, 2)
        self.assertEqual(bad.stdout, "")
        self.assertIn("invalid hostname", bad.stderr)

    def test_relay_pin_matches_cargo_lock(self):
        relay = lock_version("iroh-relay")
        self.assertEqual(relay, lock_version("iroh"), "iroh and iroh-relay versions diverged in Cargo.lock")
        header = re.match(r"# iroh-relay (\S+) config", self.template)
        self.assertIsNotNone(header, "config.toml.tmpl must start with '# iroh-relay <version> config'")
        self.assertEqual(header.group(1), relay, "bump the version in packaging/iroh-relay/config.toml.tmpl")
        readme = README.read_text(encoding="utf-8")
        pins = re.findall(r"cargo install iroh-relay --version =(\S+)", readme)
        self.assertEqual(pins, [relay], "bump the cargo install pin in packaging/iroh-relay/README.md")
        self.assertIn(f"currently {relay}", readme)

    def test_unit_has_hardening_keys(self):
        parser = configparser.ConfigParser(interpolation=None, strict=False)
        parser.optionxform = str
        parser.read_string(UNIT.read_text(encoding="utf-8"))
        service = parser["Service"]
        expected = {
            "DynamicUser": "yes",
            "NoNewPrivileges": "yes",
            "ProtectSystem": "strict",
            "ReadOnlyPaths": "/",
            "ProtectHome": "yes",
            "PrivateTmp": "yes",
            "PrivateDevices": "yes",
            "StateDirectory": "iroh-relay",
            "CapabilityBoundingSet": "CAP_NET_BIND_SERVICE",
            "AmbientCapabilities": "CAP_NET_BIND_SERVICE",
        }
        for key, value in expected.items():
            with self.subTest(key=key):
                self.assertEqual(service.get(key), value)
        self.assertIn("--config-path /etc/iroh-relay/config.toml", service["ExecStart"])
        self.assertEqual(
            parser["Unit"]["ConditionFileNotEmpty"], "/etc/iroh-relay/config.toml"
        )
        self.assertNotIn("User", service)
        self.assertEqual(parser["Install"]["WantedBy"], "multi-user.target")

    def test_readme_has_three_deploy_commands(self):
        readme = README.read_text(encoding="utf-8")
        self.assertIn("render.py --hostname", readme)
        self.assertIn("/etc/systemd/system/iroh-relay.service", readme)
        self.assertIn("systemctl enable --now iroh-relay", readme)
        self.assertIn("check.sh https://", readme)


if __name__ == "__main__":
    unittest.main()
