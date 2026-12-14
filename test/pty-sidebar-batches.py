#!/usr/bin/env python3
"""Drive sidebar batch folding in a PTY and check the painted screen + ui_state."""

import codecs
import fcntl
import hashlib
import os
import pty
import re
import select
import signal
import sqlite3
import struct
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


RUN_DEADLINE = None


class PtyApp:
    def __init__(self, binary, cwd):
        self.pid, self.master = pty.fork()
        if self.pid == 0:
            os.chdir(cwd)
            os.environ.update(TERM="xterm-256color", THEGN_LOG="error")
            fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
            os.execvpe(binary, [binary], os.environ)
            os._exit(127)
        self.screen = Screen()
        self.exit_status = None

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
        deadline = min(time.monotonic() + timeout, RUN_DEADLINE)
        while time.monotonic() < deadline:
            self.pump(0.1)
            if text in self.screen.text():
                return
            self._poll()
            if self.exit_status is not None:
                break
        raise AssertionError(f"timed out waiting for {text!r}; screen:\n{self.screen.text()}")

    def wait_frame(self, predicate, description, timeout=15):
        deadline = min(time.monotonic() + timeout, RUN_DEADLINE)
        while time.monotonic() < deadline:
            self.pump(0.1)
            if predicate(self.screen):
                return
            self._poll()
            if self.exit_status is not None:
                break
        raise AssertionError(f"timed out waiting for {description}; screen:\n{self.screen.text()}")

    def _poll(self):
        if self.exit_status is None:
            try:
                pid, status = os.waitpid(self.pid, os.WNOHANG)
            except ChildProcessError:
                return
            if pid:
                self.exit_status = status

    def send(self, data):
        os.write(self.master, data)

    def click_label(self, label):
        for row, line in enumerate(self.screen.lines()):
            if has(line, label):
                # Sidebar batch rows start inside the left pane; hit testing is
                # row based once the pointer is within that pane.
                self.send(f"\x1b[<0;8;{row + 1}M\x1b[<0;8;{row + 1}m".encode())
                return row
        raise AssertionError(f"could not find painted batch row {label!r}:\n{self.screen.text()}")

    def assert_cursor(self, label):
        for line in self.screen.lines():
            if has(line, label):
                if not line or line[0] not in ("▐", "|"):
                    raise AssertionError(f"cursor bar is not on {label!r}: {line!r}")
                return
        raise AssertionError(f"selected row {label!r} is absent:\n{self.screen.text()}")

    def stop(self):
        self._poll()
        if self.exit_status is None:
            os.kill(self.pid, signal.SIGTERM)
            try:
                deadline = time.monotonic() + 5
                while time.monotonic() < deadline:
                    self._poll()
                    if self.exit_status is not None:
                        break
                    time.sleep(0.05)
                if self.exit_status is None:
                    os.kill(self.pid, signal.SIGKILL)
                    os.waitpid(self.pid, 0)
            except ProcessLookupError:
                pass
        os.close(self.master)


def has(line, label):
    """Whether a painted line shows `label` as a word of its own: the version
    string `v0.1.0-alpha.N` in the masthead must not count as an `alpha` row."""
    return re.search(rf"(?<![\w.-]){re.escape(label)}(?![\w-])", line) is not None


def visible(app, text):
    if text not in app.screen.text():
        raise AssertionError(f"expected {text!r} in frame:\n{app.screen.text()}")


def hidden(app, text):
    if text in app.screen.text():
        raise AssertionError(f"expected {text!r} folded out of frame:\n{app.screen.text()}")


def rows_contain(screen, *labels):
    lines = screen.lines()
    return all(any(has(line, label) for line in lines) for label in labels)


def wait_rows(app, labels, cursor, description):
    app.wait_frame(
        lambda screen: rows_contain(screen, *labels)
        and any(has(line, cursor) and line[:1] in ("▐", "|") for line in screen.lines()),
        description,
    )


def batch_open_values(db_path):
    with sqlite3.connect(db_path) as db:
        return dict(db.execute(
            "SELECT key, value FROM ui_state WHERE scope = 'sidebar' AND key LIKE 'batch_open:%'"
        ))


def run():
    global RUN_DEADLINE
    RUN_DEADLINE = time.monotonic() + 60
    binary, repo = sys.argv[1:]
    state_db = os.path.join(os.environ["XDG_STATE_HOME"], "thegn", "thegn.db")
    with open(binary, "rb") as executable:
        binary_sha256 = hashlib.file_digest(executable, "sha256").hexdigest()
    print(f"binary_sha256={binary_sha256}")
    print("input_sequence=SGR click b159; Enter; Right; Left; Right; restart; click b159; restart")

    app = PtyApp(binary, repo)
    try:
        app.wait_for("b159")
        app.wait_frame(
            # Unfocused, the sidebar cursor tracks the active worktree (the
            # main checkout, "home"); the click below moves it to b159.
            lambda screen: rows_contain(screen, "b159", "show 1 more")
            and not rows_contain(screen, "alpha") and not rows_contain(screen, "beta")
            and not rows_contain(screen, "b158")
            and any(has(line, "home") and line[:1] in ("▐", "|") for line in screen.lines()),
            "initial folded batch and seven-entry limit",
        )
        app.click_label("b159")
        wait_rows(app, ("alpha", "beta", "show 1 more"), "b159", "expanded first batch")
        lines = app.screen.lines()
        batch_row = next(i for i, line in enumerate(lines) if has(line, "b159"))
        member_rows = sorted(
            next(i for i, line in enumerate(lines) if has(line, label)) for label in ("alpha", "beta")
        )
        first_member, last_member = member_rows
        show_row = next(i for i, line in enumerate(lines) if has(line, "show 1 more"))
        # Members sit between their batch row and the show-more row; the second
        # batch (b158) is the eighth entry, so it stays folded behind show-more.
        if not batch_row < first_member < last_member < show_row:
            raise AssertionError(f"expanded members are not grouped under b159: {lines!r}")
        if any(has(line, "b158") for line in lines):
            raise AssertionError(f"second batch is not grouped behind show-more: {lines!r}")
        guide_col = next(
            (i for i, char in enumerate(lines[first_member]) if char in ("│", "|")), None
        )
        if guide_col is None or any(
            lines[row][guide_col:guide_col + 1] not in ("│", "|")
            for row in range(first_member, last_member + 1)
        ):
            raise AssertionError(f"ancestor guide is not continuous across expanded members: {lines!r}")
        if not any(
            lines[last_member].find(char, guide_col + 1) >= 0
            for char in ("└", "\\", "+")
        ):
            raise AssertionError(f"expanded batch closing corner is absent: {lines[last_member]!r}")

        # The SGR click focuses and selects the batch; exercise Enter and both
        # cursor arrows against that painted row.
        app.send(b"\r")
        app.wait_frame(
            lambda screen: not rows_contain(screen, "alpha") and not rows_contain(screen, "beta")
            and rows_contain(screen, "b159")
            and any(has(line, "b159") and line[:1] in ("▐", "|") for line in screen.lines()),
            "Enter-folded frame",
        )
        app.send(b"\x1b[C")
        wait_rows(app, ("alpha", "beta"), "b159", "Right-expanded frame")
        app.send(b"\x1b[D")
        app.wait_frame(
            lambda screen: not rows_contain(screen, "alpha") and not rows_contain(screen, "beta")
            and any(has(line, "b159") and line[:1] in ("▐", "|") for line in screen.lines()),
            "Left-folded frame",
        )
        app.send(b"\x1b[C")
        wait_rows(app, ("alpha", "beta"), "b159", "second Right-expanded frame")
    finally:
        app.stop()

    opened = batch_open_values(state_db)
    open_key = next((key for key in opened if key.endswith("/b159")), None)
    if open_key is None or opened[open_key] != "1":
        raise AssertionError(f"expanded batch state was not persisted: {opened!r}")

    app = PtyApp(binary, repo)
    try:
        app.wait_for("b159")
        wait_rows(app, ("alpha", "beta"), "home", "open state and restored selection")
        app.click_label("b159")
        app.wait_frame(
            lambda screen: not rows_contain(screen, "alpha") and not rows_contain(screen, "beta")
            and any(has(line, "b159") and line[:1] in ("▐", "|") for line in screen.lines()),
            "second-restart click-folded frame",
        )
    finally:
        app.stop()

    folded = batch_open_values(state_db)
    if any(key.endswith("/b159") for key in folded):
        raise AssertionError(f"folded batch retained an open-state write: {folded!r}")

    app = PtyApp(binary, repo)
    try:
        app.wait_for("b159")
        app.wait_frame(
            lambda screen: not rows_contain(screen, "alpha") and not rows_contain(screen, "beta")
            and rows_contain(screen, "show 1 more")
            and any(has(line, "home") and line[:1] in ("▐", "|") for line in screen.lines()),
            "folded state and restored selection",
        )
    finally:
        app.stop()
    print("assertions=expanded members and continuous guide; seven-entry show-more row; Enter/Right/Left; SGR click; open and folded restart state; home selection restored")


if __name__ == "__main__":
    run()
