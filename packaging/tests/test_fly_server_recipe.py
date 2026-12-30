"""Fly server recipe: the first-boot seed gives clients one working remote path."""

from __future__ import annotations

import ipaddress
import tomllib
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
RECIPE = ROOT / "packaging" / "fly-server" / "fly.toml"
RUNBOOK = ROOT / "docs" / "nix-packages.md"
# The `[serve] bind` default (crates/thegn-core/src/config_daemon.rs).
DEFAULT_BIND = "127.0.0.1:5380"


def remote_listeners(seed: dict) -> list[str]:
    """The control listeners in a server config that a remote client can reach."""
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
        cls.recipe = tomllib.loads(RECIPE.read_text(encoding="utf-8"))
        cls.seed = tomllib.loads(cls.recipe["env"]["THEGN_CONFIG_SEED"])

    def test_seed_enables_one_remote_listener(self):
        self.assertEqual(["iroh-relay"], remote_listeners(self.seed))

    def test_relay_listener_can_start(self):
        # `serve` refuses relay mode off the dev channel and with relay = "off".
        self.assertEqual("dev", self.recipe["env"]["THEGN_CHANNEL"])
        iroh = self.seed["serve"]["iroh"]
        self.assertIn(iroh["relay"], ("n0", "custom"))
        self.assertEqual(iroh["relay"] == "custom", bool(iroh.get("relay_urls")))

    def test_recipe_exposes_no_public_service(self):
        self.assertNotIn("services", self.recipe)
        self.assertNotIn("http_service", self.recipe)

    def test_runbook_pairs_over_the_relay_listener(self):
        runbook = RUNBOOK.read_text(encoding="utf-8")
        for step in ("pair direct new", "fly ssh sftp get", "pair direct redeem", "pair direct me"):
            self.assertIn(step, runbook)
        # The documented grant for the connection check is read only.
        self.assertIn("--scope read --label desktop", runbook)
        self.assertNotIn("TS_AUTHKEY", runbook)


if __name__ == "__main__":
    unittest.main()
