import importlib.util
import json
import tempfile
import unittest
from pathlib import Path


MODULE_PATH = Path(__file__).with_name("claim_failure.py")
SPEC = importlib.util.spec_from_file_location("claim_failure", MODULE_PATH)
claim_failure = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(claim_failure)


class ClaimFailureTests(unittest.TestCase):
    def test_failure_writes_manifest_and_summary_with_stage_and_existing_artifacts(self):
        with tempfile.TemporaryDirectory() as tempdir:
            outdir = Path(tempdir)
            (outdir / "soak-daemon-32.log").write_text("thread growth exceeded\n")

            claim_failure.write_failure(outdir, "soak-daemon-32", 2, "/bin/thegn", "abc123")

            manifest = json.loads((outdir / "manifest.json").read_text())
            summary = (outdir / "summary.md").read_text()
            self.assertEqual(manifest["run_status"], "failed")
            self.assertEqual(manifest["failed_stage"], "soak-daemon-32")
            self.assertEqual(manifest["exit_code"], 2)
            self.assertIn("soak-daemon-32.log", manifest["artifacts_written_before_failure"])
            self.assertIn("Failed stage: `soak-daemon-32`", summary)
            self.assertIn("soak-daemon-32.log", summary)


if __name__ == "__main__":
    unittest.main()
