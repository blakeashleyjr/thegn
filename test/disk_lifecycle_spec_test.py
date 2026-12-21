"""Keep the disk lifecycle spec aligned with the reclaim planner contract."""

import os
from pathlib import Path
import unittest


ROOT = Path(__file__).resolve().parents[1]


class DiskLifecycleSpecTests(unittest.TestCase):
    def setUp(self):
        self.spec_path = Path(os.environ.get(
            "DISK_LIFECYCLE_SPEC", ROOT / "openspec/specs/disk-lifecycle/spec.md"
        ))
        self.spec = " ".join(self.spec_path.read_text().split())

    def test_pressure_stop_point_is_strict_and_bounded_by_candidates(self):
        self.assertIn("bounded by the bytes available", self.spec)
        self.assertIn("planned bytes remain below that target", self.spec)
        self.assertIn("stops when planned bytes reach or exceed it", self.spec)
        self.assertIn("actual cleanup may recover fewer bytes than planned", self.spec)

    def test_exemptions_are_limited_to_recorded_state_and_document_fallbacks(self):
        self.assertIn("when the host records the corresponding state", self.spec)
        self.assertIn("host supplies an empty dispatch set", self.spec)
        self.assertIn("Missing or unreadable reclaim timestamps", self.spec)
        self.assertIn("no recorded reclaim", self.spec)


if __name__ == "__main__":
    unittest.main()
