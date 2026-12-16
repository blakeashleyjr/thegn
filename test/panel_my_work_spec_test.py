"""Keep the My Work panel specification aligned with its Enter and branch keys."""

from pathlib import Path
import unittest


ROOT = Path(__file__).resolve().parents[1]


class MyWorkPanelSpecTests(unittest.TestCase):
    def setUp(self):
        self.spec = " ".join((ROOT / "openspec/specs/panel/spec.md").read_text().split())

    def test_unlinked_row_enter_and_issue_branch_contracts_are_separate(self):
        self.assertNotIn("offer to create one from the issue", self.spec)
        self.assertIn(
            "Enter MUST jump to a linked worktree; when none is linked, it MUST "
            "open the in-app PR view for a same-repo PR, otherwise open the "
            "browser when the row has a URL.",
            self.spec,
        )
        self.assertIn("#### Scenario: Enter opens an unlinked row", self.spec)
        self.assertIn(
            "Enter opens the in-app PR view for a same-repo PR, otherwise opens the browser when the row has a URL",
            self.spec,
        )
        self.assertIn("#### Scenario: `b` branches an issue row", self.spec)
        self.assertIn("pressing `b` branches from that issue", self.spec)
        self.assertNotIn("**AND** `b` branches", self.spec)


if __name__ == "__main__":
    unittest.main()
