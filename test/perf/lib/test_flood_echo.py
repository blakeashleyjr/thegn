"""Regressions for response matching and the four-pane flood measurement."""

import tempfile
import unittest
from pathlib import Path

from flood_echo import KEYS, READY, SAMPLES, TerminalScreen, measure, reply


class FloodEchoTest(unittest.TestCase):
    def fixture(self, *, slow=0, wrong_key=False, flood=True, stall_at=None, command_echo=False):
        with tempfile.TemporaryDirectory() as tmp:
            transcript = Path(tmp) / "transcript"
            progress = Path(tmp) / "progress"
            transcript.write_bytes(READY)
            if command_echo:
                with transcript.open("ab") as capture:
                    capture.write(b"$ python3 -I flood_echo.py pane\r\n")
            progress.write_bytes(b".")
            now = 0.0
            sent = []

            def sleep(seconds):
                nonlocal now
                now += seconds
                if flood and (stall_at is None or len(sent) < stall_at):
                    with progress.open("ab") as output:
                        output.write(b".")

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

    def test_command_echo_does_not_count_as_a_reply(self):
        with self.assertRaisesRegex(TimeoutError, "missing rendered response"):
            self.fixture(wrong_key=True, command_echo=True)

    def test_flood_must_produce_before_and_during_the_probe(self):
        self.assertEqual(self.fixture(), (8_000, 100, 1))
        with self.assertRaisesRegex(TimeoutError, "flood stopped making progress"):
            self.fixture(flood=False)
        with self.assertRaisesRegex(TimeoutError, "flood stopped making progress"):
            self.fixture(stall_at=30)

    def test_reply_is_found_across_differential_and_control_separated_rendering(self):
        screen = TerminalScreen()
        self.assertFalse(screen.feed(b"\x1b[2J\x1b[HABCDEF", b"ABCGHI"))
        self.assertTrue(screen.feed(b"\x1b[1;4H\x1b[31mG\x1b[1;5H\x1b[32mHI", b"ABCGHI"))
        self.assertFalse(screen.feed(b"typed command: ABCGHI", b"WRONG"))


if __name__ == "__main__":
    unittest.main()
