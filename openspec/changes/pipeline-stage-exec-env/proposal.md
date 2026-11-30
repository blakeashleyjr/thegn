# Pipeline stage execution environments

Pipeline lane worktrees need an explicit execution environment independent of
the process environment overlay used by a stage's agent. A pipeline default
and per-stage override let automation create or pin a lane through the same
worktree placement path as `thegn wt new --env`.

Remote stage documentation must describe the host report handoff and avoid
implying that host-only paths are mounted in provider environments.
