# Add generation-bound private forwards for SSH worktrees

Add the host-side lifecycle seam that forwards one selected service through an SSH placement to a client loopback listener. Keep browser open and copy integration for a later THE-2437 lane.

## Scope

- Bind private forwards to exact worktree and placement generations.
- Keep preview-owned cleanup separate from user-owned leases and legacy OCI forwarding.
- Expire leases through the shared host event-loop deadline and close accepted streams.
- Return typed unsupported status when a placement lacks a forwarding adapter.
- Keep private listeners loopback-only and avoid filesystem I/O while building transport argv.

## Out of scope

- Selecting preview services and wiring browser open or copy behavior.
- Adapters for placements other than SSH.
- Arbitrary URL proxying or public sharing.
