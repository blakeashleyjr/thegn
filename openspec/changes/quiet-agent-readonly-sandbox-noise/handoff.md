# THE-2667 implementation handoff

## Scope delivered

Managed agent processes now disable Git's optional automatic garbage
collection and maintenance. Shared `packed-refs` remains read-only, and normal
lane commits remain enabled. The development shell treats failure to create
its optional Docker socket link or parent directory as a quiet no-op;
`DOCKER_HOST` remains configured. The branch already contains daemon restart
hint commit `1b65082646` for unknown configured agents.

## Sources

- `crates/thegn-host/src/agent_run.rs`
- `nix/dev-docker-shim.sh`
- `nix/dev-docker-shim-test.sh`

## Remaining

- The issue tracker handoff could not be updated: `just agent-context THE-2667`
  reports the issue outside the reviewed active inventory, and the daemon-backed
  issue lookup failed because the daemon is not reachable. AgentMemory is also
  unavailable in this session (`agentmemory status`: no response on localhost:3111).

## Validation

- `rustfmt --edition 2024 --check crates/thegn-host/src/agent_run.rs` — passed.
- `git diff --check` — passed.
- `shellcheck nix/dev-docker-shim.sh nix/dev-docker-shim-test.sh` — passed.
- `nix/dev-docker-shim-test.sh nix/dev-docker-shim.sh` — passed.
- `nix develop -c just quick thegn-host` could not start because the Nix fetcher
  lock under the read-only home cache could not be opened.
- Focused `cargo nextest run -p thegn-host managed_agent_git_disables_automatic_maintenance`
  could not complete in this environment. A cold build reached `whisper-rs-sys`,
  where bindgen could not find `stdio.h` and the C compiler wrapper failed with
  `Operation not permitted` outside the Nix development shell.
