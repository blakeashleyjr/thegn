# THE-305C handoff

## Scope and decision

- Audited the current branch at `7e91e4a26d86ceeaa740ecf711a37a37e4b460d6`.
- Found that OCI writable-bind admission recorded a final symlink's own inode,
  although OCI runtimes follow that symlink when opening the bind source.
- Changed local OCI admission to refuse writable sources whose final path
  component is a symlink. Read-only/cache mounts and sandbox defaults are
  unchanged.
- This is a partial launch-relevant slice. It does not bind the backend to the
  admitted inode for ordinary paths. Parent-component swaps and rename/restore
  races remain open for OCI, bwrap and systemd. macOS local OCI also remains
  path-based across the VM boundary.

## Evidence

- Admission and regression test: `crates/thegn-core/src/sandbox_mountcheck.rs`
  and `crates/thegn-core/src/sandbox_mountcheck_tests.rs`, test
  `local_writable_symlink_mount_is_refused_before_backend_creation`.
- User-facing limits: `docs/help/known-limitations.md` and
  `docs/help/sandbox-security-model.md`.
- OpenSpec decision and remaining work: `design.md` and `tasks.md` in this
  directory.
- The tracker daemon was unreachable, so the full Linear issue text could not
  be fetched. `just agent-context THE-305C` also rejected that identifier as
  not being a Linear issue ID.

## Verification

- `rustfmt --edition 2024` on both changed Rust files: passed.
- `git diff --check`: passed.
- Mac bridge `cargo check -p thegn-core`,
  `cargo clippy -p thegn-core --all-targets -- -D warnings`, and the targeted
  `cargo nextest` filter were attempted. All three failed before shipping the
  worktree because SSH reported `Bad owner or permissions on
/home/blake/.ssh/config` and could not read the repository. No local cargo,
  just or nix build was run.
- AgentMemory was unavailable (`agentmemory status`: no response at
  `http://localhost:3111`), so no memory entry was written.

## Open work

- Consume stable directory/file handles in native Linux backends or refuse
  launch when they cannot; add race tests synchronized with backend source
  opening.
- Add engine-side consumed-source attestation or a fail-closed policy for OCI,
  including macOS VM-backed mounts.
- Verify bounded cleanup when post-create attestation fails, and represent
  race-safe support separately in capability/status output.
- Retry the required Mac checks after SSH config permissions and the build
  bridge are available.
