# Tasks

- [x] Hold workflow execution until a trusted launcher supplies independent
      source, OCI image, credential, and disposable-state admission.
- [x] Select `.github/workflows/ci.yml` and `pull_request` in local act recipes.
- [ ] Add and run entry-point regressions for missing, blank, and populated
      `.secrets`, `.env`, and a stubbed `gh` credential, plus source edits and
      refusals before act starts (`runner-entrypoint-refuses-secret-env-gh-and-source-state`).
- [ ] Add a positive execution control for an independently approved revision,
      selected job, and test credential. No trusted launcher or admission record
      exists in this checkout, so enabling such a control would contradict the
      required fail-closed behavior.
- [ ] Integrate THE-413's shared OCI image admission/update record. Its current
      bootstrap artifact verifier does not provide local-act image admission.
- [ ] Implement run-scoped workspace, cache, tool-cache, and engine isolation,
      including cleanup/quarantine after failure, interruption, and credentialed
      execution; add cross-revision poisoning coverage.
- [ ] Verify selected job credential need and actual credential permission
      class before exposing a token.
