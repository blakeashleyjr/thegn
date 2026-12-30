import json
import pathlib
import socket
import tempfile
import threading
import unittest

from recording_proxy import Proxy
from remote_interactive import opened, revocation_errors, row_selected, saved_sessions


class RemoteInteractiveTests(unittest.TestCase):
    def test_saved_sessions_are_found_in_every_pane_and_empty_panes_are_not(self):
        document = {
            "model": {
                "groups": [
                    {"tabs": [{"panes": {"1": {"session": "a"}, "2": {"session": None}}}]},
                    {"tabs": [{"panes": {"3": {"session": "b"}}}]},
                ]
            }
        }
        self.assertEqual(saved_sessions(json.dumps(document)), {"a", "b"})
        self.assertEqual(saved_sessions(""), set())

    def test_only_the_named_worktree_row_counts_as_selected(self):
        receipt = '  treeitem "Worktree main, 0" [selected]\n  treeitem "Worktree gui-remote, 1"\n'
        self.assertTrue(row_selected(receipt, "main"))
        self.assertFalse(row_selected(receipt, "gui-remote"))

    def test_both_ways_to_open_a_session_are_seen_and_other_requests_are_not(self):
        requests = [
            "GET /v1/sessions 200",
            "POST /v1/sessions 200",
            "POST /v1/sessions/a/input 200",
            "POST /v1/launch/open 200",
        ]
        self.assertEqual(opened(requests), ["POST /v1/sessions", "POST /v1/launch/open"])

    def test_a_retried_or_never_refused_event_socket_is_an_error(self):
        refused = "GET /v1/events 401"
        self.assertEqual(revocation_errors([refused, "GET /v1/views 401"]), [])
        self.assertTrue(revocation_errors([refused, refused]))
        self.assertTrue(revocation_errors([]))
        self.assertTrue(revocation_errors([refused, "GET /v1/views 401", "GET /v1/views 401"]))

    def test_proxy_relays_both_ways_and_logs_neither_query_nor_token(self):
        with tempfile.TemporaryDirectory() as directory:
            log = pathlib.Path(directory) / "requests.log"
            with socket.create_server(("127.0.0.1", 0)) as daemon:
                proxy = Proxy(daemon.getsockname()[1], log)
                with proxy.listener:
                    threading.Thread(
                        target=lambda: proxy.relay(proxy.listener.accept()[0]), daemon=True
                    ).start()
                    with socket.create_connection(("127.0.0.1", proxy.port), timeout=5) as gui:
                        gui.sendall(
                            b"GET /v1/events?ticket=hidden HTTP/1.1\r\n"
                            b"Authorization: Bearer hidden\r\n\r\n"
                        )
                        upstream, _ = daemon.accept()
                        with upstream:
                            upstream.settimeout(5)
                            self.assertIn(b"Bearer hidden", upstream.recv(4096))
                            upstream.sendall(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")
                            self.assertIn(b"101", gui.recv(4096))
                            gui.sendall(b"typed")
                            self.assertEqual(upstream.recv(4096), b"typed")
            self.assertEqual(log.read_text(encoding="utf-8"), "GET /v1/events 101\n")


if __name__ == "__main__":
    unittest.main()
