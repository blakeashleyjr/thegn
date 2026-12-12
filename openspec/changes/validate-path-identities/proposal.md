# Validate names at workspace and control boundaries

THE-3000 makes externally supplied worktree, branch, environment, and agent
names safe before normalization, lookup, repository probes, or process launch.
The CLI, control API, and MCP share these admission rules, while revision
expressions retain their supported Git syntax and path fields remain paths.
