# THE-2789 handoff

## Finding

`Config::clamp_to_channel(Stable)` removed `[host.*]` before host-pinned SSH
envs resolved their `host` alias. Those envs stayed selected but resolved with
an empty SSH target. The original change also skipped remote branch reads for
forced removal, but its test only exercised the selection helpers.

## Change

- The stable clamp copies SSH connection settings from an SSH-reach host into
  each SSH env that names it, then clears the alias before dropping the managed
  host pool. The resolver therefore uses the env's ordinary stable SSH path.
- Forced `wt rm` skips remote observations and may identify a matching remote
  row by its recorded branch when the caller supplies its branch name.
- Added caller-level regressions for `env up` selection resolution and `agent
  run` env pinning/resolution, alongside the existing core clamp and forced
  removal helper tests.

## Verification

- Base `main` at `f6728200f2590cba98feee5c3c72ab0c8dedf121` does not contain the
  stable SSH host copy or forced remote removal fallback.
- `cargo fmt --all -- --check`, `git diff --check`, and `just delivery-check`
  pass. The delivery check validates schemas, ownership, docs and ratchets.
- `RUSTC_WRAPPER= cargo test -p thegn-core
  stable_clamp_keeps_a_host_pinned_ssh_env_target` passed.
- `RUSTC_WRAPPER= cargo test -p thegn-host host_pinned_ssh_target` could not
  reach test execution: `whisper-rs-sys` failed in its native build because
  Clang could not find `stdio.h`, and the C build's `sccache` invocation was
  denied (`Operation not permitted`).
- A retry with `--no-default-features` advanced through host dependency
  compilation but did not return a test result before the exec runtime reset;
  a subsequent retry remained blocked on Cargo's build-directory lock.
- `nix develop --command just quick thegn-core` could not open a Nix fetcher
  lock because the cache directory is read-only. The issue context command and
  Linear issue lookup could not reach the local thegn daemon. CodeGraph lookup
  also failed because the existing index has a duplicate `schema_versions`
  version.

## Open work

Run the host tests and `just quick thegn-host`, then confirm the issue's
current Linear status in an environment with a reachable daemon and writable
Nix cache. AgentMemory is not exposed in this session, so no shared memory
entry was recorded.
