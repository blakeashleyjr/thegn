# Tasks

- [x] Pure train state, stage order, resume point and status in
      `thegn-core::release_train`, with a stage fault-injection test.
- [x] Pinned cut inputs, recoverable named merges, release file rewrites and
      changelog notes validation.
- [x] Per-tag state persistence, CLI status projection and read-only CLI
      startup for status and dry runs.
- [x] `[release]` configuration defaults with publication disabled.
- [x] `thegn release cut`, `release train`, `release status` with temp-repo
      tests.
- [x] Help page and command docs describe the S1 candidate boundary.
- [ ] Shared `release.status` control and MCP read-only capability.
- [ ] Gate stage over the remote job runner (needs THE-2966 slices 3 and 5).
- [ ] Land, push, tag, publication-notes and retry stages.
- [ ] Build admission and watch, publish and verify (port of the publisher's
      stages) with credentials passed by env or stdin.
- [ ] Homebrew tap write through the forge API using the published formula.
