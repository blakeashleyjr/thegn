"""Fly server recipe and first-boot seed provide one working remote path."""

from __future__ import annotations

import ipaddress
import tomllib
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
RECIPE = ROOT / "packaging" / "fly-server"
FLY = RECIPE / "fly.toml"
IMAGE = ROOT / "nix" / "thegn-server-image.nix"
RUNBOOK = ROOT / "docs" / "nix-packages.md"
DEFAULT_BIND = "127.0.0.1:5380"


def remote_listeners(seed: dict) -> list[str]:
    """Return control listeners reachable by remote clients."""
    serve = seed.get("serve", {})
    found = []
    host = serve.get("bind", DEFAULT_BIND).rpartition(":")[0].strip("[]")
    if not ipaddress.ip_address(host).is_loopback:
        found.append("tcp")
    listen = serve.get("iroh", {}).get("listen", "off")
    if listen != "off":
        found.append(f"iroh-{listen}")
    return found


class FlyServerRecipeTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.fly = tomllib.loads(FLY.read_text(encoding="utf-8"))
        cls.seed = tomllib.loads(cls.fly["env"]["THEGN_CONFIG_SEED"])
        cls.packaged_seed = tomllib.loads((RECIPE / "config.toml").read_text(encoding="utf-8"))

    def test_seed_enables_one_remote_listener(self):
        self.assertEqual(["iroh-relay"], remote_listeners(self.seed))
        self.assertEqual("relay", self.seed["serve"]["iroh"]["listen"])
        self.assertEqual("n0", self.seed["serve"]["iroh"]["relay"])
        self.assertNotIn("bind", self.seed["serve"])
        self.assertNotIn("unsafe_allow_plaintext_non_loopback", self.seed["serve"])
        self.assertEqual(self.packaged_seed, self.seed)

    def test_health_checks_probe_the_seeded_health_bind(self):
        port = int(self.seed["serve"]["health_bind"].rsplit(":", 1)[1])
        for name, check in self.fly["checks"].items():
            with self.subTest(check=name):
                self.assertEqual(port, check["port"])

    def test_recipe_selects_the_dev_channel_and_shipped_seed(self):
        env = self.fly["env"]
        self.assertEqual("dev", env["THEGN_CHANNEL"])
        seed_path = env["THEGN_SERVER_SEED_CONFIG"]
        self.assertEqual("/etc/thegn/fly-server.toml", seed_path)
        image = IMAGE.read_text(encoding="utf-8")
        self.assertIn("cp ${../packaging/fly-server/config.toml} $out" + seed_path, image)
        self.assertIn("THEGN_SERVER_SEED_CONFIG:-", image)

    def test_recipe_exposes_no_public_service(self):
        self.assertNotIn("services", self.fly)
        self.assertNotIn("http_service", self.fly)

    def test_runbook_pairs_over_the_relay_listener(self):
        runbook = RUNBOOK.read_text(encoding="utf-8")
        for step in ("pair direct new", "fly ssh sftp get", "pair direct redeem", "pair direct me"):
            self.assertIn(step, runbook)
        self.assertIn("--scope read --label desktop", runbook)
        self.assertNotIn("TS_AUTHKEY", runbook)


if __name__ == "__main__":
    unittest.main()
