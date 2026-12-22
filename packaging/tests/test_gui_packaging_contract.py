from __future__ import annotations

import stat
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]


class GuiPackagingContractTests(unittest.TestCase):
    def test_linux_desktop_entry_matches_nix_package_assertion(self) -> None:
        desktop = (ROOT / "gui/packaging/thegn-gui.desktop").read_text()
        package = (ROOT / "nix/thegn-gui.nix").read_text()

        exec_lines = [line for line in desktop.splitlines() if line.startswith("Exec=")]
        self.assertEqual(exec_lines, ["Exec=thegn-gui"])
        self.assertIn("grep -Fqx 'Exec=thegn-gui' \"$desktop\"", package)
        self.assertNotIn("grep -Fqx 'Exec=thegn-gui %U'", package)

    def test_documented_macos_staging_command_is_executable(self) -> None:
        readme = (ROOT / "gui/README.md").read_text()
        command = "packaging/gui/macos-app.sh --binary"
        script = ROOT / "packaging/gui/macos-app.sh"

        self.assertIn(command, readme)
        self.assertTrue(script.stat().st_mode & stat.S_IXUSR)


if __name__ == "__main__":
    unittest.main()
