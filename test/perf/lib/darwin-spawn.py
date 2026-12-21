#!/usr/bin/env python3
"""Collect and account for Darwin Endpoint Security exec events."""

import argparse
import ctypes
from functools import cache
import json
import os
import queue
import re
import signal
import subprocess
import sys
import threading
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
        actor = event["process"]["audit_token"]
        actor_pid = _pid(actor["pid"], "actor pid")
        actor_version = _pid(actor["pidversion"], "actor pidversion")
        target_pid = _pid(target["audit_token"]["pid"], "target pid")
        target_version = _pid(target["audit_token"]["pidversion"], "target pidversion")
        parent_pid = _pid(target["parent_audit_token"]["pid"], "parent pid")
        parent_version = _pid(target["parent_audit_token"]["pidversion"], "parent pidversion")
    except (KeyError, TypeError) as error:
        raise SpawnError(f"malformed eslogger exec event: {error}") from error
    return ((actor_pid, actor_version), (parent_pid, parent_version),
            (target_pid, target_version))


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


def _descendants(roots):
    try:
        output = subprocess.run(["/bin/ps", "-axo", "pid=,ppid="], check=True,
                                capture_output=True, text=True, timeout=3).stdout
    except (OSError, subprocess.SubprocessError) as error:
        raise SpawnError(f"cannot snapshot Darwin process ancestry: {error}") from error
    parents = {}
    for line in output.splitlines():
        fields = line.split()
        if len(fields) == 2 and all(re.fullmatch(r"[0-9]+", value) for value in fields):
            parents[int(fields[0])] = int(fields[1])
    missing_roots = set(roots.values()) - set(parents)
    if missing_roots:
        raise SpawnError(f"cannot seed missing process root(s): {sorted(missing_roots)}")
    result = {name: set() for name in roots}
    for pid in parents:
        current = pid
        seen = set()
        while current and current not in seen:
            if current in roots.values():
                owner = next(name for name, root in roots.items() if root == current)
                result[owner].add(pid)
                break
            seen.add(current)
            current = parents.get(current, 0)
    return result


def account_events(path, start, end, host_pid, daemon_pid, window_seconds=60, seed_path=None):
    minute_count = round((end - start) / window_seconds) if window_seconds > 0 else 0
    if (end <= start or window_seconds <= 0 or minute_count < 1 or
            abs((end - start) - minute_count * window_seconds) >= 0.1):
        raise SpawnError("measurement window must be a positive whole number of minutes")
    minutes = minute_count
    owners = {"host": {(host_pid, None)},
              "daemon": set() if daemon_pid is None else {(daemon_pid, None)}}
    if seed_path is not None:
        try:
            seed = json.loads(Path(seed_path).read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as error:
            raise SpawnError(f"cannot read Darwin ancestry seed: {error}") from error
        for owner in owners:
            for pid in seed.get(owner, []):
                owners[owner].add((pid, None))
    counts = {name: [0] * minutes for name in owners}
    collector_start = None
    collector_stop = None
    previous_sequence = None
    saw_before = False
    saw_after = False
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
            sequence = record.get("global_seq_num")
            if not isinstance(sequence, int) or sequence < 1:
                raise SpawnError("missing or invalid Endpoint Security sequence number")
            if previous_sequence is not None and sequence != previous_sequence + 1:
                raise SpawnError("Endpoint Security sequence gap in capture")
            previous_sequence = sequence
            actor = tuple(record["actor"])
            parent = tuple(record["parent"])
            child = tuple(record["child"])
            if len(actor) != 2 or len(parent) != 2 or len(child) != 2:
                raise SpawnError("malformed compact process identity")
            if any(not isinstance(value, int) or value < 1
                   for identity in (actor, parent, child) for value in identity):
                raise SpawnError("invalid compact process identity")
            if observed < start:
                saw_before = True
            if observed > end:
                saw_after = True
            # A root PID is supplied before its first observed exec, then bound
            # to the audit-token pidversion. Descendants always use both fields.
            for _, members in owners.items():
                for member in tuple(members):
                    if member[0] in (actor[0], parent[0]) and member[1] is None:
                        identity = actor if member[0] == actor[0] else parent
                        members.remove(member)
                        members.add(identity)
                        break
        except (json.JSONDecodeError, KeyError, TypeError, SpawnError) as error:
            raise SpawnError(f"capture line {number}: {error}") from error
        if observed > end:
            continue
        for owner, members in owners.items():
            parent_identity = next((member for member in members
                                    if member[0] == parent[0] and
                                    (member[1] is None or member[1] == parent[1])), None)
            if parent_identity is not None:
                if observed >= start and observed < end:
                    counts[owner][int((observed - start) // window_seconds)] += 1
                # Remove a reused PID only after matching the full parent
                # identity; pidversion distinguishes a new process at that PID.
                members.difference_update(member for member in members
                                          if member[0] == child[0] and member != child)
                members.add(child)
                break
    if collector_start is None or collector_stop is None:
        raise SpawnError("eslogger capture is missing complete collector boundary evidence")
    if collector_start > start or collector_stop < end:
        raise SpawnError("eslogger collector did not cover the complete measurement window")
    if not saw_before or not saw_after:
        raise SpawnError("Endpoint Security delivery was not confirmed on both window boundaries")
    return {owner: values for owner, values in counts.items()}


def result_gate(counts):
    if not counts or not counts.get("host") or not counts.get("daemon"):
        raise SpawnError("host or daemon per-minute evidence missing")
    if len(counts["host"]) != len(counts["daemon"]):
        raise SpawnError("host and daemon minute counts do not align")
    return all(value == 0 for values in counts.values() for value in values)


def summarize_result(path, start, end, host_pid, daemon_pid, window_seconds=60,
                     seed_path=None):
    counts = account_events(path, start, end, host_pid, daemon_pid, window_seconds, seed_path)
    counts["gate"] = result_gate(counts)
    return counts


def _stop_process_group(process):
    try:
        os.killpg(process.pid, signal.SIGTERM)
    except ProcessLookupError:
        pass
    if process.poll() is None:
        try:
            process.wait(timeout=2)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            process.wait(timeout=2)
    deadline = time.monotonic() + 2
    while time.monotonic() < deadline:
        try:
            os.killpg(process.pid, 0)
        except ProcessLookupError:
            break
        time.sleep(0.05)
    else:
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass


def _launch_probe():
    probe = subprocess.Popen(["/usr/bin/true"], start_new_session=True)
    probe.wait(timeout=3)
    return probe.pid


def _request_stop(stop_requested, _signum, _frame):
    stop_requested.set()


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
        # eslogger excludes its own process group. Keep its group separate from
        # both benchmark roots so their direct children remain visible.
        process = subprocess.Popen(command, stdout=subprocess.PIPE,
                                   text=True, bufsize=1,
                                   start_new_session=True)
        messages = queue.Queue()
        def read_events():
            assert process.stdout is not None
            for line in process.stdout:
                messages.put(line)
            messages.put(None)

        reader = threading.Thread(target=read_events, daemon=True)
        reader.start()
        stop_requested = threading.Event()
        signal.signal(signal.SIGTERM, lambda signum, frame: _request_stop(
            stop_requested, signum, frame
        ))
        stream.write(json.dumps({"kind": "collector", "status": "started",
                                 "observed_at": time.monotonic()}) + "\n")
        stream.flush()
        sequence = None
        try:
            # Probe outside eslogger's process group. Readiness now means an
            # Endpoint Security event was delivered, not merely that it stayed up.
            readiness_pid = _launch_probe()
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                sequence, child_pid = _capture_next(
                    messages, stream, deadline, sequence
                )
                if child_pid == readiness_pid:
                    break
            else:
                raise SpawnError("eslogger delivered no readiness event")
            Path(ready).write_text("ready\n", encoding="utf-8")
            while not stop_requested.is_set():
                try:
                    item = messages.get(timeout=0.1)
                except queue.Empty:
                    continue
                if item is None:
                    raise SpawnError("eslogger stdout closed unexpectedly")
                sequence, _, _ = _write_event(item, stream, sequence)
            # Force a post-window event and drain through its delivery before
            # accepting the capture as complete.
            post_probe_after = time.monotonic()
            post_probe_pid = _launch_probe()
            deadline = time.monotonic() + 5
            while True:
                item = messages.get(timeout=max(0.01, deadline - time.monotonic()))
                if item is None:
                    raise SpawnError("eslogger stdout closed before post-window coverage")
                sequence, observed_at, child_pid = _write_event(
                    item, stream, sequence
                )
                if child_pid == post_probe_pid and observed_at > post_probe_after:
                    break
                if time.monotonic() >= deadline:
                    raise SpawnError("eslogger did not drain the post-window event")
        except queue.Empty as error:
            raise SpawnError("eslogger output timed out") from error
        finally:
            _stop_process_group(process)
            stream.write(json.dumps({"kind": "collector", "status": "stopped",
                                     "observed_at": time.monotonic()}) + "\n")
            stream.flush()
        if process.returncode not in (0, -signal.SIGTERM, 128 + signal.SIGTERM):
            raise SpawnError(f"eslogger stopped unexpectedly: {process.returncode}")


def _write_event(line, stream, sequence):
    try:
        event = json.loads(line)
        seq = event["global_seq_num"]
        actor, parent, child = _exec_fields(event)
        observed_at = _mach_time_seconds(event.get("mach_time"))
    except (json.JSONDecodeError, KeyError, TypeError, SpawnError) as error:
        raise SpawnError(f"malformed eslogger output: {error}") from error
    if not isinstance(seq, int) or seq < 1:
        raise SpawnError("eslogger event has no global sequence number")
    if sequence is not None and seq != sequence + 1:
        raise SpawnError("Endpoint Security sequence gap while collecting")
    # Store only what attribution and stream coverage need; args/env can include
    # unrelated users' private data.
    compact = {"observed_at": observed_at, "global_seq_num": seq,
               "actor": actor, "parent": parent, "child": child}
    stream.write(json.dumps(compact) + "\n")
    stream.flush()
    return seq, observed_at, child[0]


def _capture_next(messages, stream, deadline, sequence):
    try:
        line = messages.get(timeout=max(0.01, deadline - time.monotonic()))
    except queue.Empty:
        return sequence, None
    if line is None:
        raise SpawnError("eslogger stdout closed before readiness")
    event_sequence, _, child_pid = _write_event(line, stream, sequence)
    return event_sequence, child_pid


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
    cases = 4

    for name in ("marker-only", "sequence-gap", "truncated"):
        try:
            account_events(fixtures / f"darwin-spawn-{name}.jsonl", start, end, 10, 20)
        except SpawnError:
            pass
        else:
            raise AssertionError(f"{name} Endpoint Security evidence passed")
        command = [sys.executable, str(Path(__file__).resolve()), "summarize",
                   "--input", str(fixtures / f"darwin-spawn-{name}.jsonl"),
                   "--start", str(start), "--end", str(end),
                   "--host-pid", "10", "--daemon-pid", "20"]
        completed = subprocess.run(command, capture_output=True, text=True, check=False)
        assert completed.returncode != 0 and not completed.stdout, (name, completed)
        cases += 1

    daemon_child = account_events(
        fixtures / "darwin-spawn-daemon-child.jsonl", start, end, 10, 20
    )
    assert daemon_child["host"] == [0, 0, 0, 0, 0]
    assert daemon_child["daemon"] == [1, 0, 0, 0, 0]
    assert not result_gate(daemon_child)
    cases += 1

    preexisting = fixtures / "darwin-spawn-preexisting-descendant.jsonl"
    without_seed = account_events(preexisting, start, end, 10, 20)
    seeded = account_events(preexisting, start, end, 10, 20,
                            seed_path=fixtures / "darwin-spawn-preexisting-seed.json")
    assert without_seed["host"][0] == 0 and seeded["host"][0] == 1
    assert not result_gate(seeded)
    cases += 1

    # Exercise the same JSON receipt and process status used by cpu-sample.sh.
    for fixture, expected_status, expected_exit in (
        ("darwin-spawn-quiet.jsonl", "measured", 0),
        ("darwin-spawn-post-settle.jsonl", "failed", 2),
        ("darwin-spawn-daemon-child.jsonl", "failed", 2),
    ):
        command = [sys.executable, str(Path(__file__).resolve()), "summarize",
                   "--input", str(fixtures / fixture), "--start", str(start),
                   "--end", str(end), "--host-pid", "10", "--daemon-pid", "20"]
        completed = subprocess.run(command, capture_output=True, text=True, check=False)
        receipt = json.loads(completed.stdout)
        assert completed.returncode == expected_exit, (fixture, completed.returncode)
        assert receipt["status"] == expected_status, receipt
        cases += 1

    # The collector is in its own process group. Killing the parent must also
    # close inherited stdout held by a child, within the bounded shutdown.
    interrupted = threading.Event()
    _request_stop(interrupted, signal.SIGTERM, None)
    assert interrupted.is_set(), "collector interruption did not request shutdown"
    holder = subprocess.Popen(
        [sys.executable, "-c", "import subprocess,time; subprocess.Popen(['sleep','30']); time.sleep(30)"],
        stdout=subprocess.PIPE, start_new_session=True,
    )
    time.sleep(0.1)
    _stop_process_group(holder)
    assert holder.poll() is not None, "unresponsive collector process group survived teardown"
    cases += 2

    print(f"darwin-spawn self-test: {cases} cases passed")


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
    summarize.add_argument("--window-seconds", type=int, default=60)
    summarize.add_argument("--seed-pids")
    seed = subparsers.add_parser("seed")
    seed.add_argument("--host-pid", type=int, required=True)
    seed.add_argument("--daemon-pid", type=int)
    args = parser.parse_args()
    try:
        if args.command == "capture":
            _capture(args.eslogger, args.output, args.ready)
        elif args.command == "seed":
            roots = {"host": args.host_pid}
            if args.daemon_pid is not None:
                roots["daemon"] = args.daemon_pid
            print(json.dumps({owner: sorted(pids) for owner, pids in _descendants(roots).items()},
                             separators=(",", ":")))
        else:
            counts = summarize_result(args.input, args.start, args.end, args.host_pid,
                                      args.daemon_pid, args.window_seconds, args.seed_pids)
            counts["status"] = "measured" if counts["gate"] else "failed"
            print(json.dumps(counts, separators=(",", ":")))
            return 0 if counts["gate"] else 2
    except (SpawnError, OSError, subprocess.SubprocessError) as error:
        print(f"darwin-spawn: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
