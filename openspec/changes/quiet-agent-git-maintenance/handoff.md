# THE-2667 implementation handoff

## Scope delivered

Managed agent processes now disable Git's optional automatic garbage
collection and maintenance. Shared `packed-refs` remains read-only, and normal
lane commits remain enabled. The branch already contains daemon restart hint
commit `1b65082646` for unknown configured agents.

## Remaining

- The `~/.docker/docker.sock` symlink warning is not addressed. `~/.docker` can
  contain registry credentials and is intentionally not a writable carve-out;
  making it writable or changing passthrough would violate the stated security
  constraints. A narrow guest-only socket-path solution needs separate design.
- The issue tracker handoff could not be updated: `just agent-context THE-2667`
  reports the issue outside the reviewed active inventory, and the daemon-backed
  issue lookup failed because the daemon is not reachable.

## Validation

- `rustfmt --edition 2024 --check crates/thegn-host/src/agent_run.rs` — passed.
- `git diff --check` — passed.
- `nix develop -c just quick thegn-host` could not start because the Nix fetcher
  lock under the read-only home cache could not be opened.
- Focused `cargo nextest run -p thegn-host managed_agent_git_disables_automatic_maintenance`
  could not complete in this environment. With `RUSTC_WRAPPER` cleared, the cold
  build reached `whisper-rs-sys` but its C compiler wrapper failed with
  `Operation not permitted`; bindgen also could not find `stdio.h` outside the
  Nix development shell.
