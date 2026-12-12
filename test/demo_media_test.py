#!/usr/bin/env python3
"""Regression tests for the reviewed demo media manifest."""

import importlib.util
from pathlib import Path
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("check_demo_media", ROOT / "scripts/check-demo-media.py")
media = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(media)


class DemoMediaTests(unittest.TestCase):
    def test_same_size_replacement_invalidates_reviewed_hash(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "still.png"
            original = b"reviewed image bytes"
            path.write_bytes(original)
            recorded = media.sha256(path)

            path.write_bytes(b"modified image bytes")

            self.assertEqual(path.stat().st_size, len(original))
            with self.assertRaisesRegex(SystemExit, "SHA-256 differs"):
                media.verify_reviewed_hash(path, recorded)


if __name__ == "__main__":
    unittest.main()
