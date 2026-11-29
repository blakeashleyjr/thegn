# THE-155 handoff

Base checked: `main` at `dc545de69974c70c0d8ccffda6e8117b8fb217e3`. The issue
worktree started at `d280a84b51754f844118a86358cf6ffc803ad8ac`.

## Implemented in this slice

- Provider components reject Windows separators, invalid characters, trailing
  dots/spaces, and reserved device names.
- Sibling listings reject names that collide after Unicode compatibility and
  case normalization, in both generic download and close-time reconciliation.
- Windows device aliases with superscript digits (`COM¹`/`LPT¹` through
  `COM³`/`LPT³`) are rejected as well as ASCII numbered device names.
- Collision keys use compatibility normalization and account for Unicode
  case-fold expansions such as Greek final sigma and sharp s.
- A provider listing/read size mismatch now fails the operation instead of
  skipping the file and returning success.
- Added provider tests for traversal/platform-invalid names, duplicate and
  cross-platform aliases, mismatch failure, plus a Windows-gated component
  test. Existing rooted publication continues to use `RootedDir` no-follow
  handles and atomic per-file replacement on Unix.

## Verification

- `cargo fmt --all` and `git diff --check`: passed.
- `RUSTC_WRAPPER= cargo nextest run -p thegn-svc sync_reconcile`: passed
  (18 tests).
- `RUSTC_WRAPPER= cargo nextest run -p thegn-svc
  download_dir_rejects_hostile_components_and_exact_duplicates
  download_dir_rejects_case_aliases_even_when_host_filesystem_is_case_sensitive`:
  passed (2 tests).
- Host close tests could not be completed: the default-feature build failed in
  `whisper-rs-sys` because its C build could not access `stdio.h` and `sccache`
  could not start. Retrying with `--no-default-features` stalled without an
  active Cargo process and was interrupted.
- `just quick thegn-svc` could not create a temporary directory under
  read-only `/run/user/1000`.
- `cargo fmt --all -- --check`: passed after formatting review edits.
- Nix development-shell setup remains blocked by the read-only fetcher cache.

## Remaining

The current journal is not authenticated and does not bind immutable provider,
account, host, or sandbox-instance authority. Upload enumeration still drops
walk errors and reopens source paths. Close-time writes are atomic per file but
not a generation-wide transaction; partial publication recovery, a private
staging generation, deletion/mode/symlink policy, and race-resistant Windows
rooted operations remain outstanding. The broader close lifecycle also needs
durable identity, restart recovery, and concurrent close/provider teardown
coordination.
