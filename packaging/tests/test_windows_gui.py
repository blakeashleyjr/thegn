from __future__ import annotations

import hashlib
import importlib.util
import json
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
import zipfile
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "packaging" / "windows_gui.py"
SPEC = importlib.util.spec_from_file_location("thegn_windows_gui", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
windows_gui = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = windows_gui
SPEC.loader.exec_module(windows_gui)


def _plain(text: str) -> str:
    """Lower-cased PowerShell error text without ANSI colour or console wrapping.

    PowerShell 7 colours and hard-wraps error records on a captured stream, which
    can split a message across lines; the assertions care about the words only.
    """
    return " ".join(re.sub(r"\x1b\[[0-9;]*m", "", text).lower().split())


class WindowsGuiPackageTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.gui = self.root / "thegn-gui.exe"
        self.daemon = self.root / "thegn.exe"
        self.gui.write_bytes(b"fixture GUI executable")
        self.daemon.write_bytes(b"fixture daemon executable")

    def test_archive_is_reproducible_and_records_payload_hashes(self) -> None:
        first = self.root / "first.zip"
        second = self.root / "second.zip"
        manifest = windows_gui.stage(self.gui, self.daemon, first, "1.2.3")
        windows_gui.stage(self.gui, self.daemon, second, "1.2.3")

        self.assertEqual(first.read_bytes(), second.read_bytes())
        with zipfile.ZipFile(first) as archive:
            self.assertEqual(sorted(archive.namelist()), archive.namelist())
            self.assertIn("bin/thegn-gui.exe", archive.namelist())
            self.assertIn("bin/thegn.exe", archive.namelist())
            self.assertIn("licenses/DejaVu", archive.namelist())
            self.assertIn("licenses/TwemojiMozilla.md", archive.namelist())
            embedded = json.loads(archive.read("MANIFEST.json"))
            self.assertEqual(manifest, embedded)
            for item in embedded["files"]:
                self.assertEqual(
                    item["sha256"], hashlib.sha256(archive.read(item["path"])).hexdigest()
                )
            self.assertTrue(all(info.date_time == (1980, 1, 1, 0, 0, 0) for info in archive.infolist()))

    def test_missing_executable_is_rejected_before_archive_creation(self) -> None:
        output = self.root / "missing.zip"
        with self.assertRaises(FileNotFoundError):
            windows_gui.stage(self.gui, self.root / "absent.exe", output, "1.2.3")
        self.assertFalse(output.exists())

    def test_archive_is_identical_for_lf_and_crlf_checkout_text(self) -> None:
        source_root = ROOT
        lf_root = self.root / "lf"
        crlf_root = self.root / "crlf"
        assets = (
            "LICENSE-APACHE",
            "LICENSE-MIT",
            "THIRD_PARTY_NOTICES.md",
            "gui/thegn-gfx/fonts/LICENSE-DejaVu",
            "gui/thegn-gfx/fonts/LICENSE-Twemoji.md",
            "packaging/windows-gui-README.txt",
        )
        for asset in assets:
            source = source_root / asset
            normalized = source.read_bytes().replace(b"\r\n", b"\n").replace(b"\r", b"\n")
            for checkout in (lf_root, crlf_root):
                destination = checkout / asset
                destination.parent.mkdir(parents=True, exist_ok=True)
                destination.write_bytes(normalized)
            crlf = crlf_root / asset
            crlf.write_bytes(normalized.replace(b"\n", b"\r\n"))

        lf_archive = self.root / "lf.zip"
        crlf_archive = self.root / "crlf.zip"
        windows_gui.stage(self.gui, self.daemon, lf_archive, "1.2.3", root=lf_root)
        windows_gui.stage(self.gui, self.daemon, crlf_archive, "1.2.3", root=crlf_root)
        self.assertEqual(lf_archive.read_bytes(), crlf_archive.read_bytes())


class WindowsGuiLaunchFixtureTests(unittest.TestCase):
    def test_production_observation_path_handles_greetings_errors_and_lost_observation(
        self,
    ) -> None:
        powershell = shutil.which("pwsh") or shutil.which("powershell")
        if powershell is None:
            self.skipTest("pwsh is required to exercise the production PowerShell observation path")
        module = ROOT / "packaging" / "windows_gui_observation.psm1"

        def run(script: str) -> subprocess.CompletedProcess[str]:
            return subprocess.run(
                [powershell, "-NoProfile", "-Command", script],
                check=False,
                capture_output=True,
                text=True,
            )

        quoted_module = str(module).replace("'", "''")
        greeting = run(
            f"Import-Module '{quoted_module}'; "
            "Get-WindowsGuiConnectionEvidence -Names @("
            "'', 'Done notification: Connected to the daemon') "
            "-PipePath '\\\\.\\pipe\\fixture' | ConvertTo-Json -Compress"
        )
        self.assertEqual(greeting.returncode, 0, greeting.stderr)
        self.assertTrue(json.loads(greeting.stdout)["Connected"])

        repeated_greeting = run(
            f"Import-Module '{quoted_module}'; "
            "Get-WindowsGuiConnectionEvidence -Names @("
            "'', 'Done notification: Connected to the daemon, repeated 3 times') "
            "-PipePath '\\\\.\\pipe\\fixture' | ConvertTo-Json -Compress"
        )
        self.assertEqual(repeated_greeting.returncode, 0, repeated_greeting.stderr)
        self.assertTrue(json.loads(repeated_greeting.stdout)["Connected"])

        selected_pipe = run(
            f"Import-Module '{quoted_module}'; "
            "Get-WindowsGuiConnectionEvidence -Names @("
            "'', 'Error notification: daemon: \\\\.\\pipe\\fixture refused') "
            "-PipePath '\\\\.\\pipe\\fixture' | ConvertTo-Json -Compress"
        )
        self.assertEqual(selected_pipe.returncode, 0, selected_pipe.stderr)
        self.assertTrue(json.loads(selected_pipe.stdout)["SelectedPipeFailure"])

        # Blank names and localized/native chrome do not prove that the
        # AccessKit tree still belongs to the app after the error toast.
        app_provider_lost = run(
            f"Import-Module '{quoted_module}'; "
            "$first = Get-WindowsGuiConnectionEvidence -Names @("
            "'', 'Error notification: daemon: \\\\.\\pipe\\fixture refused') "
            "-PipePath '\\\\.\\pipe\\fixture'; "
            "if (-not $first.SelectedPipeFailure) { throw 'selected pipe was not detected' }; "
            "Get-WindowsGuiConnectionEvidence -Names @('', 'Error notification: daemon: old toast') "
            "-PipePath 'fixture' -FailureCase $true -SelectedPipeFailurePreviouslyObserved $true"
        )
        self.assertNotEqual(app_provider_lost.returncode, 0)
        self.assertIn("app-owned accessibility evidence disappeared", _plain(app_provider_lost.stderr))

        blank_app_tree = run(
            f"Import-Module '{quoted_module}'; "
            "Get-WindowsGuiConnectionEvidence -Names @('') -PipePath 'fixture' "
            "-FailureCase $true -SelectedPipeFailurePreviouslyObserved $true"
        )
        self.assertNotEqual(blank_app_tree.returncode, 0)
        self.assertIn("app-owned accessibility evidence disappeared", _plain(blank_app_tree.stderr))

        localized_chrome = run(
            f"Import-Module '{quoted_module}'; "
            "Get-WindowsGuiConnectionEvidence -Names @('Minimieren', 'Schließen') "
            "-PipePath 'fixture' -FailureCase $true "
            "-SelectedPipeFailurePreviouslyObserved $true"
        )
        self.assertNotEqual(localized_chrome.returncode, 0)

        for lost in ("-ProviderAvailable $false", "-ProcessAlive $false"):
            with self.subTest(lost=lost):
                result = run(
                    f"Import-Module '{quoted_module}'; "
                    "Get-WindowsGuiConnectionEvidence -Names @() "
                    f"-PipePath 'fixture' {lost}"
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("observation", result.stderr.lower())

    def test_failure_poll_requires_app_content_and_accepts_deadline_greeting(self) -> None:
        powershell = shutil.which("pwsh") or shutil.which("powershell")
        if powershell is None:
            self.skipTest("pwsh is required to exercise the production PowerShell observation path")
        module = ROOT / "packaging" / "windows_gui_observation.psm1"
        quoted_module = str(module).replace("'", "''")

        # Model consecutive production polls, including the final sample after
        # the bounded sleep reaches its deadline.
        script = (
            f"Import-Module '{quoted_module}'; "
            "$errorToast = Get-WindowsGuiConnectionEvidence -Names @("
            "'Error notification: daemon: \\\\.\\pipe\\fixture refused') "
            "-PipePath '\\\\.\\pipe\\fixture'; "
            "if (-not $errorToast.SelectedPipeFailure) { throw 'pipe error missing' }; "
            "$healthy = Get-WindowsGuiConnectionEvidence -Names @('Masthead', 'Tabs') "
            "-PipePath 'fixture' -AppOwnedEvidence $true -FailureCase $true "
            "-SelectedPipeFailurePreviouslyObserved $true; "
            "if ($healthy.SelectedPipeFailure -or $healthy.Connected) { throw 'expired toast stayed sticky' }; "
            "$deadline = Get-WindowsGuiConnectionEvidence -Names @("
            "'Done notification: Connected to the daemon') "
            "-PipePath 'fixture' -AppOwnedEvidence $true; "
            "if (-not $deadline.Connected) { throw 'deadline greeting was missed' }; "
            "$deadline | ConvertTo-Json -Compress"
        )
        result = subprocess.run(
            [powershell, "-NoProfile", "-Command", script],
            check=False,
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(json.loads(result.stdout)["Connected"])

    def test_relative_package_paths_are_resolved_before_the_child_working_directory(self) -> None:
        fixture = (ROOT / "packaging" / "windows-gui-launch-fixture.ps1").read_text()
        self.assertIn("Resolve-Path -LiteralPath $guiCandidate).ProviderPath", fixture)
        self.assertIn("Resolve-Path -LiteralPath $daemonCandidate).ProviderPath", fixture)
        self.assertLess(fixture.index("$gui = (Resolve-Path"), fixture.index("function Start-FixtureProcess"))
        self.assertIn("$startInfo.FileName = $FilePath", fixture)
        self.assertIn("$startInfo.WorkingDirectory = $WorkingDirectory", fixture)

    def test_ui_automation_is_scoped_to_the_launched_window(self) -> None:
        fixture = (ROOT / "packaging" / "windows-gui-launch-fixture.ps1").read_text()
        self.assertNotRegex(fixture, r"(?m)^\s*\$env:[A-Za-z_][A-Za-z0-9_]*\s*=")
        self.assertIn("$startInfo.EnvironmentVariables[$name] = [string]$Environment[$name]", fixture)
        self.assertIn("AutomationElement]::ProcessIdProperty", fixture)
        self.assertIn("AutomationElement]::RootElement.FindAll(\n        [System.Windows.Automation.TreeScope]::Children", fixture)
        self.assertIn("$window.FindAll(", fixture)
        self.assertNotIn("RootElement.FindAll(\n        [System.Windows.Automation.TreeScope]::Descendants", fixture)
        self.assertIn("$pipePath", fixture)
        self.assertIn("Get-GuiConnectionObservation", fixture)
        self.assertEqual(fixture.count("-Environment $childEnvironment"), 2)

    def test_unrelated_connected_gui_cannot_satisfy_the_fixture(self) -> None:
        fixture = (ROOT / "packaging" / "windows-gui-launch-fixture.ps1").read_text()
        self.assertIn("Get-GuiWindow -ProcessId $ProcessId", fixture)
        self.assertIn("Get-GuiConnectionObservation -ProcessId $guiProcess.Id", fixture)
        self.assertIn("Desktop Children limits discovery", fixture)
        self.assertIn("$window.FindAll(", fixture)

    def test_failure_mode_requires_selected_pipe_and_rejects_a_greeting(self) -> None:
        fixture = (ROOT / "packaging" / "windows-gui-launch-fixture.ps1").read_text()
        observer = (ROOT / "packaging" / "windows_gui_observation.psm1").read_text()
        self.assertIn(
            "$name.IndexOf($PipePath, [StringComparison]::OrdinalIgnoreCase) -ge 0",
            observer,
        )
        self.assertLess(
            fixture.index("if ($observation.Connected)"),
            fixture.index("if ($observation.SelectedPipeFailure)"),
        )
        self.assertIn("$selectedPipeFailureObserved = $true", fixture)
        self.assertIn("-SelectedPipeFailurePreviouslyObserved $script:fixtureSelectedPipeFailureSeen", fixture)
        self.assertIn("app-owned accessibility evidence disappeared", observer.lower())
        self.assertIn("$current.HelpText -ceq 'thegn application'", fixture)
        self.assertIn("-FailureCase ([bool]$FailureCase)", fixture)
        failure_branch = fixture.split("if ($FailureCase) {", 1)[1].split("elseif ($observation.Connected)", 1)[0]
        self.assertNotIn("break", failure_branch)
        self.assertIn("-RegressionErrorThenGreeting", fixture)
        self.assertIn("Connected = ($observationCount -ge 2); SelectedPipeFailure = ($observationCount -ge 1)", fixture)
        self.assertIn("WaitNamedPipe($pipePath", fixture)
        self.assertNotIn("NamedPipeClientStream", fixture)

    def test_each_poll_binds_accessibility_and_names_to_one_snapshot_through_deadline(self) -> None:
        fixture = (ROOT / "packaging" / "windows-gui-launch-fixture.ps1").read_text()
        observation = fixture.split("function Get-GuiConnectionObservation", 1)[1].split("function Wait-FixturePipe", 1)[0]
        self.assertEqual(observation.count("$window.FindAll("), 1)
        self.assertIn("$script:fixtureAccessibilitySeen", observation)
        self.assertIn("$names.Add([string]$current.Name)", observation)
        self.assertIn("$observation = Get-GuiConnectionObservation -ProcessId $guiProcess.Id", fixture)
        self.assertNotIn("Test-GuiAccessible -ProcessId", fixture)
        self.assertIn("$RegressionProviderLossAfterError", fixture)
        loop = fixture.split("$observationCount = 0", 1)[1].split("if (-not $accessible)", 1)[0]
        self.assertIn("while ($true)", loop)
        self.assertLess(loop.index("if ($guiProcess.HasExited)"), loop.index("Get-GuiConnectionObservation"))
        self.assertLess(loop.index("Get-GuiConnectionObservation"), loop.index("$remainingMilliseconds -le 0"))
        self.assertIn("$remainingMilliseconds -le 0", loop)
        self.assertIn("Start-Sleep -Milliseconds ([Math]::Min(200, $remainingMilliseconds))", loop)
        # When the bounded sleep reaches the deadline, control returns to the
        # top of while ($true) for one final observation before the deadline
        # check can break the loop.
        self.assertEqual(loop.count("$observation = Get-GuiConnectionObservation -ProcessId $guiProcess.Id"), 1)

    def test_setup_and_teardown_are_inside_verified_cleanup_path(self) -> None:
        fixture = (ROOT / "packaging" / "windows-gui-launch-fixture.ps1").read_text()
        self.assertLess(fixture.index("try {\n    # Put setup inside try"), fixture.index("New-Item -ItemType Directory"))
        self.assertIn("$process.WaitForExit(10000)", fixture)
        self.assertIn("Fixture root remains after cleanup", fixture)
        self.assertNotIn("-ErrorAction SilentlyContinue", fixture)
        self.assertIn("[switch] $RegressionForceCleanupFailure", fixture)
        self.assertIn("if ($RegressionForceCleanupFailure) {", fixture)
        self.assertIn("Forced cleanup failure requested for regression coverage", fixture)
        self.assertGreater(fixture.index("Write-Output $successMessage"), fixture.rindex("finally {"))

    def test_fixture_regression_checks_include_ambient_roots_and_process_filtering(self) -> None:
        fixture = (ROOT / "packaging" / "windows-gui-launch-fixture.ps1").read_text()
        for name in (
            "THEGN_DIR",
            "THEGN_PROFILE",
            "THEGN_LOG_DIR",
            "XDG_CONFIG_HOME",
            "XDG_STATE_HOME",
            "XDG_RUNTIME_DIR",
            "USERPROFILE",
            "LOCALAPPDATA",
            "APPDATA",
        ):
            self.assertRegex(fixture, rf"(?m)^\s*{name} =")
        self.assertIn("AutomationElement]::ProcessIdProperty", fixture)
        self.assertIn("Get-GuiConnectionObservation -ProcessId $guiProcess.Id", fixture)


if __name__ == "__main__":
    unittest.main()
