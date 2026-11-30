# THE-609 handoff

Source reviewed against base `b88bde2bb8ff32347d4804dadbb53836438cd7d1`
(`origin/main`); the implementation source is at
`6510297c42cfd7c31a4796c246e03b1fe36fb92f` (parent
`4c6d867335f84aff9dcffe8b56fcc26a2fb10a07`).
The base already contains the read-only provenance report
(`test/cargo-provenance.sh`) and hermetic report tests
(`test/cargo_provenance_test.py`), but `build_cache::build_env_vars` still
injects one exact `CARGO_TARGET_DIR` for every checkout when
`[disk].shared_target_dir` is configured.

## Change

`crates/thegn-host/src/build_cache.rs` now appends a stable SHA-256-derived
worktree key to the configured target root. Repeat builds in the same checkout
keep their artifacts; checkouts use separate Cargo output directories. The
shared sccache configuration remains unchanged. Config comments, doctor text,
and merge-queue help now describe the new behavior. The OpenSpec delta records
the contract.

`test/cargo_worktree_provenance.py` creates two private Git worktrees with
distinct Rust module/API canaries and runs named tests A→B→A against both a raw
shared target and the worktree-partitioned target layout. It checks that each
test executes exactly once, hashes the executable test binary, and verifies
that the crate dep-info names the active checkout. `just cargo-worktree-provenance`
exposes the probe; it must run through the Mac bridge.

## Verification and limits

- Base comparison: `origin/main` is the parent-side merge base; provenance
  diagnostics were already present, but the shared-target path was not isolated.
- `git diff --check`: passed.
- Python AST parse for `test/cargo_worktree_provenance.py`: passed.
- The Mac bridge did not reach the build host. Its first attempt stopped because
  OpenSSH rejected `/home/blake/.ssh/config` mode `777`. A private mode-`600`
  copy fixed that check, but the sandbox then denied the configured control
  socket and host resolution. No Cargo command started and no target/fingerprint
  files were changed.
- The bridge rejected all three requested commands before dispatch: the
  A→B→A probe, the targeted `cargo nextest run`, and `cargo clippy`. Each stopped
  while shipping the base commit with exit status 3 at the same control-socket /
  host-resolution boundary.
- Review found the first probe version hashed the newest matching executable,
  which did not prove that Cargo ran that binary or that its dep-info belonged
  to that executable. It now extracts Cargo's reported test executable and
  checks that executable's sibling dep-info for the active checkout source.
- Therefore the A→B→A Cargo result, the failure's underlying Cargo fingerprint
  cause, the targeted host test, and host clippy remain unverified. Do not report
  the exact-source THE-592 rerun as passing based on this work.

Next required commands from this worktree, through the Mac build bridge:

```sh
bash /home/blake/.local/share/thegn-devbox/lanes/macrun.sh -- python3 -B test/cargo_worktree_provenance.py
bash /home/blake/.local/share/thegn-devbox/lanes/macrun.sh -- cargo nextest run -p thegn-host shared_target_isolated_between_worktrees_but_shared_for_same_checkout
bash /home/blake/.local/share/thegn-devbox/lanes/macrun.sh -- cargo clippy -p thegn-host --all-targets -- -D warnings
```
