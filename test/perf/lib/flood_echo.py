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
PROGRESS_INTERVAL_S = 0.5
PROGRESS_TIMEOUT_S = 2.0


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


def wait_for_reply(
    transcript, expected, deadline, *, screen, clock=time.monotonic, sleep=time.sleep
):
    while clock() < deadline:
        chunk = transcript.read(65536)
        observed = clock()
        if screen.feed(chunk, expected) and observed <= deadline:
            return observed
        if not chunk:
            sleep(0.002)
    raise TimeoutError(f"missing rendered response {expected.decode('ascii')}")


class TerminalScreen:
    """Track printable cells and cursor movement in the captured terminal stream."""

    def __init__(self):
        self.cells = {}
        self.row = 0
        self.column = 0
        self.state = "text"
        self.control = bytearray()

    def _csi(self):
        params = self.control.decode("ascii", errors="ignore").lstrip("?")
        values = [int(value) if value.isdigit() else 0 for value in params.split(";")]
        final = self.control[-1]
        first = values[0] if values else 0
        if final in (ord("H"), ord("f")):
            self.row = max(0, (values[0] if values else 1) - 1)
            self.column = max(0, (values[1] if len(values) > 1 else 1) - 1)
        elif final == ord("A"):
            self.row = max(0, self.row - (first or 1))
        elif final == ord("B"):
            self.row += first or 1
        elif final == ord("C"):
            self.column += first or 1
        elif final == ord("D"):
            self.column = max(0, self.column - (first or 1))
        elif final == ord("G"):
            self.column = max(0, first - 1)
        elif final == ord("d"):
            self.row = max(0, first - 1)
        elif final == ord("J") and first in (2, 3):
            self.cells.clear()
        elif final == ord("K"):
            for position in [
                position
                for position in self.cells
                if position[0] == self.row and position[1] >= self.column
            ]:
                del self.cells[position]

    def feed(self, data, expected):
        for byte in data:
            if self.state == "osc":
                if byte == 7:
                    self.state = "text"
                elif byte == 27:
                    self.state = "osc-escape"
                continue
            if self.state == "osc-escape":
                self.state = "text" if byte == ord("\\") else "osc"
                continue
            if self.state == "csi":
                self.control.append(byte)
                if 0x40 <= byte <= 0x7e:
                    self._csi()
                    self.control.clear()
                    self.state = "text"
                continue
            if self.state == "escape":
                if byte == ord("["):
                    self.state = "csi"
                elif byte == ord("]"):
                    self.state = "osc"
                else:
                    self.state = "text"
                continue
            if byte == 27:
                self.state = "escape"
            elif byte == 13:
                self.column = 0
            elif byte == 10:
                self.row += 1
            elif byte == 8:
                self.column = max(0, self.column - 1)
            elif byte >= 32 and byte < 127:
                self.cells[(self.row, self.column)] = byte
                self.column += 1
        if self.row > 100:
            first_visible_row = self.row - 100
            self.cells = {
                position: byte
                for position, byte in self.cells.items()
                if position[0] >= first_visible_row
            }
        rows = {}
        for (row, column), byte in self.cells.items():
            rows.setdefault(row, []).append((column, byte))
        for cells in rows.values():
            columns = dict(cells)
            rendered = bytes(
                columns.get(column, 32)
                for column in range(min(columns), max(columns) + 1)
            )
            if expected in rendered:
                return True
        return False


def flood_iterations(progress):
    try:
        return progress.stat().st_size
    except FileNotFoundError:
        return 0


def wait_for_progress(progress, previous, deadline, *, clock=time.monotonic, sleep=time.sleep):
    while clock() < deadline:
        current = flood_iterations(progress)
        if current > previous:
            return current
        sleep(0.01)
    raise TimeoutError("flood stopped making progress during latency sample")


def measure(transcript, send, progress, *, clock=time.monotonic, sleep=time.sleep):
    screen = TerminalScreen()
    wait_for_reply(transcript, READY, clock() + 5, screen=screen, clock=clock, sleep=sleep)
    flood_before = flood_iterations(progress)
    last_progress = wait_for_progress(
        progress, flood_before, clock() + PROGRESS_TIMEOUT_S, clock=clock, sleep=sleep,
    )
    next_progress_check = clock() + PROGRESS_INTERVAL_S
    deadline = clock() + PROBE_TIMEOUT_S
    latencies_us = []
    for index, key in enumerate(itertools.islice(itertools.cycle(KEYS), SAMPLES)):
        # Ignore any previous frame, including a repaint of the prior reply.
        transcript.seek(0, os.SEEK_END)
        sent = clock()
        send(bytes([key]))
        observed = wait_for_reply(
            transcript, reply(index, key), min(deadline, sent + REPLY_TIMEOUT_S),
            screen=screen, clock=clock, sleep=sleep,
        )
        latencies_us.append(round((observed - sent) * 1_000_000))
        if clock() >= next_progress_check:
            last_progress = wait_for_progress(
                progress, last_progress, clock() + PROGRESS_TIMEOUT_S,
                clock=clock, sleep=sleep,
            )
            next_progress_check = clock() + PROGRESS_INTERVAL_S
        if index + 1 < SAMPLES:
            sleep(max(0, sent + SPACING_S - clock()))
    flood_active = flood_iterations(progress) > flood_before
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
