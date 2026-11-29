- [x] Deny plugin `merge.add` before generic control dispatch.
- [x] Audit denied plugin calls with explicit worktree and resident session.
- [x] Cover multiple explicit targets, ambient focus changes, missing targets,
      stale targets, and denied scopes.
- [ ] Add daemon-bound canonical worktree/branch entitlement and re-enable the
      capability only after final mutation authorization is covered.
- [ ] Add daemon integration tests for two worktrees, deleted/stale targets,
      denied capability, and concurrent focus changes.
- [ ] Persist plugin id, session, canonical worktree, branch, and result in the
      merge event after the daemon authorization contract is implemented.
