# THE-2774 gate repair

## Clippy

- No Clippy errors were reported by the central gate.

## Failing test

- `thegn-host::bin/thegn agent::tests::compose_policy_miss_halts_before_auto_chain_host_entry`
  - Cause: the lane's fixture change replaced its prewarmed shell shim with a symlink to the system `true` executable. On the gate host, that symlink did not satisfy the Docker liveness probe, so backend selection fell through to the `none` host candidate. The default shared-kernel isolation floor then halted before the test reached the intended Compose policy refusal.
  - Fix: restore a Docker shim that exits successfully and prewarm it before it is used by the bounded liveness probe. This keeps the test on the intended path and retains the original mitigation for slow first execution of a fresh script.

## Verification and open questions

- Did not run Cargo, `just`, Nix, Rust compiler, build, or test commands, as requested.
- `git diff --check` passed.
- The repaired test was not executed locally, so gate-host confirmation remains pending.
