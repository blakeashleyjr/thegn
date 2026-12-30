#!/usr/bin/env python3
"""Loopback TCP relay that records what the GUI asked the daemon for.

Usage: recording_proxy.py UPSTREAM_PORT LOG PORT_FILE

One line per connection: `METHOD PATH STATUS` (status 0: no answer). The client
sends one request per connection. The query, headers and bodies are never
recorded, so neither the token nor a keystroke reaches the log.
"""

from __future__ import annotations

import os
import pathlib
import socket
import sys
import threading

HEAD_LIMIT = 64 * 1024
END = b"\r\n\r\n"


def read_head(sock: socket.socket) -> bytes:
    """Everything received up to (and possibly past) the end of the headers."""
    data = b""
    while END not in data and len(data) < HEAD_LIMIT:
        chunk = sock.recv(4096)
        if not chunk:
            break
        data += chunk
    return data


def request_line(head: bytes) -> str:
    parts = head.split(b"\r\n", 1)[0].decode("latin-1").split(" ")
    return f"{parts[0]} {parts[1].split('?', 1)[0]}" if len(parts) == 3 else "? ?"


def status_of(head: bytes) -> int:
    parts = head.split(b"\r\n", 1)[0].split(b" ")
    return int(parts[1]) if len(parts) > 1 and parts[1].isdigit() else 0


def pump(source: socket.socket, sink: socket.socket) -> None:
    try:
        while chunk := source.recv(65536):
            sink.sendall(chunk)
    except OSError:
        pass  # Either side may drop the connection; the other is told below.
    try:
        sink.shutdown(socket.SHUT_WR)
    except OSError:
        pass  # Already closed.


class Proxy:
    def __init__(self, upstream_port: int, log: pathlib.Path) -> None:
        self.upstream_port = upstream_port
        self.log = log
        self.lock = threading.Lock()
        self.listener = socket.create_server(("127.0.0.1", 0))
        self.port = self.listener.getsockname()[1]

    def record(self, request: str, status: int) -> None:
        with self.lock, self.log.open("a", encoding="utf-8") as log:
            log.write(f"{request} {status}\n")

    def relay(self, client: socket.socket) -> None:
        with client:
            request, recorded = "? ?", False
            try:
                head = read_head(client)
                if not head:
                    return
                request = request_line(head)
                with socket.create_connection(("127.0.0.1", self.upstream_port)) as daemon:
                    daemon.sendall(head)
                    upload = threading.Thread(target=pump, args=(client, daemon), daemon=True)
                    upload.start()
                    answer = read_head(daemon)
                    # Before the client sees the answer, so a check made after
                    # its effect finds the request in the log.
                    self.record(request, status_of(answer))
                    recorded = True
                    client.sendall(answer)
                    pump(daemon, client)
                    upload.join(timeout=5)
            except OSError:
                if not recorded:
                    self.record(request, 0)

    def serve(self) -> None:
        while True:
            client, _ = self.listener.accept()
            threading.Thread(target=self.relay, args=(client,), daemon=True).start()


def main(args: list[str]) -> int:
    if len(args) != 3:
        print(__doc__, file=sys.stderr)
        return 2
    log, port_file = pathlib.Path(args[1]), pathlib.Path(args[2])
    log.touch()
    proxy = Proxy(int(args[0]), log)
    partial = port_file.with_suffix(".partial")
    partial.write_text(f"{proxy.port}\n", encoding="utf-8")
    os.replace(partial, port_file)
    proxy.serve()
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
