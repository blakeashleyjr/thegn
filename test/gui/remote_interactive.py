#!/usr/bin/env python3
"""Drive the native GUI for remote-interactive-fixture.sh and check each run.

headless-native.sh runs this file with no arguments while the GUI is up; the
fixture chooses the run with GUI_FIXTURE_STEP. Two helpers run between GUIs:

  remote_interactive.py redeem ORIGIN TOKEN_FILE   pairing code on stdin
  remote_interactive.py ghost                      name a vanished session in
                                                   the saved remote layout
"""

from __future__ import annotations

import json
import os
import pathlib
import subprocess
import sys
import time
import urllib.request
from typing import Any, Callable

SCOPES = {"read", "write", "exec"}
GHOST = "ghost-session-0000"
LOCAL_LAYOUT = "gui-session.json"
REMOTE_LAYOUTS = "gui-session.thegn.layout.v1-*.json"
INTERACTIVE = "Pane interaction mode: interactive"
DROPPED = "1 saved pane was removed because its session no longer exists"
REJECTED = "the daemon rejected this client's token"
# A client that retries a refused upgrade does so after 250 ms, 500 ms, 1 s, ...
RETRY_WINDOW = 6.0


class Failure(Exception):
    """What the run showed that it must not, or never showed."""


def check(ok: bool, message: str) -> None:
    if not ok:
        raise Failure(message)


def until(what: str, probe: Callable[[], Any], timeout: float = 30.0) -> Any:
    deadline = time.monotonic() + timeout
    while True:
        value = probe()
        if value:
            return value
        if time.monotonic() >= deadline:
            raise Failure(f"timed out after {timeout:.0f}s waiting for {what}")
        time.sleep(0.1)


def read(path: pathlib.Path) -> str:
    try:
        return path.read_text(encoding="utf-8")
    except FileNotFoundError:
        return ""


# ---- pure checks (test_remote_interactive.py) -------------------------------


def saved_sessions(document: str) -> set[str]:
    """Every session id a saved layout names."""
    found: set[str] = set()

    def walk(value: Any) -> None:
        if isinstance(value, dict):
            session = value.get("session")
            if isinstance(session, str):
                found.add(session)
            for child in value.values():
                walk(child)
        elif isinstance(value, list):
            for child in value:
                walk(child)

    if document:
        walk(json.loads(document))
    return found


def row_selected(receipt: str, worktree: str) -> bool:
    return any(
        f'"Worktree {worktree},' in line and "selected" in line for line in receipt.splitlines()
    )


def opened(requests: list[str]) -> list[str]:
    """The requests that start a session, by either route, without the status."""
    routes = ("POST /v1/launch/open", "POST /v1/sessions")
    return [r.rsplit(" ", 1)[0] for r in requests if r.rsplit(" ", 1)[0] in routes]


def revocation_errors(requests: list[str]) -> list[str]:
    """What is wrong with the requests that followed a revocation.

    The on-screen notice alone proves nothing: a client that lost the refusal's
    error code falls back to polling, and learns of the revocation from that.
    What it cannot hide is asking for the refused socket again.
    """
    errors = []
    events = [r for r in requests if r.startswith("GET /v1/events ")]
    if events != ["GET /v1/events 401"]:
        errors.append(f"the event socket must be refused once and not retried: {events}")
    views = [r for r in requests if r.startswith("GET /v1/views ")]
    if len(views) > 1:
        errors.append(f"the view socket was retried after its refusal: {views}")
    return errors


# ---- one run ----------------------------------------------------------------


class Run:
    def __init__(self) -> None:
        env = os.environ
        self.step = env["GUI_FIXTURE_STEP"]
        self.root = pathlib.Path(env["GUI_FIXTURE_ROOT"])
        self.receipt = pathlib.Path(env.get("THEGN_GUI_RENDER_RECEIPT", os.devnull))
        self.wtype = env.get("THEGN_GUI_WTYPE", "wtype")
        self.side = "local" if self.step.startswith("local") else "remote"
        self.worktree = f"gui-{self.side}"
        self.state = self.root / "client/state/thegn"
        self.client_home = self.root / "client/home"
        self.server_home = self.root / "server/home"
        self.home = self.client_home if self.side == "local" else self.server_home
        self.notes = self.root / "notes.json"

    # what the daemons, the proxy and the disk say

    def requests(self) -> list[str]:
        return read(self.root / "requests.log").splitlines()

    def cli(self, *args: str) -> str:
        done = subprocess.run(
            [str(self.root / f"{self.side}-thegn"), *args],
            check=False,
            capture_output=True,
            text=True,
            timeout=30,
        )
        check(done.returncode == 0, f"thegn {' '.join(args)}: {done.stderr.strip()}")
        return done.stdout

    def sessions(self) -> dict[str, int]:
        """Live session id to its number of attached clients."""
        rows = json.loads(self.cli("session", "list", "--json", "--live"))
        return {row["id"]: row["attached_clients"] for row in rows}

    def probes(self, home: pathlib.Path) -> list[str]:
        return read(home / "probe.log").splitlines()

    def layout(self) -> pathlib.Path:
        if self.side == "local":
            return self.state / LOCAL_LAYOUT
        found = list(self.state.glob(REMOTE_LAYOUTS))
        check(len(found) <= 1, f"one origin has several layout files: {found}")
        return found[0] if found else self.state / "no-remote-layout-yet"

    def saved(self) -> set[str]:
        return saved_sessions(read(self.layout()))

    def shell_homes(self) -> list[str]:
        """The HOME of every process the client's $SHELL was started with."""
        return read(self.root / "client/shell-homes").splitlines()

    def noted(self) -> dict[str, Any]:
        return json.loads(read(self.notes) or "{}")

    def note(self, **values: Any) -> None:
        self.notes.write_text(json.dumps({**self.noted(), **values}), encoding="utf-8")

    # the keyboard and the screen

    def keys(self, *args: str) -> None:
        subprocess.run([self.wtype, *args], check=True, timeout=30)

    def shown(self, text: str, timeout: float = 30.0) -> None:
        until(f"{text!r} on screen", lambda: text in read(self.receipt), timeout)

    def ready(self) -> None:
        until(
            f"{self.worktree} selected in the sidebar",
            lambda: row_selected(read(self.receipt), self.worktree),
            60.0,
        )

    def new_shell(self) -> str:
        before = set(self.sessions())
        # Ctrl+Shift+T: reserved for the app even when a pane owns the keyboard.
        self.keys("-M", "ctrl", "-M", "shift", "-k", "t", "-m", "shift", "-m", "ctrl")
        new = until("the daemon to list a new session", lambda: set(self.sessions()) - before)
        check(len(new) == 1, f"one key press opened {sorted(new)}")
        session = new.pop()
        until("the session in this daemon's saved layout", lambda: session in self.saved())
        return session

    def probe(self, session: str, word: str) -> None:
        """Type a command; its daemon must run it and its output come back."""
        # Keys typed before the attach would have no pane to go to.
        until(f"the pane to attach {session}", lambda: self.sessions().get(session))
        self.shown(INTERACTIVE)
        self.keys("-d", "20", f"sh ~/probe {word}", "-k", "Return")
        until(f"the {self.side} shell to run {word}", lambda: word in self.probes(self.home))
        self.shown(f"probe-{word}")


def local_open(run: Run) -> None:
    run.ready()
    session = run.new_shell()
    run.probe(session, "local-1")
    # Without this, "the server never ran it" would prove nothing later.
    check(str(run.client_home) in run.shell_homes(), "a local shell must be the client's $SHELL")
    run.note(local=session)


def remote_open(run: Run) -> None:
    local_file = run.state / LOCAL_LAYOUT
    local_before = local_file.read_bytes()
    run.ready()
    first = run.new_shell()
    run.probe(first, "remote-1")
    second = run.new_shell()
    run.probe(second, "remote-2")
    check(run.saved() == {first, second}, f"the remote layout names {run.saved()}")
    check(local_file.read_bytes() == local_before, "a remote run rewrote the local layout")
    # The whole log: this is the first run that goes through the proxy.
    requests = run.requests()
    check(
        opened(requests) == ["POST /v1/launch/open"] * 2,
        f"the daemon must choose the shell through launch.open: {opened(requests)}",
    )
    local = run.noted()["local"]
    check(
        not any(local in r for r in requests),
        "the local layout's session was requested from the remote daemon",
    )
    run.note(first=first, second=second)


def local_return(run: Run) -> None:
    before = set(run.sessions())
    local = run.noted()["local"]
    run.ready()
    run.shown("probe-local-1")
    run.probe(local, "local-2")
    check(set(run.sessions()) == before, "restoring the local layout opened a session")
    check(run.saved() == {local}, f"the local layout names {run.saved()}")


def remote_revoke(run: Run) -> None:
    before = set(run.sessions())
    # First: the notice is a toast and does not stay.
    run.shown(DROPPED, 60.0)
    run.shown("probe-remote-1")
    run.probe(run.noted()["first"], "remote-3")
    # From before the launch: a wrong restore asks as soon as the GUI is up.
    requests = run.requests()[run.noted()["before_restore"] :]
    check(not any(GHOST in r for r in requests), "a session the daemon never listed was requested")
    check(not opened(requests), f"restoring a layout opened a session: {opened(requests)}")
    check(set(run.sessions()) == before, "the daemon's sessions changed during a restore")

    revoked_at = len(run.requests())
    run.cli("pair", "revoke", os.environ["GUI_FIXTURE_PAIRING"])
    run.shown(REJECTED)
    run.keys("-d", "20", "sh ~/probe after-revoke", "-k", "Return")
    time.sleep(RETRY_WINDOW)
    check("after-revoke" not in run.probes(run.server_home), "a revoked client still typed")
    errors = revocation_errors(run.requests()[revoked_at:])
    check(not errors, "; ".join(errors))
    check(set(run.sessions()) == before, "revoking the token ended the daemon's sessions")


STEPS: dict[str, Callable[[Run], None]] = {
    "local-open": local_open,
    "remote-open": remote_open,
    "local-return": local_return,
    "remote-revoke": remote_revoke,
}


def drive() -> None:
    run = Run()
    STEPS[run.step](run)
    # Both sides, after every run.
    check(str(run.server_home) not in run.shell_homes(), "the client's $SHELL ran on the server")
    for home, prefix in ((run.client_home, "local-"), (run.server_home, "remote-")):
        strays = [p for p in run.probes(home) if not p.startswith(prefix)]
        check(not strays, f"typed into the wrong daemon: {strays} in {home}")
    print(f"step {run.step}: ok")


# ---- between runs -----------------------------------------------------------


def ghost() -> None:
    run = Run()
    path, second = run.layout(), run.noted()["second"]
    document = read(path)
    check(second in saved_sessions(document), "the saved remote layout lost its second session")
    path.write_text(document.replace(json.dumps(second), json.dumps(GHOST)), encoding="utf-8")
    run.note(before_restore=len(run.requests()))


def redeem(origin: str, token_file: str) -> None:
    body = json.dumps({"code": sys.stdin.read().strip(), "label": "native-remote-interactive"})
    request = urllib.request.Request(
        origin + "/v1/pair",
        data=body.encode(),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(request, timeout=5) as response:
            reply = json.load(response)
    except (OSError, ValueError) as error:
        # Never the body: it may hold a credential.
        raise Failure(f"pair redemption failed: {getattr(error, 'code', 'no answer')}") from None
    check(isinstance(reply, dict), "pair redemption did not return an object")
    token, scopes = reply.get("token"), str(reply.get("scopes", ""))
    if not isinstance(token, str) or not token:
        raise Failure("pair redemption returned no token")
    check(set(scopes.split(",")) == SCOPES, f"unexpected token scopes {scopes!r}")
    descriptor = os.open(token_file, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(descriptor, "w") as file:
        file.write(token + "\n")


def main(args: list[str]) -> int:
    try:
        if not args:
            drive()
        elif args == ["ghost"]:
            ghost()
        elif len(args) == 3 and args[0] == "redeem":
            redeem(args[1], args[2])
        else:
            print(__doc__, file=sys.stderr)
            return 2
    except (Failure, subprocess.SubprocessError) as error:
        print(f"remote interactive fixture: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
