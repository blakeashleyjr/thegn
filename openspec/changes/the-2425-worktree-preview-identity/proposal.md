# Worktree-bound browser file previews

Linear: THE-2425

Specify browser previews for files and discovered development services before
their implementation work splits across the UI, host and remote bridge. A file
preview is bound to one selected worktree and one immutable file revision; a
browser page never inherits the paired control bearer or ambient browser
credentials. Existing top-level app opening remains a separate flow.

## Scope

- Define Files and palette entry points, worktree/file/revision identity, and
  opening, live, temporarily unavailable, expired and closed states.
- Define the selected service target from current preview discovery and the
  effect of changing worktrees while a file or app preview is open.
- Derive a short-lived file grant from an authenticated paired bearer with
  `read` scope, then constrain it to one file revision and its relative assets.
- Select a trusted viewer origin, opaque sandboxed document origin, bootstrap,
  asset, update and cleanup mechanisms that work on loopback and paired HTTPS.
- Set size, decode, range, watcher, connection and expiry limits, plus local,
  remote and browser capability requirements and capability-off behavior.
- Provide security examples and qualification fixtures for local, paired,
  capability-limited and unsupported placements.

## Out of scope

- Implementing browser rendering, file reads, remote provider transports,
  watchers, new control API capabilities or user-facing help.
- Proxying, embedding or rewriting development app traffic. The existing
  service preview continues to open its discovered URL in a top-level tab.
- Browser automation, installed-browser profile access, cookie import, remote
  provider qualification, and support for providers without the required
  bounded read capability.

## Impact

- Specs: `browser-preview`, `file-explorer`, and `control-plane`.
- Delivery: active OpenSpec change owned by THE-2425.
- Follow-up: implementation and provider/browser qualification remain open.
