# THE-2816 handoff

## Base-branch check

- `main` and `origin/main` resolve to `2a7f8d358534213e17a7938502a36d99b483837f`.
- The branch starts at `eb18fa18d7d31975e278dbc96c32920a8f428893`; the target
  worktree-removal and dtach-launch files have no branch-only implementation
  of the requested reaper.
- The non-TTY refusal already uses `anyhow::bail!` in
  `crates/thegn-host/src/cmd/wt.rs:1788`, so it exits non-zero on the base. No
  test pins the former successful refusal code.

## Implementation

- `crates/thegn-host/src/remote_session_reaper.rs` builds a remote process-tree
  reap script scoped to the SSH worktree path. It terminates matching commands
  and their dtach/mosh-server ancestors, and removes dtach sockets only from
  the expected per-user cache locations.
- `crates/thegn-host/src/worktree_lifecycle.rs` invokes it during SSH runtime
  teardown, before physical removal. The SSH call is capped at three seconds;
  errors warn and are returned as non-fatal teardown notes.
- `crates/thegn-host/src/remote_enqueue_auth.rs` keeps local route-grant
  revocation authoritative while making deletion of the now-revoked remote
  credential file warn-only, so an unreachable host cannot veto removal.
- Tests cover the command construction and the worktree teardown seam's call
  through a fake SSH runner. OpenSpec behavior and scenarios are in this change
  directory.

## Verification

- `rustfmt --edition 2024` and `git diff --check` completed locally.
- No Cargo command was run locally, as required.
- Mac bridge `cargo check -p thegn-host`, `cargo clippy -p thegn-host
--all-targets -- -D warnings`, and focused `cargo nextest run -p thegn-host
reaper` were attempted. The default SSH config failed with “Bad owner or permissions
  on /home/blake/.ssh/config”. Retrying with a temporary config reached SSH but
  could not resolve `ws-mac-1`; no command reached Cargo on the Mac.
- AgentMemory and Linear handoff tools are not exposed in this session. `just
agent-context THE-2816` also reported the issue outside the reviewed active
  inventory and instructed a Linear lookup, which could not be performed.

## Open question

- Compilation and tests remain unverified until the Mac bridge can reach its
  host. Run the scoped check, clippy, and focused tests after SSH access is
  restored.
