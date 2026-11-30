# Reject control characters in config paths and SSH destinations

`worktrees_dir`, each `repo_roots` entry, and `[host.<name>.ssh].host` are
accepted by strict config validation and some TUI writers even when they
contain control characters or shell text. Reject these values at validation
and write boundaries, and require SSH destinations to use `[user@]host`
syntax. Doctor should surface the same key-specific diagnostics through its
existing config health report.

This change does not alter sandbox defaults or policy.
