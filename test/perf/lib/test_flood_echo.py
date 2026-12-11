"""Regressions for response matching and the four-pane flood measurement."""

import tempfile
import unittest
from pathlib import Path

from flood_echo import KEYS, READY, SAMPLES, measure, reply


class FloodEchoTest(unittest.TestCase):
    def fixture(self, *, slow=0, wrong_key=False, flood=True, starts_late=False):
        with tempfile.TemporaryDirectory() as tmp:
            transcript = Path(tmp) / "transcript"
            progress = Path(tmp) / "progress"
            transcript.write_bytes(READY)
            if not starts_late:
                progress.write_bytes(b".")
            now = 0.0
            sent = []

            def sleep(seconds):
                nonlocal now
                now += seconds

            def send(key):
                index = len(sent)
                sent.append(key)
                if index == SAMPLES:
                    return
                sleep(0.060 if index < slow else 0.008)
                data = reply(index, key[0] if not wrong_key else KEYS[1])
                with transcript.open("ab") as capture:
                    # Flood frames and stale replies may arrive during every key.
                    capture.write(b"flood output\n" + data)
                if flood:
                    with progress.open("ab") as output:
                        output.write(b".")

            with transcript.open("rb", buffering=0) as capture:
                result = measure(capture, send, progress, clock=lambda: now, sleep=sleep)
            self.assertEqual(len(sent), SAMPLES + 1)
            self.assertEqual(sent[-1], b"\r")
            return result

    def test_times_matching_reply_and_uses_nearest_rank_p99(self):
        self.assertEqual(self.fixture(slow=1), (8_000, 100, 1))
        self.assertEqual(self.fixture(slow=2), (60_000, 100, 1))

    def test_unrelated_output_and_wrong_key_do_not_count_as_echo(self):
        with self.assertRaisesRegex(TimeoutError, "missing rendered response"):
            self.fixture(wrong_key=True)

    def test_flood_must_produce_before_and_during_the_probe(self):
        self.assertEqual(self.fixture(flood=False), (8_000, 100, 0))
        self.assertEqual(self.fixture(starts_late=True), (8_000, 100, 0))


if __name__ == "__main__":
    unittest.main()
