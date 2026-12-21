#!/usr/bin/env python3
"""Fail-closed checks for the subscribed daemon soak's native view stream."""

import json
import sys
from pathlib import Path


def read(path: Path):
    raw = path.read_bytes()
    if raw and not raw.endswith(b"\n"):
        raise ValueError("native view stream ends with a partial line")
    frames = []
    for number, line in enumerate(raw.decode("utf-8").splitlines(), 1):
        try:
            frame = json.loads(line)
        except json.JSONDecodeError as error:
            raise ValueError(f"invalid frame at line {number}: {error}") from error
        if not isinstance(frame, dict):
            raise ValueError(f"frame {number} is not an object")
        frames.append(frame)
    return frames


def body_of(frame):
    body = frame.get("body")
    if isinstance(body, str):
        try:
            body = json.loads(body)
        except json.JSONDecodeError:
            return None
    return body if isinstance(body, dict) else None


def usable(topic, frame, worktree_id, selected_path):
    if (frame.get("stale") is not False or body_of(frame) is None
            or not isinstance(frame.get("epoch"), int)
            or isinstance(frame.get("epoch"), bool) or frame["epoch"] <= 0
            or not isinstance(frame.get("incarnation"), int)
            or isinstance(frame.get("incarnation"), bool) or frame["incarnation"] <= 0
            or not isinstance(frame.get("rev"), int)
            or isinstance(frame.get("rev"), bool) or frame["rev"] <= 0):
        return False
    body = body_of(frame)
    if topic == "sidebar":
        rows = body.get("worktrees")
        return isinstance(rows, list) and any(
            isinstance(row, dict) and row.get("id") == worktree_id
            and row.get("path") == selected_path
            for row in rows
        )
    if body.get("state") != "ready":
        return False
    value = body.get("value")
    if not isinstance(value, dict):
        return False
    files = value.get("files")
    if not isinstance(files, list) or any(
        not isinstance(row, dict)
        or not isinstance(row.get("path"), str)
        or not isinstance(row.get("code"), str)
        or ("blob" in row and not isinstance(row["blob"], str))
        for row in files
    ):
        return False
    return (
        isinstance(value.get("truncated"), bool)
        and ("index_tree" not in value or value["index_tree"] is None
             or isinstance(value["index_tree"], str))
    )


def selected_id(frames, selected_path):
    for frame in reversed(frames):
        if frame.get("kind") != "view_snapshot" or frame.get("topic") != "sidebar":
            continue
        body = body_of(frame)
        rows = body.get("worktrees") if body is not None else None
        if frame.get("stale") is not False or not isinstance(rows, list):
            continue
        matches = [row for row in rows if isinstance(row, dict) and row.get("path") == selected_path]
        ids = {row.get("id") for row in matches if isinstance(row.get("id"), str)}
        if len(ids) == 1 and len(matches) == 1:
            return ids.pop()
    raise ValueError(f"missing fresh sidebar row for {selected_path}")


def check(path: Path, selected_path: str, worktree_id: str, mode: str):
    if mode not in {"ready", "window"}:
        raise ValueError(f"unknown mode: {mode}")
    frames = read(path)
    panel_topic = f"panel:{worktree_id}:git"
    expected = {"sidebar", panel_topic}
    latest = {}
    identities = {}
    lost = set()
    unusable = set()
    acquired = False
    for frame in frames:
        topic = frame.get("topic")
        if topic not in expected:
            continue
        kind = frame.get("kind")
        if kind == "view_gone":
            if acquired:
                lost.add(topic)
            latest.pop(topic, None)
            identities.pop(topic, None)
        elif kind == "view_snapshot":
            identity = (frame.get("epoch"), frame.get("incarnation"))
            if acquired and topic in identities and identities[topic] != identity:
                unusable.add(topic)
            if usable(topic, frame, worktree_id, selected_path):
                latest[topic] = frame
                identities[topic] = identity
            elif acquired:
                unusable.add(topic)
        elif kind == "view_delta":
            previous = latest.get(topic)
            identity = (frame.get("epoch"), frame.get("incarnation"))
            if previous is None or topic in lost:
                if acquired:
                    unusable.add(topic)
                continue
            if (identity != identities.get(topic)
                    or frame.get("base_rev") != previous.get("rev")
                    or not isinstance(frame.get("rev"), int)
                    or not isinstance(frame.get("base_rev"), int)
                    or frame["rev"] <= frame["base_rev"]
                    or body_of(frame) is None):
                unusable.add(topic)
                continue
            latest[topic] = {**previous, **frame, "body": frame["body"]}
            if acquired and not usable(topic, latest[topic], worktree_id, selected_path):
                unusable.add(topic)
        if not acquired and expected.issubset(latest):
            acquired = all(usable(t, latest[t], worktree_id, selected_path) for t in expected)
            if acquired:
                # Before both topics have a valid initial snapshot, incomplete
                # frames are warm-up noise. Continuity starts at this boundary.
                lost.clear()
                unusable.clear()
                identities = {
                    t: (latest[t].get("epoch"), latest[t].get("incarnation")) for t in expected
                }
    if not expected.issubset(latest):
        raise ValueError(f"missing snapshots for {sorted(expected - latest.keys())}")
    if mode == "window" and (not acquired or lost or unusable):
        raise ValueError(f"topic gap or unusable frame: lost={sorted(lost)} unusable={sorted(unusable)}")
    if any(not usable(t, latest[t], worktree_id, selected_path) for t in expected):
        raise ValueError("selected sidebar or ready Git panel snapshot is missing or malformed")
    return worktree_id


def fixture_self_test():
    sidebar = {"kind": "view_snapshot", "topic": "sidebar", "epoch": 1,
               "incarnation": 2, "rev": 4, "stale": False,
               "body": {"worktrees": [{"id": "wt-1", "path": "/repo/wt-1"}]}}
    panel_topic = "panel:wt-1:git"
    panel = {"kind": "view_snapshot", "topic": panel_topic, "epoch": 1,
             "incarnation": 3, "rev": 7, "stale": False,
             "body": {"state": "ready", "value": {
                 "files": [{"path": "a", "code": "M "}],
                 "truncated": False,
             }}}
    good = [sidebar, panel]
    assert check_frames(good, "/repo/wt-1", "wt-1", "ready")
    delta = {"kind": "view_delta", "topic": panel_topic, "epoch": 1,
             "incarnation": 3, "base_rev": 7, "rev": 8,
             "body": {"state": "ready", "value": {
                 "files": [{"path": "a", "code": "M "}],
                 "truncated": False,
             }}}
    assert check_frames(good + [delta], "/repo/wt-1", "wt-1", "window")
    cases = [
        ([{**sidebar, "stale": True}, panel], "ready"),
        ([{**sidebar, "body": None}, panel], "ready"),
        (good + [{**panel, "incarnation": 4}], "window"),
        (good + [{**delta, "base_rev": 6}], "window"),
        ([sidebar, {**panel, "body": {"state": "ready"}}], "ready"),
        ([sidebar, {**panel, "body": {"state": "ready", "value": None}}], "ready"),
        ([sidebar, {**panel, "body": {"state": "ready", "value": "malformed"}}], "ready"),
        ([sidebar, {**panel, "body": {"state": "ready", "value": {
            "files": "invalid", "truncated": False,
        }}}], "ready"),
        ([sidebar, {**panel, "body": {"state": "ready", "value": {
            "files": [{"path": "a", "code": 2}], "truncated": False,
        }}}], "ready"),
        (good + [{**delta, "body": {"state": "ready"}}], "window"),
        (good + [{**delta, "body": {"state": "ready", "value": None}}], "window"),
        (good + [{**delta, "body": {"state": "ready", "value": []}}], "window"),
        (good + [{**delta, "body": {"state": "ready", "value": {
            "files": "invalid", "truncated": False,
        }}}], "window"),
        ([{**sidebar, "epoch": "1"}, panel], "ready"),
        ([sidebar, {**panel, "body": {"state": "ready", "value": {
            "files": "malformed", "truncated": False,
        }}}, {**delta, "base_rev": 7}], "window"),
    ]
    for frames, mode in cases:
        try:
            check_frames(frames, "/repo/wt-1", "wt-1", mode)
        except ValueError:
            continue
        raise AssertionError(f"fixture unexpectedly passed: {frames}")
    print(f"native view fixtures: PASS ({len(cases) + 2} cases)")


def check_frames(frames, selected_path, worktree_id, mode):
    # Same state machine as check(), while keeping fixtures independent of files.
    import tempfile

    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / "frames.ndjson"
        path.write_text("".join(json.dumps(frame) + "\n" for frame in frames))
        check(path, selected_path, worktree_id, mode)
    return True


def main():
    args = sys.argv[1:]
    try:
        if args == ["self-test"]:
            fixture_self_test()
            return 0
        if len(args) == 3 and args[0] == "select":
            print(selected_id(read(Path(args[1])), args[2]))
            return 0
        if len(args) == 4 and args[0] in {"ready", "window"}:
            check(Path(args[1]), args[2], args[3], args[0])
            return 0
        raise ValueError("usage: native-view-proof.py self-test | select FILE PATH | ready|window FILE PATH ID")
    except (OSError, ValueError, AssertionError) as error:
        print(error, file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
