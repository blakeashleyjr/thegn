#!/usr/bin/env python3
"""Count open descriptors owned by one process and its descendant tree."""

import json
import os
import sys
from pathlib import Path


def proc_stat(pid):
    raw = Path(f"/proc/{pid}/stat").read_text(encoding="ascii")
    tail = raw[raw.rfind(") ") + 2 :].split()
    # tail[0] is state (field 3); ppid is field 4 and starttime is field 22.
    return int(tail[1]), int(tail[19])


def process_table():
    processes = {}
    for entry in os.scandir("/proc"):
        if not entry.name.isdigit():
            continue
        try:
            ppid, starttime = proc_stat(entry.name)
        except (FileNotFoundError, ProcessLookupError, PermissionError, ValueError, IndexError):
            continue
        processes[int(entry.name)] = (ppid, starttime)
    return processes


def descendants_of(processes, root):
    descendants = []
    frontier = [root]
    while frontier:
        parent = frontier.pop()
        children = sorted(pid for pid, (ppid, _) in processes.items() if ppid == parent)
        descendants.extend(children)
        frontier.extend(children)
    return descendants


def snapshot(root, expected_starttime):
    root = int(root)
    processes = process_table()

    if processes.get(root, (None, None))[1] != int(expected_starttime):
        raise ValueError("daemon identity changed before descriptor sample")

    descendants = descendants_of(processes, root)

    def fd_count(pid):
        before = proc_stat(pid)[1]
        count = sum(1 for _ in os.scandir(f"/proc/{pid}/fd"))
        after = proc_stat(pid)[1]
        if before != after or processes.get(pid, (None, None))[1] != before:
            raise ValueError(f"process identity changed during descriptor sample: {pid}")
        return count

    own = fd_count(root)
    children = [{"pid": pid, "fds": fd_count(pid)} for pid in descendants]
    after = process_table()
    if after.get(root, (None, None))[1] != int(expected_starttime):
        raise ValueError("daemon identity changed after descriptor sample")
    if [(pid, processes[pid][1]) for pid in descendants] != [
        (pid, after[pid][1]) for pid in descendants_of(after, root)
    ]:
        raise ValueError("daemon descendant tree changed during descriptor sample")
    return {
        "daemon_fds": own,
        "descendant_processes": len(children),
        "descendant_fds": sum(child["fds"] for child in children),
        "descendants": children,
    }


def main():
    if len(sys.argv) != 3:
        raise ValueError("usage: proc-tree-fds.py PID STARTTIME")
    print(json.dumps(snapshot(sys.argv[1], sys.argv[2]), separators=(",", ":")))


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError) as error:
        print(error, file=sys.stderr)
        raise SystemExit(1)
