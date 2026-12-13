#!/usr/bin/env python3
"""Regression tests for attach timing in the remote parity driver."""

from __future__ import annotations

import importlib.util
import os
import threading
import time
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
    def test_initial_repaint_waits_for_delayed_attach_bytes(self) -> None:
        driver = load_driver()
        stream = driver.Attach("session")
        stream.data = bytearray()
        stream.events = []
        stream.lock = threading.Lock()

        def repaint() -> None:
            time.sleep(0.08)
            with stream.lock:
                stream.data.extend(b"repaint")

        threading.Thread(target=repaint, daemon=True).start()
        self.assertTrue(stream.wait_initial(timeout=0.5))

    def test_output_drain_waits_for_a_late_frame(self) -> None:
        driver = load_driver()
        streams = [driver.Attach("local"), driver.Attach("remote")]
        for stream in streams:
            stream.data = bytearray(b"marker")
            stream.events = []
            stream.lock = threading.Lock()

        def repaint(stream, delay: float) -> None:
            time.sleep(delay)
            with stream.lock:
                stream.data.extend(b"late frame")

        started = time.monotonic()
        threading.Thread(target=repaint, args=(streams[1], 0.08), daemon=True).start()
        threading.Thread(target=repaint, args=(streams[0], 0.16), daemon=True).start()
        self.assertTrue(driver.wait_streams_quiet(streams, timeout=1, quiet_period=0.12))
        self.assertGreaterEqual(time.monotonic() - started, 0.26)
        self.assertTrue(all(stream.text().endswith("late frame") for stream in streams))


if __name__ == "__main__":
    unittest.main()
