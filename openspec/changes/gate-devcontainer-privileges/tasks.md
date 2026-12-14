# Tasks

## WS07-P0-05

- [x] Add privilege request and origin types.
- [x] Share engine socket paths with the Compose guard without changing its
      protected path order or classes.
- [x] Refuse engine socket and thegn control/state directory bind mounts,
      excluding them from generic mount approval.
- [x] Document the refusal and add regression coverage.

## WS07-P0-04

- [x] Pure parsers `requests_from_merged`, `requests_from_inspect` and
      `compare` in `thegn-core`, failing closed on unparseable input.
- [x] Inspect parsing identifies host PID, IPC, network, user, and UTS
      namespace modes, device requests, and device cgroup rules as explicit
      privilege requests; keep this contract scoped to the parser until host
      provider wiring is implemented.
- [ ] Capture pinned `@devcontainers/cli` transcripts and check the parsers
      against them.
- [ ] Host wiring: merged pre-check before `up`, `--docker-path`, digest
      pinning, bounded `up` stdout capture, post-`up` inspect, `rm -f` on
      mismatch, native OCI fallback; document under "CLI provider checks".
  - [x] Resolve and carry one supported local OCI executable/context through
        startup inputs and provider commands; refuse ambiguous/unavailable
        endpoints to native OCI.

## Validation

- [ ] Run focused `thegn-core` tests and `openspec validate --all --strict`.
