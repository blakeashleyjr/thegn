#!/usr/bin/env python3
"""Measure a quiet pane's response to individual keys during a PTY flood."""

import itertools
import os
import sys
import termios
import time
import tty
from pathlib import Path


KEYS = b"abcdefghjkmnpqrstuvwxyz"
SAMPLES = 100
SPACING_S = 0.02
REPLY_TIMEOUT_S = 1.0
PROBE_TIMEOUT_S = 20.0
READY = b"TG-ECHO-READY-END"


def reply(index, key):
    # Alternate disjoint alphabets so every cell changes on each redraw. The
    # incremental renderer can then emit the entire token as a single run.
    alphabet = b"ABCDEFGHIJKLMNOP" if index % 2 == 0 else b"abcdefghijklmnop"
    return bytes(alphabet[int(digit, 16)] for digit in f"{index:04x}{key:02x}")


def pane():
    terminal = termios.tcgetattr(0)
    try:
        tty.setraw(0)
        # Keep responses at one position on an otherwise empty pane.
        os.write(1, b"\x1b[2J\x1b[H" + READY)
        for index in range(SAMPLES):
            key = os.read(0, 1)
            if not key:
                raise RuntimeError("quiet pane stdin closed")
            os.write(1, b"\x1b[H" + reply(index, key[0]))
        # Keep the final reply visible until the driver has observed it.
        os.read(0, 1)
    finally:
        termios.tcsetattr(0, termios.TCSANOW, terminal)


def wait_for_reply(transcript, expected, deadline, *, clock=time.monotonic, sleep=time.sleep):
    overlap = b""
    while clock() < deadline:
        chunk = transcript.read(65536)
        observed = clock()
        if expected in overlap + chunk and observed <= deadline:
            return observed
        if chunk:
            overlap = (overlap + chunk)[1 - len(expected) :]
        else:
            sleep(0.002)
    raise TimeoutError(f"missing rendered response {expected.decode('ascii')}")


def flood_iterations(progress):
    try:
        return progress.stat().st_size
    except FileNotFoundError:
        return 0


def measure(transcript, send, progress, *, clock=time.monotonic, sleep=time.sleep):
    wait_for_reply(transcript, READY, clock() + 5, clock=clock, sleep=sleep)
    flood_before = flood_iterations(progress)
    deadline = clock() + PROBE_TIMEOUT_S
    latencies_us = []
    for index, key in enumerate(itertools.islice(itertools.cycle(KEYS), SAMPLES)):
        # Ignore any previous frame, including a repaint of the prior reply.
        transcript.seek(0, os.SEEK_END)
        sent = clock()
        send(bytes([key]))
        observed = wait_for_reply(
            transcript, reply(index, key), min(deadline, sent + REPLY_TIMEOUT_S),
            clock=clock, sleep=sleep,
        )
        latencies_us.append(round((observed - sent) * 1_000_000))
        if index + 1 < SAMPLES:
            sleep(max(0, sent + SPACING_S - clock()))
    flood_active = flood_before > 0 and flood_iterations(progress) > flood_before
    # Nearest rank over actual responses to the sampled keys.
    send(b"\r")
    rank = (len(latencies_us) * 99 + 99) // 100
    return sorted(latencies_us)[rank - 1], len(latencies_us), int(flood_active)


def main():
    if sys.argv[1:] == ["pane"]:
        pane()
    else:
        transcript, offset, progress = sys.argv[1:]
        with open(transcript, "rb", buffering=0) as capture:
            capture.seek(int(offset))
            print(*measure(capture, lambda key: os.write(3, key), Path(progress)))


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError) as error:
        sys.exit(f"flood echo: {error}")
