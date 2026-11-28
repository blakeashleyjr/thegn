# Harden Nix copy proxy lifecycle

Linear: THE-427

## Why

The host-side Nix P2P copy writes a fixed proxy wrapper beside a managed SSH key
using ordinary file I/O. A planted symlink can redirect that write, and
concurrent or retried copies can replace each other's proxy command.

## What changes

- Give each Nix P2P copy attempt a unique private temporary directory for its
  proxy wrapper.
- Create the wrapper exclusively as an owner-only file and remove it with its
  attempt-scoped directory when the copy ends.
