# THE-4707 pick the resident bridge by target CPU

## Why

The host pushed the one `thegn-musl` it had, an x86_64 build, into every
provider machine. An ARM machine received a binary it cannot execute.

## What changes

- Before an install the host runs `uname -m` in the sandbox, once per sandbox
  and process, and picks a bridge whose ELF header matches.
- `thegn-musl-amd64` and `thegn-musl-arm64` beside `thegn` are recognised.
- With no matching bridge, nothing is pushed and a warning names the CPU and
  the file to add. Git uses the per-operation path.

## Impact

- Affected specs: `sandbox`.
- No arm64 bridge is built or shipped by this change.
