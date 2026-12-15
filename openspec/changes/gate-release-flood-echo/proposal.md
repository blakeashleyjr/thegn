# Gate release keystroke echoes under a pane flood

THE-3017 adds a release gate for a quiet pane's keystroke echoes while one
of four panes floods output. The existing flood harness also needs to
distinguish rendered marker output from the shell's display of typed commands.

The gate runs in performance CI on x86_64 Linux and Apple silicon macOS.
It measures individual echoes at the captured PTY, checks the exact
marker-file history, and fails on missing echoes or failed frame writes.
