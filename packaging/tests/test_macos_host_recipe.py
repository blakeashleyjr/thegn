"""Mac host recipe: launchd plist rendering, bind scope and starter config."""

from __future__ import annotations

import importlib.util
import os
import plistlib
import subprocess
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
RECIPE = ROOT / "packaging" / "macos-host"
RENDER = RECIPE / "render.py"
TEMPLATE = RECIPE / "thegn-serve.plist.tmpl"


def load_render():
    spec = importlib.util.spec_from_file_location("macos_host_render", RENDER)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class MacHostRecipeTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.render = load_render()
        cls.template = TEMPLATE.read_text(encoding="utf-8")

    def plist(self, **overrides) -> dict:
        args = {"binary": "/opt/homebrew/bin/thegn", "home": "/Users/build-host-1"}
        args.update(overrides)
        return plistlib.loads(self.render.render_plist(self.template, **args).encode("utf-8"))

    def test_agent_starts_at_login_and_is_kept_alive(self):
        plist = self.plist()
        self.assertEqual(plist["Label"], "com.github.blakeashleyjr.thegn-serve")
        self.assertIs(plist["RunAtLoad"], True)
        self.assertIs(plist["KeepAlive"], True)
        self.assertGreaterEqual(plist["ThrottleInterval"], 5)
        self.assertEqual(plist["Umask"], 0o077)

    def test_agent_is_not_resource_limited_as_a_background_job(self):
        # Panes, agents and builds run under this job; launchd limits Background jobs.
        self.assertEqual(self.plist()["ProcessType"], "Standard")

    def test_serves_on_loopback_without_printing_a_pairing_url(self):
        plist = self.plist()
        self.assertEqual(
            plist["ProgramArguments"],
            ["/opt/homebrew/bin/thegn", "serve", "--no-pair-url", "--bind", "127.0.0.1:5380"],
        )

    def test_state_config_and_log_paths_are_dedicated(self):
        plist = self.plist()
        env = plist["EnvironmentVariables"]
        self.assertEqual(env["HOME"], "/Users/build-host-1")
        self.assertEqual(env["XDG_STATE_HOME"], "/Users/build-host-1/.thegn-serve/state")
        self.assertEqual(env["THEGN_CONFIG_DIR"], "/Users/build-host-1/.thegn-serve/config")
        self.assertEqual(env["THEGN_DIR"], "/Users/build-host-1/.thegn-serve/home")
        self.assertEqual(env["XDG_RUNTIME_DIR"], "/Users/build-host-1/.thegn-serve/runtime")
        self.assertEqual(plist["WorkingDirectory"], env["XDG_STATE_HOME"])
        self.assertEqual(
            plist["StandardOutPath"], "/Users/build-host-1/Library/Logs/thegn-serve/serve.out.log"
        )
        self.assertEqual(
            plist["StandardErrorPath"], "/Users/build-host-1/Library/Logs/thegn-serve/serve.err.log"
        )

    def test_lan_and_wildcard_binds_are_refused(self):
        for bind in ("0.0.0.0:5380", "192.168.1.20:5380", "[::]:5380", "10.0.0.2:5380", "100.128.0.1:5380"):
            with self.assertRaises(self.render.RecipeError, msg=bind):
                self.plist(bind=bind)

    def test_tailnet_bind_needs_an_explicit_plaintext_opt_in(self):
        with self.assertRaises(self.render.RecipeError):
            self.plist(bind="100.101.102.103:5380")
        with self.assertRaises(self.render.RecipeError):
            self.plist(bind="100.101.102.103:5380", allow_tailnet_plaintext=True)
        plist = self.render.render_plist(
            self.template, binary="/opt/homebrew/bin/thegn", home="/Users/build-host-1",
            bind="100.101.102.103:5380", allow_tailnet_plaintext=True,
            local_tailnet_addresses={"100.101.102.103"},
        )
        plist = plistlib.loads(plist.encode("utf-8"))
        self.assertEqual(
            plist["ProgramArguments"][3:],
            ["--bind", "100.101.102.103:5380", "--unsafe-allow-plaintext-non-loopback"],
        )
        self.assertEqual(self.render.bind_scope("[fd7a:115c:a1e0::1]:5380"), "tailnet")
        self.assertEqual(self.render.bind_scope("[::1]:5380"), "loopback")

    def test_paths_are_xml_escaped_and_must_be_absolute(self):
        plist = self.plist(home="/Users/a&b")
        self.assertEqual(plist["EnvironmentVariables"]["HOME"], "/Users/a&b")
        with self.assertRaises(self.render.RecipeError):
            self.plist(binary="thegn")

    def test_bind_requires_core_socket_address_syntax_and_local_tailnet_membership(self):
        for bind in ("localhost:5380", "::1:5380", "[127.0.0.1]:5380", "127.0.0.1:５３８０",
                     "[fe80::1%en0]:5380", "127.0.0.01:5380"):
            with self.subTest(bind=bind), self.assertRaises(self.render.RecipeError):
                self.render.bind_scope(bind)
        with self.assertRaises(self.render.RecipeError):
            self.render.serve_extra_args("100.70.1.2:5380", True, {"100.70.1.3"})

    def test_template_has_no_unrendered_markers_after_render(self):
        rendered = self.render.render_plist(
            self.template, binary="/usr/local/bin/thegn", home="/Users/build-host-1"
        )
        self.assertNotRegex(rendered, r"@[A-Z_]+@")

    def test_starter_config_selects_the_login_keychain_key_source(self):
        config = tomllib.loads(self.render.render_config(keychain_account="build-host-1"))
        self.assertEqual(config["secrets"]["key_source"], "keychain:build-host-1")
        self.assertEqual(config["serve"]["bind"], "127.0.0.1:5380")
        with self.assertRaises(self.render.RecipeError):
            self.render.render_config(keychain_account='bad"name')
        with self.assertRaises(self.render.RecipeError):
            self.render.render_config(keychain_account="build-host-1", bind="0.0.0.0:5380")

    def test_cli_refuses_a_lan_bind_with_status_2(self):
        result = subprocess.run(
            [sys.executable, "-B", str(RENDER), "plist", "--binary", "/x/thegn", "--home", "/Users/build-host-1",
             "--bind", "192.168.1.20:5380"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(result.returncode, 2)
        self.assertIn("neither loopback nor a tailnet", result.stderr)

    def test_scripts_parse_and_stay_on_macos(self):
        for script in ("install.sh", "smoke.sh"):
            path = RECIPE / script
            subprocess.run(["bash", "-n", str(path)], check=True)
            self.assertIn('[ "$(uname -s)" = Darwin ]', path.read_text(encoding="utf-8"))

    def test_smoke_warns_only_when_system_sleep_is_enabled(self):
        # The rest of smoke.sh needs a real Mac, so run its own sleep check alone.
        smoke = (RECIPE / "smoke.sh").read_text(encoding="utf-8")
        start = smoke.index("# 0 is never")
        check = smoke[start : smoke.index('if [ "$restart_check" = true ]', start)]
        helper = next(line for line in smoke.splitlines() if line.startswith("pass() {"))
        script = f"set -euo pipefail\n{helper}\n{check}echo smoke-continued\n"
        warning = "warning: this Mac sleeps after 10 idle minutes; run: sudo pmset -a sleep 0"
        disabled = "ok: system sleep is disabled"
        for settings, enabled in (
            (" sleep                10", True),
            (" sleep                0", False),
            (" SleepDisabled        1\n sleep                10", False),
        ):
            with self.subTest(settings=settings), tempfile.TemporaryDirectory() as tmp:
                pmset = Path(tmp) / "pmset"
                pmset.write_text(
                    f"#!/bin/sh\n[ \"$*\" = -g ] || exit 1\ncat <<'END'\n{settings}\nEND\n",
                    encoding="utf-8",
                )
                pmset.chmod(0o755)
                result = subprocess.run(
                    ["bash", "-c", script],
                    env={**os.environ, "PATH": f"{tmp}{os.pathsep}{os.environ['PATH']}"},
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("smoke-continued", result.stdout)
                self.assertEqual(result.stderr.strip(), warning if enabled else "")
                self.assertEqual(disabled in result.stdout, not enabled)

    def test_install_never_puts_the_seal_key_on_a_command_line(self):
        install = (RECIPE / "install.sh").read_text(encoding="utf-8")
        self.assertIn("| security -i", install)
        self.assertNotRegex(install, r"security add-generic-password[^\n]*-w \"?\$key")
        self.assertNotIn("add-generic-password -U", install)
        self.assertIn("another installer created the login Keychain item", install)

    def test_install_fails_closed_and_upgrade_tracks_explicit_bind_and_account(self):
        install = (RECIPE / "install.sh").read_text(encoding="utf-8")
        self.assertIn("login Keychain lookup failed or was ambiguous", install)
        self.assertIn("selects a different key source; repair it before installing", install)
        self.assertIn("if [ \"$bind_explicit\" = false ]", install)
        self.assertIn("if [ \"$account_explicit\" = false ]", install)
        self.assertIn("install -m 0600 \"$rendered_config\"", install)

    def run_install_with_fakes(self, *args: str, launchctl: str, security: str):
        """Run install.sh with fake macOS tools; return the result, files left in HOME and calls."""
        with tempfile.TemporaryDirectory() as tmp:
            bin_dir = Path(tmp) / "bin"
            home = Path(tmp) / "home"
            calls = Path(tmp) / "calls"
            bin_dir.mkdir()
            home.mkdir()
            fakes = {
                "uname": "echo Darwin",
                "id": 'if [ "$1" = -un ]; then echo build-host-1; else echo 501; fi',
                "launchctl": f'echo "launchctl $*" >>"$FAKE_CALLS"\n{launchctl}',
                "security": f'echo "security $*" >>"$FAKE_CALLS"\n{security}',
                "thegn": "exit 0",
            }
            for name, body in fakes.items():
                fake = bin_dir / name
                fake.write_text(f"#!/bin/sh\n{body}\n", encoding="utf-8")
                fake.chmod(0o755)
            env = {
                **os.environ,
                "PATH": f"{bin_dir}{os.pathsep}{os.environ['PATH']}",
                "HOME": str(home),
                "USER": "build-host-1",
                "FAKE_CALLS": str(calls),
            }
            result = subprocess.run(
                ["bash", str(RECIPE / "install.sh"), "--binary", str(bin_dir / "thegn"), *args],
                capture_output=True,
                text=True,
                check=False,
                env=env,
            )
            recorded = calls.read_text(encoding="utf-8").splitlines() if calls.exists() else []
            return result, list(home.rglob("*")), recorded

    def test_install_without_a_gui_session_stops_before_changing_anything(self):
        for args in ((), ("--upgrade",)):
            with self.subTest(args=args):
                result, left_behind, calls = self.run_install_with_fakes(
                    *args, launchctl="exit 113", security="exit 0"
                )
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn("no GUI login session", result.stderr)
                self.assertIn("Screen Sharing", result.stderr)
                self.assertIn("security unlock-keychain", result.stderr)
                self.assertEqual(left_behind, [])
                self.assertEqual(calls, ["launchctl print gui/501"])

    def test_install_with_a_locked_keychain_stops_before_changing_anything(self):
        result, left_behind, calls = self.run_install_with_fakes(
            launchctl="exit 0", security='echo "User interaction is not allowed." >&2; exit 36'
        )
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("User interaction is not allowed.", result.stderr)
        self.assertIn("Screen Sharing", result.stderr)
        self.assertIn("security unlock-keychain", result.stderr)
        self.assertEqual(left_behind, [])
        self.assertEqual(len(calls), 2)
        self.assertEqual(calls[0], "launchctl print gui/501")
        self.assertRegex(calls[1], r"^security show-keychain-info .*/login\.keychain-db$")


if __name__ == "__main__":
    unittest.main()
