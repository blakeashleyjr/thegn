# THE-2785B handoff

## Finding

Fallback-directory reclamation ran blocking `UnixStream::connect` while the
daemon held the per-state allocation lock. Unix socket connects can wait when a
listener backlog is full, leaving first-launch startup blocked in production.
The probe now uses a nonblocking connect with a 50 ms deadline. Timeout and
uncertain errors preserve the candidate as live; only `NotFound` and
`ConnectionRefused` permit stale treatment. The raw probe descriptor is
close-on-exec so concurrent child launches cannot inherit it.

## Evidence and checks

- Source: `crates/thegn-host/src/daemon/mod.rs`,
  `tmp_fallback_socket_live` and `connect_unix_socket_with_timeout`.
- Coverage: `fallback_socket_probe_detects_live_and_refused_endpoints` and
  `fallback_socket_probe_timeout_preserves_candidate_as_live`.
- OpenSpec: `openspec/specs/control-plane/spec.md`, “Private daemon fallback
  reclamation probes are bounded.”
- `cargo fmt --all --check` passed.
- `just quick thegn-host` could not enter the Nix shell: its fetcher lock is on
  a read-only filesystem. The first focused Cargo run failed because the
  pinned `sccache` server returned `Operation not permitted`; retrying without
  sccache waited on an existing target build lock and did not complete.
- Focused compile/test remains unverified in this environment.

## Remaining question

The reported native macOS race was not reproducible in this Linux worktree.
The blocking socket probe is a concrete unbounded wait in the launch path and
is removed, but macOS process-race verification remains necessary.
