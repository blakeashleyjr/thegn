# Bound the daemon's idle resource footprint

THE-3052 owns the daemon idle thread bound and PTY session resource recovery
requirement in `perf-suite`.

## What changes

- Document the daemon runtime and Linux idle process resource inventory.
- Verify natural exit and explicit kill release per-session threads and fds.
- Keep process termination and reader cleanup progressing under blocking-pool
  saturation.
