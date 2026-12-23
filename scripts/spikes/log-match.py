#!/usr/bin/env python3
"""Count tagged unified-log event records, excluding stream predicate headers."""
import json
import sys


style, tag, path, launch_marker = sys.argv[1:5]
if launch_marker != "yes":
    print(0)
    raise SystemExit(0)

matches = 0
with open(path, encoding="utf-8", errors="replace") as capture:
    for line in capture:
        if style == "ndjson":
            try:
                event = json.loads(line)
            except (ValueError, TypeError):
                continue
            message = event.get("eventMessage", "") if isinstance(event, dict) else ""
            if isinstance(message, str) and tag in message:
                matches += 1
        elif tag in line and not line.startswith(("Filtering the log", "Predicate:")):
            matches += 1
print(matches)
