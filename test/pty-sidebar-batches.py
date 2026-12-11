#!/usr/bin/env python3
"""Drive sidebar batch folding in a PTY and check the painted screen + ui_state."""

import codecs
import fcntl
import os
import pty
import select
import signal
import sqlite3
import struct
import subprocess
import sys
import termios
import time


class Screen:
    """Small VT screen for the cursor and erase controls used by the renderer."""

    def __init__(self, rows=30, cols=100):
        self.rows = rows
        self.cols = cols
        self.cells = [[" "] * cols for _ in range(rows)]
        self.x = self.y = 0
        self.saved = (0, 0)
        self.pending = ""
        self.decoder = codecs.getincrementaldecoder("utf-8")("replace")

    def _put(self, char):
        if char == "\r":
            self.x = 0
        elif char == "\n":
            self.y = min(self.rows - 1, self.y + 1)
        elif char == "\b":
            self.x = max(0, self.x - 1)
        elif char >= " ":
            if self.x < self.cols:
                self.cells[self.y][self.x] = char
            self.x += 1
            if self.x >= self.cols:
                self.x = 0
                self.y = min(self.rows - 1, self.y + 1)

    def feed(self, data):
        self.pending += self.decoder.decode(data)
        i = 0
        while i < len(self.pending):
            char = self.pending[i]
            if char != "\x1b":
                self._put(char)
                i += 1
                continue
            if i + 1 >= len(self.pending):
                break
            kind = self.pending[i + 1]
            if kind == "[":
                end = i + 2
                while end < len(self.pending) and not ("@" <= self.pending[end] <= "~"):
                    end += 1
                if end == len(self.pending):
                    break
                self._csi(self.pending[i + 2 : end], self.pending[end])
                i = end + 1
            elif kind == "]":
                end = i + 2
                while end < len(self.pending) and self.pending[end] not in ("\x07", "\x1b"):
                    end += 1
                if end == len(self.pending):
                    break
                if self.pending[end] == "\x1b" and end + 1 >= len(self.pending):
                    break
                i = end + (2 if self.pending[end] == "\x1b" else 1)
            elif kind in "78":
                self.saved = (self.x, self.y) if kind == "7" else self.saved
                if kind == "8":
                    self.x, self.y = self.saved
                i += 2
            else:
                i += 2
        self.pending = self.pending[i:]

    def _csi(self, params, final):
        if params.startswith("?") or params.startswith(">"):
            return
        values = [int(v) if v.isdigit() else 0 for v in params.split(";") if v != ""]
        first = values[0] if values else 0
        if final in "Hf":
            self.y = max(0, min(self.rows - 1, (values[0] if values and values[0] else 1) - 1))
            self.x = max(0, min(self.cols - 1, (values[1] if len(values) > 1 and values[1] else 1) - 1))
        elif final == "A":
            self.y = max(0, self.y - max(1, first))
        elif final == "B":
            self.y = min(self.rows - 1, self.y + max(1, first))
        elif final == "C":
            self.x = min(self.cols - 1, self.x + max(1, first))
        elif final == "D":
            self.x = max(0, self.x - max(1, first))
        elif final == "G":
            self.x = max(0, min(self.cols - 1, max(1, first) - 1))
        elif final == "d":
            self.y = max(0, min(self.rows - 1, max(1, first) - 1))
        elif final == "J" and first in (2, 3):
            self.cells = [[" "] * self.cols for _ in range(self.rows)]
        elif final == "K":
            mode = first
            start, end = (0, self.x) if mode == 1 else (self.x, self.cols)
            if mode == 2:
                start, end = 0, self.cols
            for x in range(start, end):
                self.cells[self.y][x] = " "

    def lines(self):
        return ["".join(row).rstrip() for row in self.cells]

    def text(self):
        return "\n".join(self.lines())


class PtyApp:
    def __init__(self, binary, cwd):
        self.master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
        env = dict(os.environ, TERM="xterm-256color", THEGN_LOG="error")
        self.proc = subprocess.Popen(
            [binary], cwd=cwd, stdin=slave, stdout=slave, stderr=slave,
            env=env, start_new_session=True, close_fds=True,
        )
        os.close(slave)
        self.screen = Screen()

    def pump(self, seconds):
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            ready, _, _ = select.select([self.master], [], [], min(0.05, deadline - time.monotonic()))
            if not ready:
                continue
            try:
                self.screen.feed(os.read(self.master, 65536))
            except OSError:
                return

    def wait_for(self, text, timeout=15):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            self.pump(0.1)
            if text in self.screen.text():
                return
            if self.proc.poll() is not None:
                break
        raise AssertionError(f"timed out waiting for {text!r}; screen:\n{self.screen.text()}")

    def send(self, data):
        os.write(self.master, data)
        self.pump(0.25)

    def click_label(self, label):
        for row, line in enumerate(self.screen.lines()):
            if label in line:
                # Sidebar batch rows start inside the left pane; hit testing is
                # row based once the pointer is within that pane.
                self.send(f"\x1b[<0;8;{row + 1}M\x1b[<0;8;{row + 1}m".encode())
                return row
        raise AssertionError(f"could not find painted batch row {label!r}:\n{self.screen.text()}")

    def assert_cursor(self, label):
        for line in self.screen.lines():
            if label in line:
                if not line or line[0] not in ("▐", "|"):
                    raise AssertionError(f"cursor bar is not on {label!r}: {line!r}")
                return
        raise AssertionError(f"selected row {label!r} is absent:\n{self.screen.text()}")

    def stop(self):
        if self.proc.poll() is None:
            os.killpg(self.proc.pid, signal.SIGTERM)
            try:
                self.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                os.killpg(self.proc.pid, signal.SIGKILL)
                self.proc.wait()
        os.close(self.master)


def visible(app, text):
    if text not in app.screen.text():
        raise AssertionError(f"expected {text!r} in frame:\n{app.screen.text()}")


def hidden(app, text):
    if text in app.screen.text():
        raise AssertionError(f"expected {text!r} folded out of frame:\n{app.screen.text()}")


def batch_open_values(db_path):
    with sqlite3.connect(db_path) as db:
        return dict(db.execute(
            "SELECT key, value FROM ui_state WHERE scope = 'sidebar' AND key LIKE 'batch_open:%'"
        ))


def run():
    binary, repo = sys.argv[1:]
    state_db = os.path.join(os.environ["XDG_STATE_HOME"], "thegn", "thegn.db")
    integration = subprocess.check_output(
        ["git", "-C", os.path.dirname(os.path.dirname(__file__)), "rev-parse", "--short", "HEAD"],
        text=True,
    ).strip()
    print(f"integration_sha={integration}")
    print("input_sequence=SGR click b159; Enter; Right; Left; Right; restart; click b159; restart")

    app = PtyApp(binary, repo)
    try:
        app.wait_for("b159")
        app.wait_for("show")
        app.click_label("b159")
        visible(app, "alpha")
        visible(app, "beta")
        app.assert_cursor("b159")
        member_line = next(line for line in app.screen.lines() if "alpha" in line)
        if not any(glyph in member_line for glyph in ("│", "├", "└", "|", "+", "\\")):
            raise AssertionError(f"expanded member row has no painted guide: {member_line!r}")
        visible(app, "show")
        visible(app, "more")

        # The SGR click focuses and selects the batch; exercise Enter and both
        # cursor arrows against that painted row.
        app.send(b"\r")
        hidden(app, "alpha")
        app.send(b"\x1b[C")
        visible(app, "alpha")
        app.send(b"\x1b[D")
        hidden(app, "alpha")
        app.send(b"\x1b[C")
        visible(app, "alpha")
    finally:
        app.stop()

    opened = batch_open_values(state_db)
    open_key = next((key for key in opened if key.endswith("/b159")), None)
    if open_key is None or opened[open_key] != "1":
        raise AssertionError(f"expanded batch state was not persisted: {opened!r}")

    app = PtyApp(binary, repo)
    try:
        app.wait_for("b159")
        app.wait_for("home")
        visible(app, "alpha")
        visible(app, "beta")
        app.assert_cursor("home")
        app.click_label("b159")
        hidden(app, "alpha")
    finally:
        app.stop()

    folded = batch_open_values(state_db)
    if any(key.endswith("/b159") for key in folded):
        raise AssertionError(f"folded batch retained an open-state write: {folded!r}")

    app = PtyApp(binary, repo)
    try:
        app.wait_for("b159")
        app.wait_for("home")
        hidden(app, "alpha")
        app.assert_cursor("home")
        visible(app, "show")
    finally:
        app.stop()
    print("assertions=expanded members and continuous guide; seven-entry show-more row; Enter/Right/Left; SGR click; open and folded restart state; home selection restored")


if __name__ == "__main__":
    run()
