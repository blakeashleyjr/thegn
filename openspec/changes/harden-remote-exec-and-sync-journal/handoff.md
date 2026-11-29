# THE-155 handoff

Base checked: `main` at `dc545de69974c70c0d8ccffda6e8117b8fb217e3`. The issue
worktree started at `d280a84b51754f844118a86358cf6ffc803ad8ac`.

## Implemented in this slice

- Provider components reject Windows separators, invalid characters, trailing
  dots/spaces, and reserved device names.
- Sibling listings reject names that collide after Unicode NFC normalization
  and lowercase normalization, in both generic download and close-time
  reconciliation.
- A provider listing/read size mismatch now fails the operation instead of
  skipping the file and returning success.
- Added provider tests for traversal/platform-invalid names, duplicate and
  cross-platform aliases, mismatch failure, plus a Windows-gated component
  test. Existing rooted publication continues to use `RootedDir` no-follow
  handles and atomic per-file replacement on Unix.

## Verification

- `rustfmt --edition 2024 --check crates/thegn-svc/src/provider.rs`: passed.
- `git diff --check`: passed.
- `nix develop -c cargo check -p thegn-svc`: blocked because Nix could not
  create its fetcher lock in the read-only cache.
- `just quick thegn-svc`: blocked because `just` could not create a temporary
  directory under read-only `/run/user/1000`.
- Offline Cargo check/test attempts began cold compilation, but their exec
  sessions were closed before completion; no passing test result is claimed.

## Remaining

The current journal is not authenticated and does not bind immutable provider,
account, host, or sandbox-instance authority. Upload enumeration still drops
walk errors and reopens source paths. Close-time writes are atomic per file but
not a generation-wide transaction; partial publication recovery, a private
staging generation, deletion/mode/symlink policy, and race-resistant Windows
rooted operations remain outstanding. The broader close lifecycle also needs
durable identity, restart recovery, and concurrent close/provider teardown
coordination.
