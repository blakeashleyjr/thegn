#!/usr/bin/env python3
"""Sample client-wide context switches and SQLite WAL updates during idle."""

import json
import os
import sys
import time


def context_switches(pid):
    values = {}
    with open(f"/proc/{pid}/status", encoding="ascii") as status:
        for line in status:
            if line.startswith(("voluntary_ctxt_switches:", "nonvoluntary_ctxt_switches:")):
                name, value = line.split(":", 1)
                values[name] = int(value.strip())
    return sum(values.values())


def wal_signature(path):
    try:
        stat = os.stat(path + "-wal")
    except FileNotFoundError:
        return None
    return stat.st_mtime_ns, stat.st_size


def main():
    pid = int(sys.argv[1])
    database = sys.argv[2]
    duration = float(sys.argv[3])
    start = time.monotonic()
    initial_switches = context_switches(pid)
    previous_wal = wal_signature(database)
    wal_updates = 0
    deadline = start + duration
    while time.monotonic() < deadline:
        time.sleep(min(0.25, max(0, deadline - time.monotonic())))
        current_wal = wal_signature(database)
        if current_wal != previous_wal and current_wal is not None:
            wal_updates += 1
        previous_wal = current_wal
    elapsed = time.monotonic() - start
    final_switches = context_switches(pid)
    print(
        json.dumps(
            {
                "context_switches_per_s": round(
                    (final_switches - initial_switches) / elapsed, 3
                ),
                "wal_updates": wal_updates,
            }
        )
    )


if __name__ == "__main__":
    main()
