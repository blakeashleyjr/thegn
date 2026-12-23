"""Static regression checks for the GUI gate recipes."""

from pathlib import Path
import re
import unittest


ROOT = Path(__file__).resolve().parents[2]
JUSTFILE = (ROOT / "justfile").read_text(encoding="utf-8")
GPU_TEST = (ROOT / "test/gui/gpu-test.sh").read_text(encoding="utf-8")


def recipe(name: str) -> str:
    match = re.search(
        rf"(?m)^{re.escape(name)}(?:[ \t]+[^\n]*)?:[^\n]*\n((?:(?:[ \t][^\n]*|)[\n])*)",
        JUSTFILE,
    )
    if match is None:
        raise AssertionError(f"recipe {name!r} not found")
    return match.group(0)


class GuiGateTests(unittest.TestCase):
    def test_gui_ci_runs_every_gate(self) -> None:
        gate = recipe("gui-ci")
        self.assertRegex(
            gate.splitlines()[0],
            r"^gui-ci: gui-clippy gui-test gui-golden gui-gpu-test$",
        )
        self.assertIn("test/gui/check-wasm.sh --no-build", gate)
        self.assertIn("cd gui && cargo deny check", gate)
        self.assertIn("just _gui-check-windows", gate)

    def test_gui_ci_skips_wasm_size_budget(self) -> None:
        gate = recipe("gui-ci")
        self.assertIn("check-wasm.sh --no-build", gate)
        self.assertNotRegex(gate, r"check-wasm\.sh(?! --no-build)")

    def test_gui_clippy_denies_warnings(self) -> None:
        clippy = recipe("gui-clippy")
        self.assertIn("cd gui && cargo clippy --workspace", clippy)
        self.assertIn("--all-targets", clippy)
        self.assertIn("--all-features", clippy)
        self.assertIn("-D warnings", clippy)

    def test_windows_check_targets_msvc_and_fails_when_missing(self) -> None:
        windows_check = recipe("_gui-check-windows")
        self.assertIn("x86_64-pc-windows-msvc", windows_check)
        self.assertRegex(windows_check, r"cargo check --workspace --target x86_64-pc-windows-msvc")
        self.assertRegex(windows_check, r"\[ -d \"\$rustlib/x86_64-pc-windows-msvc\" \].*exit 1")
        self.assertNotIn("SKIP", windows_check)

    def test_gpu_test_icd_follows_host_arch(self) -> None:
        self.assertNotIn("lvp_icd.x86_64.json", GPU_TEST)
        self.assertIn("lvp_icd.$(uname -m).json", GPU_TEST)

    def test_gpu_test_requires_adapter_and_runs_pixel_comparisons(self) -> None:
        self.assertRegex(GPU_TEST, r"(?m)^export THEGN_GFX_REQUIRE_ADAPTER=1$")
        self.assertRegex(
            GPU_TEST,
            r"(?m)^cargo test -p thegn-gfx --features cpu --test offscreen --test gpu_vs_cpu ",
        )
        self.assertRegex(GPU_TEST, r"(?m)^cargo test -p thegn-gui --test gpu_vs_cpu ")


if __name__ == "__main__":
    unittest.main()
