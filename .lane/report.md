Verdict: partial

## Changes

- `gui/Cargo.toml`: set the GUI workspace version to the root version,
  `0.1.0-alpha.183`, and document owner decision 9.
- `gui/Cargo.lock`: updated the `thegn-gfx` and `thegn-gui` package versions to
  `0.1.0-alpha.183`. This was a mechanical edit; the lock was not regenerated
  because Cargo commands are forbidden on this lane.
- `justfile`: added `gui-lock-check` using locked Cargo metadata and invoked it
  from `lint` after clippy. Clarified the GUI section's relationship to `just ci`.
- `crates/thegn-core/tests/crate_boundaries.rs`: added the three tests listed
  below.
- `gui/README.md` and `gui/TESTING.md`: documented workspace version parity,
  lock checking, and the lock refresh command.
- `openspec/changes/add-native-client/design.md` and `tasks.md`: documented
  lock freshness/version behavior and recorded the remaining 2.4 work without
  ticking the task.
- `.lane/commit-msg.txt`: added the Conventional Commit message for this slice.

## Tests added

- `gui_workspace_version_matches_root`: proves both workspace manifests use the
  same version; this failed on the original branch because GUI was alpha.93 and
  root was alpha.183.
- `root_lock_has_no_gpu_or_windowing_crates`: keeps wgpu, winit, cosmic-text,
  and wgpu-prefixed packages out of the root lock.
- `gui_patch_mirrors_root_alacritty_patch`: pins the root and GUI patch paths,
  since root patches do not apply to the separate GUI workspace.

No build or test command was run, per the lane instructions. Cargo metadata,
the CPU goldens, cargo-deny, the negative stale-lock check, and OpenSpec strict
validation remain unverified.

The requested source ratchet command completed and printed many `ERROR` lines.
Reported findings include pre-existing ignored-result/database-open violations
and stale ratchet entries across host, GUI, and frontend files. The first
reported item says tracked files match committed ignore rules. These findings
are outside THE-3230's scope and were not changed.

## Uncertainty

- `gui/Cargo.lock`: the two package version edits should follow the manifest
  version change, but only `cargo metadata --locked` can establish that the lock
  resolves. Cargo use was prohibited.
- `crates/thegn-core/tests/crate_boundaries.rs`: the new tests use existing
  `toml::Value` parsing and indexing patterns; they were not compiled or run.
- `justfile`: the recipe uses the specified `cargo metadata --locked` command,
  but it was not executed because all Cargo commands are prohibited here.

## Not done

- Did not regenerate the GUI lockfile or run the acceptance/standing gates,
  because the lane explicitly forbids Cargo, just, Nix, and test/build commands.
- Did not add the separate shared-dependency-version-vs-root-lock test or the
  owner rows for wgpu, winit, cosmic-text, and web-sys; the issue plan marks
  those task 2.4 items open.
- Did not change `gui/Cargo.toml`'s `rust-version = "1.89"`; this is outside
  scope (root is `1.96`).
- Did not update `release_lane.py`; it is not present in this repository. The
  release operator must update `gui/Cargo.toml`'s workspace version and refresh
  `gui/Cargo.lock` with `cd gui && cargo update --workspace`; otherwise
  `gui-lock-check` and the version parity test will fail after a root version
  bump.
- The current branch already contains both GUI members and shared path crates.
  `origin/main` has none of `gui/`, `thegn-proto`, `thegn-term`, `thegn-client`,
  or `thegn-ui-core`, so this work stayed on the supplied integration branch
  rather than re-carving from main.
- AgentMemory was not updated because no AgentMemory write tool is available in
  this session. The per-worktree handoff path printed by the context command is
  read-only in this environment, so the note could not be written there; the
  details are recorded in this report.
