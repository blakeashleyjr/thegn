# Tasks

- [x] Pure train state, stage order, resume point and status in
      `thegn-core::release_train`, with a stage fault-injection test.
- [x] Network-class failure classifier and bounded backoff.
- [x] Tag pattern refusal and tag-move refusal.
- [x] Land check binding the gate to the tree hash and target tip.
- [x] Pre-push environment scrub, keepalive and force-free push arguments.
- [x] Homebrew formula check and release-notes merge (pure).
- [x] `thegn release cut`, `release train`, `release status` with temp-repo
      tests.
- [x] Help page, `RELEASING.md`, `docs/cli.md`.
- [ ] Gate stage over the remote job runner (needs THE-2966 slices 3 and 5).
- [ ] Build admission and watch, publish and verify (port of the publisher's
      stages) with credentials passed by env or stdin.
- [ ] Homebrew tap write through the forge API using the published formula.
- [ ] `[release]` config table, `release.status` control capability and MCP
      read-only tool.
