# THE-2788 review handoff

## Review result

The base branch already resolves Vercel exec through the ledger owner's
worktree environment (`crates/thegn-host/src/vercel_bridge.rs`). This branch
adds coverage for two Vercel projects sharing a token and resolves the
Sprites same-account ambiguity using the ledger owner's selected environment.

Review found that the new Sprites test called `pick_sprites_env_named` without
importing it into the test module. Added that import to fix the unresolved
name in the test target.

## Verification

- `cargo fmt --all -- --check` — passed.
- `git diff --check` — passed.
- `nix develop -c just quick thegn-host` — blocked: Nix could not write its
  fetcher lock in the read-only cache.
- Default-feature `cargo nextest` build — blocked by the voice dependency's
  missing system C headers in this sandbox.
- Focused no-default-features `cargo nextest` rerun after the import fix was
  interrupted while the cold host test binary compiled. The initial compile
  exposed the missing import.

## Remaining checks

Run `just quick thegn-host` and the focused Sprites and Vercel nextest tests in
`nix develop` to complete the project gate.
