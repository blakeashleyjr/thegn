import pathlib
import tempfile
import threading
import time
import unittest

from remote_view_receipt import profile_errors, receipt_errors, wait_for_complete_receipt


def receipt(*, complete: bool) -> str:
    lines = [
        '  treeitem "Worktree gui-remote, 1 changed file" [selected]',
        '  group "Details panel"',
        '    text "REMOTE-NOTE.md, untracked"',
    ]
    if complete:
        lines.extend(['    text "CI"', '    text "not configured"'])
    return "\n".join(lines) + "\n"


class RemoteViewReceiptTests(unittest.TestCase):
    def test_panel_projection_exposes_an_unavailable_ci_field(self):
        with tempfile.TemporaryDirectory() as directory:
            path = pathlib.Path(directory) / "receipt.txt"
            path.write_text(receipt(complete=True), encoding="utf-8")
            self.assertEqual(receipt_errors(path), [])

    def test_wait_ignores_incomplete_frame_then_accepts_complete_frame(self):
        with tempfile.TemporaryDirectory() as directory:
            path = pathlib.Path(directory) / "receipt.txt"
            path.write_text(receipt(complete=False), encoding="utf-8")
            result = []
            waiter = threading.Thread(
                target=lambda: result.append(wait_for_complete_receipt(path, 2.0))
            )
            waiter.start()
            time.sleep(0.15)
            path.write_text(receipt(complete=True), encoding="utf-8")
            waiter.join(timeout=2.0)
            self.assertEqual(result, [True])

    def test_database_in_the_profile_used_by_the_gui_is_rejected(self):
        with tempfile.TemporaryDirectory() as directory:
            profile = pathlib.Path(directory) / "client-profile"
            state = profile / "state" / "thegn"
            state.mkdir(parents=True)
            (state / "client.db").touch()
            self.assertTrue(any("database" in error for error in profile_errors(profile)))


if __name__ == "__main__":
    unittest.main()
