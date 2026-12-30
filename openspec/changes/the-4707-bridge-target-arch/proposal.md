# THE-4707 pick the resident bridge by target CPU

## Why

The host pushed the one `thegn-musl` it had, an x86_64 build, into every
provider machine. An ARM machine received a binary it cannot execute.

## What changes

- Before an install the host runs `uname -m` in the live sandbox and picks a
  bridge whose ELF header matches. Simultaneous installs share one probe. The
  answer is not kept, because a sandbox can be replaced under the same name.
- `thegn-musl-amd64` and `thegn-musl-arm64` beside `thegn` are recognised.
- With no matching bridge, nothing is pushed and a warning names the CPU and
  the file to add. Git uses the per-operation path.
- The host Nix cache is configured in a sandbox only when a bridge can run
  there to carry its tunnel.

## Impact

- Affected specs: `sandbox`.
- No arm64 bridge is built or shipped by this change.
