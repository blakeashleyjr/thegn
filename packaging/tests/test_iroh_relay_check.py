"""Selftest for packaging/iroh-relay/check.sh against a local stub server."""

from __future__ import annotations

import http.server
import os
import shutil
import socket
import ssl
import subprocess
import tempfile
import threading
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
CHECK = ROOT / "packaging" / "iroh-relay" / "check.sh"


class StubHandler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        server = self.server
        server.hits.append(self.path)
        status = server.status if self.path == "/healthz" else 404
        body = b'{"status":"ok"}' if status == 200 else b"no"
        self.send_response(status)
        if status == 302:
            self.send_header("Location", "/login")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_args):
        pass


def start_stub(status: int, context: ssl.SSLContext | None = None):
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), StubHandler)
    server.status = status
    server.hits = []
    if context is not None:
        server.socket = context.wrap_socket(server.socket, server_side=True)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server


def free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


@unittest.skipUnless(shutil.which("curl") and shutil.which("bash"), "check.sh selftest needs curl and bash")
class IrohRelayCheckSelftest(unittest.TestCase):
    def run_check(self, *args: str, allow_http: bool = True, extra_env: dict[str, str] | None = None):
        # The stub is local; keep any ambient proxy out of the way.
        env = {**os.environ, "IROH_RELAY_CHECK_TIMEOUT": "3", "NO_PROXY": "127.0.0.1,localhost", "no_proxy": "127.0.0.1,localhost"}
        env.pop("IROH_RELAY_CHECK_ALLOW_HTTP", None)
        if allow_http:
            env["IROH_RELAY_CHECK_ALLOW_HTTP"] = "1"
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            ["bash", str(CHECK), *args], capture_output=True, text=True, env=env, check=False, timeout=30
        )

    def serve(self, status: int, context: ssl.SSLContext | None = None):
        server = start_stub(status, context)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        return server

    def test_ok(self):
        server = self.serve(200)
        url = f"http://127.0.0.1:{server.server_port}/"
        result = self.run_check(url)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("ok:", result.stdout)
        self.assertEqual(server.hits, ["/healthz"])

    def test_bad_status(self):
        server = self.serve(503)
        result = self.run_check(f"http://127.0.0.1:{server.server_port}")
        self.assertEqual(result.returncode, 1)
        self.assertIn("down:", result.stderr)
        self.assertIn("unhealthy HTTP status", result.stderr)

    def test_redirect_is_not_healthy(self):
        server = self.serve(302)
        result = self.run_check(f"http://127.0.0.1:{server.server_port}")
        self.assertEqual(result.returncode, 1)
        self.assertIn("unhealthy HTTP status", result.stderr)
        self.assertEqual(server.hits, ["/healthz"])

    def test_down(self):
        result = self.run_check(f"http://127.0.0.1:{free_port()}")
        self.assertEqual(result.returncode, 1)
        self.assertIn("down:", result.stderr)

    def test_requires_https_without_escape(self):
        server = self.serve(200)
        result = self.run_check(f"http://127.0.0.1:{server.server_port}", allow_http=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("down:", result.stderr)
        self.assertEqual(server.hits, [])

    def test_rejects_non_local_http_even_with_escape(self):
        for url in (
            "http://example.invalid",
            "http://127.0.0.1.example.invalid",
            "http://localhost:secret@example.invalid",
            "http://127.0.0.1/path",
            "http://127.0.0.1?next=example.invalid",
            "https://example.invalid?next=relay.example.com",
            "https://example.invalid/#fragment",
            "ftp://127.0.0.1",
        ):
            with self.subTest(url=url):
                result = self.run_check(url)
                self.assertEqual(result.returncode, 1)
                self.assertIn("not an https:// URL", result.stderr)

    def test_usage(self):
        self.assertEqual(self.run_check().returncode, 64)
        self.assertEqual(self.run_check("https://a.example", "https://b.example").returncode, 64)

    def test_bad_certificate(self):
        if not shutil.which("openssl"):
            self.skipTest("openssl not on PATH")
        tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, tmp)
        cert, key = tmp / "cert.pem", tmp / "key.pem"
        subprocess.run(
            ["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
             "-subj", "/CN=127.0.0.1", "-keyout", str(key), "-out", str(cert)],
            check=True,
            capture_output=True,
        )  # fmt: skip
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(cert, key)
        server = self.serve(200, context)
        curl_home = tmp / "curl-home"
        curl_home.mkdir()
        (curl_home / ".curlrc").write_text("insecure\n", encoding="utf-8")
        # https needs no escape hatch: this is the production path, and curl must reject the self-signed cert.
        result = self.run_check(
            f"https://127.0.0.1:{server.server_port}",
            allow_http=False,
            extra_env={"CURL_HOME": str(curl_home), "HOME": str(curl_home)},
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn("TLS or certificate failure", result.stderr)


if __name__ == "__main__":
    unittest.main()
