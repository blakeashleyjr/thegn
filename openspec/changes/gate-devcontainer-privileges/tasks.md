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
- [ ] Capture sanitized, versioned `@devcontainers/cli` 0.70.0 transcripts for
      `read-configuration --include-merged-configuration` and `up`, then check
      parser and result handling against them.
- [x] Pin the supported CLI version to 0.70.0 and reject other or empty
      `--version` output before provider startup.
- [x] Run bounded merged-configuration preflight on the approved snapshot and
      selected local endpoint; refuse invalid, incomplete, oversized, failed,
      or disallowed privilege results before `up`.
- [x] Admit eligible image and feature configs to startup preflight while
      retaining the repo trust, sandbox, mount, and endpoint checks.
- [ ] Pin reported image and feature digests in the snapshot passed to `up`
      wherever the pinned CLI exposes a digest reference.
- [x] Host wiring: bounded `up` stdout capture, invocation-label attribution,
      full exact-ID inspection, entry bound to the inspected ID, cleanup with
      `rm -f` after mismatch or failed `up`, and native fallback after confirmed
      cleanup; document under "CLI provider checks".
- [x] Retain startup custody and refuse native fallback when the created ID
      cannot be resolved or container cleanup cannot be confirmed.
  - [x] Resolve and carry one supported local OCI executable/context through
        startup inputs and provider commands; refuse ambiguous/unavailable
        endpoints to native OCI.

## Validation

- [ ] Run focused `thegn-core` tests and `openspec validate --all --strict`.
