#!/usr/bin/env python3
"""Regression tests for attach timing in the remote parity driver."""

from __future__ import annotations

import importlib.util
import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch


SCRIPT = Path(__file__).with_name("remote_parity.py")


def load_driver():
    environment = {
        "RP_THEGN_BIN": "/bin/false",
        "RP_LOCAL_SESSION": "local",
        "RP_REMOTE_SESSION": "remote",
        "RP_REPO": str(SCRIPT.parent.parent),
        "RP_TMP": str(SCRIPT.parent),
        "RP_ENV_NAME": "self-test",
        "RP_REMOTE_ARGV_JSON": "[]",
    }
    with patch.dict(os.environ, environment):
        spec = importlib.util.spec_from_file_location("remote_parity_driver", SCRIPT)
        if spec is None or spec.loader is None:
            raise RuntimeError("could not load the remote parity driver")
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
    return module


class RemoteParityDriverTests(unittest.TestCase):
    def test_attach_retries_failed_subprocess_before_initial_repaint(self) -> None:
        driver = load_driver()
        with tempfile.TemporaryDirectory() as directory:
            stub = Path(directory) / "thegn"
            count = Path(directory) / "attach-count"
            stub.write_text(
                "#!/usr/bin/env python3\n"
                "import os, pathlib, sys\n"
                "count = pathlib.Path(os.environ['ATTACH_COUNT'])\n"
                "attempt = int(count.read_text()) + 1 if count.exists() else 1\n"
                "count.write_text(str(attempt))\n"
                "if attempt == 1:\n"
                "    print('temporary handshake failure', file=sys.stderr)\n"
                "    raise SystemExit(1)\n"
                "print('repaint', flush=True)\n"
            )
            stub.chmod(0o755)
            stream = driver.Attach("session")
            with patch.object(driver, "BIN", str(stub)), patch.dict(
                os.environ, {"ATTACH_COUNT": str(count)}
            ):
                stream.start()
                try:
                    driver.wait_initial_repaints([stream], "stub")
                    self.assertEqual(stream.text(), "repaint\n")
                    self.assertEqual(count.read_text(), "2")
                    self.assertIn("temporary handshake failure", stream.errors)
                finally:
                    stream.stop()

    def test_p08_waits_for_both_prompts_before_comparing_marked_output(self) -> None:
        driver = load_driver()
        output = {
            "local": "@@BP08@@sleep terminated\nPARITY$ \n",
            "remote": "@@BP08@@sleep terminated\n",
        }

        def prompts_arrive(sessions):
            self.assertEqual(sessions, ("local", "remote"))
            output["remote"] += "PARITY$ \n"

        def send_marker(session, command, enter=True, paste=False):
            self.assertIn("@@%s%s rc=%s@@", command)
            output[session] += "@@EP08 rc=131@@"

        with patch.object(driver, "wait_prompts", side_effect=prompts_arrive) as wait:
            with patch.object(driver, "send", side_effect=send_marker):
                driver.finish_interactive_case("P08", ("local", "remote"), wait_for_prompt=True)
        wait.assert_called_once_with(("local", "remote"))
        values = [driver.extract(output[side], "P08")[0] for side in ("local", "remote")]
        self.assertEqual(driver.compare(values[0], values[1]), ("PASS", ""))

    def test_output_drain_uses_scripted_arrivals_at_quiet_period_boundary(self) -> None:
        driver = load_driver()
        streams = [driver.Attach("local"), driver.Attach("remote")]
        for stream in streams:
            stream.data = bytearray(b"marker")

        now = [0.0]
        arrivals = [(0.08, streams[1]), (0.16, streams[0])]

        def sleep(duration: float) -> None:
            now[0] += duration
            while arrivals and arrivals[0][0] <= now[0]:
                _, stream = arrivals.pop(0)
                stream.data.extend(b"late frame")

        self.assertTrue(
            driver.wait_streams_quiet(
                streams, timeout=1, quiet_period=0.12,
                clock=lambda: now[0], sleep=sleep,
            )
        )
        self.assertGreaterEqual(now[0], 0.28)
        self.assertTrue(all(stream.text().endswith("late frame") for stream in streams))


if __name__ == "__main__":
    unittest.main()
