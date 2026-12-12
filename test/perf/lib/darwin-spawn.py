#!/usr/bin/env python3
"""Collect and account for Darwin Endpoint Security exec events."""

import argparse
import ctypes
from functools import cache
import json
import os
import signal
import subprocess
import sys
import time
from pathlib import Path


class SpawnError(ValueError):
    pass


def _pid(value, label):
    if not isinstance(value, int) or value < 1:
        raise SpawnError(f"missing or invalid {label}")
    return value


def _exec_fields(event):
    try:
        target = event["event"]["exec"]["target"]
        _pid(event["process"]["audit_token"]["pid"], "actor pid")
        target_pid = _pid(target["audit_token"]["pid"], "target pid")
        parent_pid = _pid(target["parent_audit_token"]["pid"], "parent pid")
    except (KeyError, TypeError) as error:
        raise SpawnError(f"malformed eslogger exec event: {error}") from error
    return parent_pid, target_pid


@cache
def _mach_time_scale():
    class Timebase(ctypes.Structure):
        _fields_ = [("numer", ctypes.c_uint32), ("denom", ctypes.c_uint32)]

    system = ctypes.CDLL("/usr/lib/libSystem.B.dylib")
    timebase = Timebase()
    if system.mach_timebase_info(ctypes.byref(timebase)) != 0 or not timebase.denom:
        raise SpawnError("could not read the Darwin mach timebase")
    return timebase.numer / timebase.denom / 1_000_000_000


def _mach_time_seconds(value):
    if not isinstance(value, int) or value < 0:
        raise SpawnError("eslogger event has no valid mach_time")
    return value * _mach_time_scale()


def account_events(path, start, end, host_pid, daemon_pid, window_seconds=60):
    minute_count = round((end - start) / window_seconds) if window_seconds > 0 else 0
    if (end <= start or window_seconds <= 0 or minute_count < 1 or
            abs((end - start) - minute_count * window_seconds) >= 0.1):
        raise SpawnError("measurement window must be a positive whole number of minutes")
    minutes = minute_count
    owners = {"host": {host_pid}, "daemon": set() if daemon_pid is None else {daemon_pid}}
    counts = {name: [0] * minutes for name in owners}
    collector_start = None
    collector_stop = None
    try:
        lines = Path(path).read_text(encoding="utf-8").splitlines()
    except OSError as error:
        raise SpawnError(f"cannot read eslogger capture: {error}") from error
    if not lines:
        raise SpawnError("eslogger capture is empty")
    for number, line in enumerate(lines, 1):
        try:
            record = json.loads(line)
            observed = record["observed_at"]
            if not isinstance(observed, (int, float)):
                raise TypeError("observed_at is not numeric")
            if record.get("kind") == "collector":
                if record.get("status") == "started" and collector_start is None:
                    collector_start = observed
                elif (record.get("status") == "stopped" and collector_start is not None
                      and collector_stop is None):
                    collector_stop = observed
                else:
                    raise SpawnError("duplicate or invalid collector boundary")
                continue
            event = record["event"]
            parent, child = _exec_fields(event)
        except (json.JSONDecodeError, KeyError, TypeError, SpawnError) as error:
            raise SpawnError(f"capture line {number}: {error}") from error
        if observed >= end:
            continue
        for owner, members in owners.items():
            if parent in members:
                if observed >= start:
                    counts[owner][int((observed - start) // window_seconds)] += 1
                members.add(child)
                break
    if collector_start is None or collector_stop is None:
        raise SpawnError("eslogger capture is missing complete collector boundary evidence")
    if collector_start > start or collector_stop < end:
        raise SpawnError("eslogger collector did not cover the complete measurement window")
    return {owner: values for owner, values in counts.items()}


def result_gate(counts):
    if not counts or not counts.get("host") or not counts.get("daemon"):
        raise SpawnError("host or daemon per-minute evidence missing")
    if len(counts["host"]) != len(counts["daemon"]):
        raise SpawnError("host and daemon minute counts do not align")
    return all(value == 0 for values in counts.values() for value in values)


def _capture(eslogger, output, ready):
    if not os.path.isfile(eslogger) or not os.access(eslogger, os.X_OK):
        raise SpawnError(f"eslogger unavailable: {eslogger}")
    command = [eslogger, "exec"]
    if os.geteuid() != 0:
        sudo = "/usr/bin/sudo"
        if not os.path.isfile(sudo) or not os.access(sudo, os.X_OK):
            raise SpawnError("eslogger requires root and Full Disk Access for its responsible terminal")
        command = [sudo, "-n", *command]
    with open(output, "w", encoding="utf-8") as stream:
        process = subprocess.Popen(command, stdout=subprocess.PIPE,
                                   stderr=subprocess.PIPE, text=True, bufsize=1)
        def stop(_signum, _frame):
            if process.poll() is None:
                process.terminate()

        signal.signal(signal.SIGTERM, stop)
        # A live process after startup is the best readiness signal eslogger exposes.
        time.sleep(0.5)
        if process.poll() is not None:
            detail = process.stderr.read().strip()
            raise SpawnError(f"eslogger failed to start: {detail or 'no diagnostic'}")
        stream.write(json.dumps({"kind": "collector", "status": "started",
                                 "observed_at": time.monotonic()}) + "\n")
        stream.flush()
        Path(ready).write_text("ready\n", encoding="utf-8")
        if process.stdout is None:
            raise SpawnError("eslogger stdout unavailable")
        try:
            for line in process.stdout:
                try:
                    event = json.loads(line)
                except json.JSONDecodeError as error:
                    raise SpawnError(f"malformed eslogger output: {error}") from error
                observed_at = _mach_time_seconds(event.get("mach_time"))
                stream.write(json.dumps({"observed_at": observed_at, "event": event}) + "\n")
                stream.flush()
        finally:
            if process.poll() is None:
                process.send_signal(signal.SIGTERM)
            process.wait(timeout=5)
            stream.write(json.dumps({"kind": "collector", "status": "stopped",
                                     "observed_at": time.monotonic()}) + "\n")
            stream.flush()
        if process.returncode not in (0, -signal.SIGTERM, 128 + signal.SIGTERM):
            detail = process.stderr.read().strip()
            raise SpawnError(f"eslogger stopped unexpectedly: {detail or process.returncode}")


def self_test():
    fixtures = Path(__file__).resolve().parent / "fixtures"
    start, end = 100.0, 400.0
    quiet = account_events(fixtures / "darwin-spawn-quiet.jsonl", start, end, 10, 20)
    assert quiet == {"host": [0, 0, 0, 0, 0], "daemon": [0, 0, 0, 0, 0]}
    assert result_gate(quiet)

    children = account_events(fixtures / "darwin-spawn-short-child.jsonl", start, end, 10, 20)
    assert children["host"] == [2, 0, 0, 0, 0]
    assert not result_gate(children)

    # An in-window launch immediately after the settle boundary must fail.
    post_settle = account_events(fixtures / "darwin-spawn-post-settle.jsonl", start, end, 10, 20)
    assert post_settle["host"] == [1, 0, 0, 0, 0]
    assert not result_gate(post_settle)

    # Missing collector evidence is an error, never an empty quiet window.
    try:
        account_events(fixtures / "darwin-spawn-unavailable.jsonl", start, end, 10, 20)
    except SpawnError:
        pass
    else:
        raise AssertionError("empty collector evidence passed")

    print("darwin-spawn self-test: 4 cases passed")


def main():
    if sys.argv[1:] == ["--self-test"]:
        self_test()
        return 0
    parser = argparse.ArgumentParser()
    subparsers = parser.add_subparsers(dest="command", required=True)
    capture = subparsers.add_parser("capture")
    capture.add_argument("--eslogger", default="/usr/bin/eslogger")
    capture.add_argument("--output", required=True)
    capture.add_argument("--ready", required=True)
    summarize = subparsers.add_parser("summarize")
    summarize.add_argument("--input", required=True)
    summarize.add_argument("--start", type=float, required=True)
    summarize.add_argument("--end", type=float, required=True)
    summarize.add_argument("--host-pid", type=int, required=True)
    summarize.add_argument("--daemon-pid", type=int)
    args = parser.parse_args()
    try:
        if args.command == "capture":
            _capture(args.eslogger, args.output, args.ready)
        else:
            counts = account_events(args.input, args.start, args.end, args.host_pid,
                                    args.daemon_pid)
            counts["gate"] = result_gate(counts)
            print(json.dumps(counts, separators=(",", ":")))
    except (SpawnError, OSError, subprocess.SubprocessError) as error:
        print(f"darwin-spawn: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
