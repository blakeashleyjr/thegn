"""Fly server recipe: the seed config enables exactly one remote listener."""

from __future__ import annotations

import tomllib
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
RECIPE = ROOT / "packaging" / "fly-server"
IMAGE = ROOT / "nix" / "thegn-server-image.nix"


class FlyServerRecipeTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.fly = tomllib.loads((RECIPE / "fly.toml").read_text())
        cls.seed = tomllib.loads((RECIPE / "config.toml").read_text())

    def test_seed_enables_one_remote_listener(self):
        serve = self.seed["serve"]
        self.assertEqual("relay", serve["iroh"]["listen"])
        self.assertEqual("n0", serve["iroh"]["relay"])
        # The TCP control backend keeps its loopback default.
        self.assertNotIn("bind", serve)
        self.assertNotIn("unsafe_allow_plaintext_non_loopback", serve)
        self.assertNotIn("services", self.fly)
        self.assertNotIn("http_service", self.fly)

    def test_health_checks_probe_the_seeded_health_bind(self):
        port = int(self.seed["serve"]["health_bind"].rsplit(":", 1)[1])
        for name, check in self.fly["checks"].items():
            with self.subTest(check=name):
                self.assertEqual(port, check["port"])

    def test_recipe_selects_the_dev_channel_and_the_shipped_seed(self):
        env = self.fly["env"]
        self.assertEqual("dev", env["THEGN_CHANNEL"])
        seed_path = env["THEGN_SERVER_SEED_CONFIG"]
        self.assertEqual("/etc/thegn/fly-server.toml", seed_path)
        image = IMAGE.read_text()
        self.assertIn(
            "cp ${../packaging/fly-server/config.toml} $out" + seed_path, image
        )
        self.assertIn("THEGN_SERVER_SEED_CONFIG:-", image)


if __name__ == "__main__":
    unittest.main()
