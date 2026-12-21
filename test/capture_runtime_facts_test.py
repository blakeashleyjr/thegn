"""Regression coverage for the runtime evidence capture script."""

from __future__ import annotations

import json
import os
from pathlib import Path
import signal
import subprocess
import tempfile
import time
import unittest


ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "test/support/capture-runtime-facts.sh"


class CaptureRuntimeFactsTest(unittest.TestCase):
    def setUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.out = self.root / "out"
        self.out.mkdir()
        self.docker = self.bin / "docker"
        self.docker.write_text(
            """#!/usr/bin/env bash
set -u
case "${1:-}" in
  --version) printf 'Docker version 29.10.1, build test\\n' ;;
  context)
    case "${2:-}" in
      ls)
        if [ "${SPIKE_TWO_CONTEXTS:-}" = yes ]; then printf 'first\\nsecond\\n'; else printf 'default\\n'; fi
        ;;
      inspect) printf '[{"Name":"default","Endpoints":{}}]\\n' ;;
    esac
    ;;
  --context)
    shift 2
    case "${1:-}" in
      version)
        if [ "${2:-}" = --format ]; then printf '29.10.1\\n'; else printf 'Docker version\\n'; fi
        ;;
      info) printf '{"RemoteUsername":"fixture-user","Endpoint":"ssh://fixture-user@private-host","Path":"C:\\\\\\\\Users\\\\fixture-user\\\\runtime"}\\n' ;;
      context) printf '[{"Name":"default"}]\\n' ;;
      events)
        : >"$SPIKE_EVENTS_STARTED"
        event_label=""
        while [ "$#" -gt 0 ]; do
          if [ "$1" = --filter ]; then event_label="${2#label=}"; shift 2; else shift; fi
        done
        printf '{"Action":"create","Actor":{"Attributes":{"thegn.spike":"%s"}}}\\n' "$event_label"
        printf '{"Action":"destroy","Actor":{"Attributes":{"thegn.spike":"%s"}}}\\n' "$event_label"
        sleep 60
        ;;
      image) exit 0 ;;
      create)
        printf '%s\\n' "$*" >>"$SPIKE_DOCKER_LOG"
        if [ "${SPIKE_CREATE_MODE:-}" = collision ]; then
          printf 'Conflict. The container name is already in use\\n' >&2
          exit 125
        fi
        : >"$SPIKE_CREATE_STARTED"
        (sleep 60) &
        child=$!
        printf '%s\\n' "$child" >"$SPIKE_CREATE_CHILD"
        wait "$child"
        ;;
      ps)
        if [ -e "$SPIKE_CREATE_STARTED" ]; then printf 'owned-container-id\\n'; fi
        ;;
      rm)
        printf '%s\\n' "$*" >>"$SPIKE_DOCKER_LOG"
        ;;
    esac
    ;;
esac
""",
            encoding="utf-8",
        )
        self.docker.chmod(0o755)
        self.env = os.environ.copy()
        self.env.update(
            {
                "PATH": f"{self.bin}{os.pathsep}{self.env['PATH']}",
                "HOME": str(self.root / "home"),
                "USER": "fixture-user",
                "SPIKE_DOCKER_LOG": str(self.root / "docker.log"),
                "SPIKE_CREATE_STARTED": str(self.root / "create-started"),
                "SPIKE_CREATE_CHILD": str(self.root / "create-child"),
                "SPIKE_EVENTS_STARTED": str(self.root / "events-started"),
                "SPIKE_EVENT_LABEL": "thegn.spike=fixture-run",
            }
        )
        Path(self.env["HOME"]).mkdir()

    def invoke(self, timeout: int = 5) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [str(SCRIPT), "--out", str(self.out), "--timeout", str(timeout)],
            env=self.env,
            text=True,
            capture_output=True,
            check=False,
        )

    def test_redacts_before_publishing_and_preserves_json(self) -> None:
        result = self.invoke()

        self.assertEqual(result.returncode, 0, result.stderr)
        info_files = list((self.out / "runtimes").rglob("docker-info.txt"))
        self.assertEqual(len(info_files), 1)
        lines = info_files[0].read_text(encoding="utf-8").splitlines()
        payload = json.loads(lines[1])
        self.assertEqual(payload["RemoteUsername"], "<USER>")
        self.assertEqual(payload["Endpoint"], "ssh://<USER>@<HOST>")
        self.assertNotIn("fixture-user", info_files[0].read_text(encoding="utf-8"))

    def test_contexts_with_the_same_server_version_keep_separate_evidence(self) -> None:
        self.env["SPIKE_TWO_CONTEXTS"] = "yes"
        result = self.invoke()

        self.assertEqual(result.returncode, 0, result.stderr)
        identity_files = list((self.out / "runtimes").rglob("identity.txt"))
        self.assertEqual(len(identity_files), 2)
        identities = [path.read_text(encoding="utf-8") for path in identity_files]
        self.assertTrue(any("context: first" in identity for identity in identities))
        self.assertTrue(any("context: second" in identity for identity in identities))

    def test_symlinked_output_directory_is_rejected(self) -> None:
        external = self.root / "external"
        external.mkdir()
        linked_output = self.root / "linked-output"
        linked_output.symlink_to(external, target_is_directory=True)

        result = subprocess.run(
            [str(SCRIPT), "--out", str(linked_output)],
            env=self.env,
            text=True,
            capture_output=True,
            check=False,
        )

        self.assertEqual(result.returncode, 2)
        self.assertEqual(list(external.iterdir()), [])

    def test_name_collision_does_not_remove_unlabelled_container(self) -> None:
        self.env["SPIKE_CREATE_MODE"] = "collision"
        result = subprocess.run(
            [str(SCRIPT), "--out", str(self.out), "--timeout", "5", "--events-context", "default"],
            env=self.env,
            text=True,
            capture_output=True,
            check=False,
        )

        self.assertNotEqual(result.returncode, 0)
        log = Path(self.env["SPIKE_DOCKER_LOG"]).read_text(encoding="utf-8")
        self.assertIn("create --pull=never", log)
        self.assertNotIn("rm", log)

    def test_interrupted_create_reaps_child_and_label_owned_container(self) -> None:
        process = subprocess.Popen(
            [str(SCRIPT), "--out", str(self.out), "--timeout", "1", "--events-context", "default"],
            env=self.env,
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline and not Path(self.env["SPIKE_CREATE_STARTED"]).exists():
            time.sleep(0.05)
        self.assertTrue(Path(self.env["SPIKE_CREATE_STARTED"]).exists())
        stdout, stderr = process.communicate(timeout=10)

        self.assertNotEqual(process.returncode, 0, f"{stdout} {stderr}")
        child_pid = int(Path(self.env["SPIKE_CREATE_CHILD"]).read_text(encoding="utf-8"))
        with self.assertRaises(ProcessLookupError):
            os.kill(child_pid, 0)
        log = Path(self.env["SPIKE_DOCKER_LOG"]).read_text(encoding="utf-8")
        self.assertIn("rm -f owned-container-id", log)

    def test_signal_during_events_capture_never_reaches_create(self) -> None:
        process = subprocess.Popen(
            [str(SCRIPT), "--out", str(self.out), "--timeout", "5", "--events-context", "default"],
            env=self.env,
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline and not Path(self.env["SPIKE_EVENTS_STARTED"]).exists():
            time.sleep(0.05)
        self.assertTrue(Path(self.env["SPIKE_EVENTS_STARTED"]).exists())
        process.send_signal(signal.SIGTERM)
        process.communicate(timeout=10)

        log = Path(self.env["SPIKE_DOCKER_LOG"])
        self.assertFalse(log.exists() and "create" in log.read_text(encoding="utf-8"))


if __name__ == "__main__":
    unittest.main()
