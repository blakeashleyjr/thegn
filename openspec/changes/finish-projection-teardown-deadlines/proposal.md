# Finish projection teardown deadline handling

Close-time projection unmount errors are currently hidden, and the Windows
plugin timeout path synchronously waits for the `taskkill` helper. Report
projection teardown failures with worktree context and hand off kill-helper
children to the existing bounded-caller reaper path.

This does not change sandbox profiles, credential or environment passthrough,
the read-only gitconfig mount, network mode, or missing-projection policy.
