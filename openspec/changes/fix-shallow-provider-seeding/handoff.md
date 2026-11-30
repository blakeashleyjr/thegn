# THE-2801 handoff

## Review findings

- `seed_from_bundle_with` now uses a Git pack plus the source shallow boundary
  for shallow checkouts; the source tree is only read.
- Provisioning now rolls back a newly created sandbox when a required step fails.
  Review also found four successful early return paths that would have dropped
  that rollback guard and destroyed the sandbox. Those paths now commit it,
  matching the successful terminal paths.

## Evidence and checks

- Depth-one seed coverage: `shallow_clone_seeds_with_its_missing_parent_boundary`
  in `crates/thegn-host/src/provider_git.rs`.
- Failure cleanup coverage: `failed_seed_destroys_the_sandbox_created_for_provisioning`
  in `crates/thegn-host/src/agent_provision_tests.rs`.
- A direct Git pack/import reproduction passed: a depth-one clone produced a
  pack that imported with its shallow boundary, checked out at the same tip,
  and retained a one-commit shallow history.
- `just agent-context THE-2801` could not find the issue in its active inventory;
  connected issue lookup was unavailable because the thegn daemon was not
  reachable.
- `nix develop -c just quick thegn-host` could not enter the dev shell because
  Nix could not create its fetcher lock under the read-only cache filesystem.
- `cargo fmt --all --check`, `git diff --check`, `python3
  scripts/delivery_state.py validate`, and
  `openspec validate fix-shallow-provider-seeding --type change` passed.
- Focused `cargo nextest` could not complete outside Nix: the default feature
  build hit the unavailable `sccache`/C headers; the no-default-feature retry
  compiled dependencies but the command runtime ended before a test result.
- `openspec validate --all --strict` passed this change but reports 13 failures
  in unrelated existing changes/specs.
- AgentMemory at `localhost:3111` was not running, so no external memory write
  was possible. This handoff records the source paths, findings, and checks.

## Remaining question

None identified in the implementation review.
