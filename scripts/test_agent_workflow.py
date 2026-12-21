"""Offline workflow checks. Shared services and developer indexes stay optional."""

import argparse
import contextlib
import hashlib
import io
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import agent_metrics
import delivery_state


class AgentWorkflowTests(unittest.TestCase):
    def test_agent_entry_points(self):
        root = delivery_state.ROOT
        for guide in ("AGENTS.md", "docs/agent-workflow.md"):
            path = root / guide
            for link in re.findall(r"\]\(([^)]+)\)", path.read_text()):
                if not link.startswith(("https://", "#")):
                    self.assertTrue((path.parent / link.split("#")[0]).is_file(), link)

    def test_issue_context_reports_external_and_legacy_handoffs(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            (root / "issues").write_text(json.dumps({"issues": [
                {"issue": "THE-2", "project": "test", "no_spec_rationale": "Parent only."}
            ]}))
            (root / "index").write_text(json.dumps({"entries": [
                {"change": "old", "owners": [{"issue": "THE-1"}], "lifecycle": "archived",
                 "summary": "Historical behavior.", "archive_path": "openspec/changes/archive/old/"}
            ]}))
            (root / ".thegn/pipeline/THE-1").mkdir(parents=True)
            legacy_change = root / "openspec/changes/archive/old/handoff.md"
            legacy_change.parent.mkdir(parents=True)
            legacy_change.write_text("old issue handoff\n")
            state_home = root.parent / "state-home"
            for issue, expected in [("the-1", "openspec/changes/archive/old/"), ("THE-2", "Parent only."),
                                    ("THE-3", "Outside the reviewed active inventory")]:
                args = argparse.Namespace(root=root, index="index", issues="issues", issue=issue)
                out = io.StringIO()
                with patch.dict("os.environ", {"XDG_STATE_HOME": str(state_home)}):
                    with contextlib.redirect_stdout(out):
                        self.assertEqual(0, delivery_state.command_context(args))
                self.assertIn(expected, out.getvalue())
                if issue == "the-1":
                    expected_handoff = (
                        state_home / "thegn/worktrees"
                        / hashlib.sha256(os.fsencode(root.resolve())).hexdigest()
                        / "pipeline/THE-1"
                    )
                    self.assertEqual(
                        delivery_state.issue_handoff_dir(root, "THE-1", state_home),
                        expected_handoff,
                    )
                    self.assertIn("Legacy handoffs: .thegn/pipeline/THE-1/", out.getvalue())
                    self.assertIn(
                        "Legacy handoff: openspec/changes/archive/old/handoff.md",
                        out.getvalue(),
                    )
                    self.assertIn(
                        f"Handoffs (per-worktree state; write new notes here): "
                        f"{delivery_state.issue_handoff_dir(root, 'THE-1', state_home)}/",
                        out.getvalue(),
                    )
                    self.assertFalse(
                        delivery_state.issue_handoff_dir(root, "THE-1", state_home)
                        .is_relative_to(root)
                    )
                    self.assertNotIn("Handoffs: .thegn/pipeline", out.getvalue())

    def test_task_progress_counts_indented_checkboxes(self):
        # Regression: nested `  - [ ]` subtasks were skipped, so a change with
        # unticked subtasks counted as complete.
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            tasks = root / "openspec/changes/demo/tasks.md"
            tasks.parent.mkdir(parents=True)
            tasks.write_text(
                "- [x] 9.1 parent\n"
                "  - [ ] 9.2 run the gates\n"
                "\t* [X] 9.3 star\n"
                "\u00a0- [ ] 9.4 non-breaking-space child\n"
            )
            self.assertEqual((2, 1), delivery_state.task_progress(root, "demo"))

    def test_issue_handoff_directory_is_scoped_to_the_worktree(self):
        with tempfile.TemporaryDirectory() as temp:
            base = Path(temp)
            state_home = base / "state"
            first = delivery_state.issue_handoff_dir(base / "checkout-a", "THE-1", state_home)
            second = delivery_state.issue_handoff_dir(base / "checkout-b", "THE-1", state_home)
            self.assertTrue(first.is_relative_to(state_home / "thegn/worktrees"))
            self.assertFalse(first.is_relative_to(base / "checkout-a"))
            self.assertNotEqual(first, second)

    def test_relative_xdg_state_home_does_not_put_handoffs_in_checkout(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            with patch.dict("os.environ", {"XDG_STATE_HOME": "relative/state"}, clear=True):
                handoffs = delivery_state.issue_handoff_dir(root, "THE-1")
            self.assertTrue(handoffs.is_absolute())
            self.assertFalse(handoffs.is_relative_to(root))

    def test_issue_handoff_cli_matches_agent_context_full_path(self):
        cli = shutil.which("thegn")
        if cli is None:
            self.skipTest("thegn CLI is not on PATH")
        with tempfile.TemporaryDirectory() as temp:
            base = Path(temp)
            name = "checkout with trailing space " if os.name != "nt" else "checkout"
            root = base / name
            root.mkdir()
            subprocess.run(["git", "init", "-q", str(root)], check=True)
            state_home = base / "state-home"
            env = os.environ.copy()
            env["XDG_STATE_HOME"] = str(state_home)
            output = subprocess.run(
                [cli, "issue", "handoff", "THE-3117"],
                cwd=root,
                env=env,
                check=True,
                capture_output=True,
                text=True,
            ).stdout.rstrip("\n")
            self.assertEqual(
                Path(output),
                delivery_state.issue_handoff_dir(root, "THE-3117", state_home),
            )

    def test_counter_is_cumulative_and_counts_session_once(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "session.jsonl"
            events = [{"type": "session_meta", "payload": {"id": "session"}}]
            for total, cached in [(18, 8), (40, 18)]:
                usage = {"input_tokens": total, "cached_input_tokens": cached}
                events.append({"type": "event_msg", "payload": {"type": "token_count",
                               "info": {"total_token_usage": usage}}})
            path.write_text("".join(json.dumps(event) + "\n" for event in events))
            self.assertEqual(22, agent_metrics.codex_inputs([path]))
            with self.assertRaises(ValueError):
                agent_metrics.codex_inputs([path, path])


if __name__ == "__main__":
    unittest.main()
