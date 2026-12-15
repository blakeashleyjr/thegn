# THE-423 implementation handoff

## Scope delivered

Added a separate `retire-release` workflow for the outstanding break-glass
retraction case. It runs only from `main`, requires the `release-retirement`
environment approval and exact `RETRACT <tag>` confirmation, rejects drafts,
checks the API result's tag identity, deletes by release ID, and retains the
Git tag. Ordinary release automation remains unchanged.

## Evidence

- Compared the release path at base commit
  `86ead72ccd74ae50124a2a7a691bc1df3b2befed`: `.github/workflows/release.yml`
  already uses no-replacement digest planning and manifest verification;
  `packaging/release.py` already emits per-target receipts and a run-scoped
  saga artifact.
- Focused guard test `test_break_glass_retirement_is_separate_and_confirmed`
  in `packaging/tests/test_workflow_policy.py` — passed, including rejection of
  non-ASCII version characters under `en_US.UTF-8` (where Bash's range class
  admits them without the explicit ASCII locale).
- `python3 -m unittest packaging.tests.test_release` — 132 passed.
- `bash -n .github/scripts/retract-release.sh`, Python compilation,
  `git diff --check`, and `openspec validate add-break-glass-release-retirement --strict` — passed.
- `python3 -m unittest packaging.tests.test_workflow_policy` — 64 tests run;
  58 passed and 6 failed/errored in pre-existing `sandbox-image.yml` policy
  expectations. No sandbox image files were changed.

## Remaining acceptance and platform dependencies

- Configure `release-retirement` with required reviewers in GitHub; this
  repository setting cannot be enforced or verified from workflow source.
- THE-423's cross-target ledger is still a 90-day workflow artifact. It does
  not provide cross-run durable state, query remote tips for reconciliation,
  or implement deterministic roll-forward after a partial push.
- Retry crash/timeout injection across saga persistence and target updates
  remains unimplemented.
- The shared AgentMemory/Linear service was unavailable in this session, and
  `just agent-context THE-423` reports this issue outside the reviewed active
  inventory, so no external issue handoff or memory record was written.

## Reviewer follow-up (2026-12-11)

- Expanded the mocked publication rehearsals to run the exact asset verifier,
  publication-identity checker, and finalizer against shared release state.
  Fault cases leave the release draft and mutation log untouched; the valid
  control records one publish transition.
- Added stateful create/upload broker coverage for published-release redispatch,
  reordered retry uploads, and conflicting generation assets.
- Retirement rehearsal now checks the temporary step summary as well as the
  release DELETE audit call.
- Required-reviewer configuration remains unverified. A read-only query of
  `release-retirement` could not be made because `gh auth status` reports no
  authenticated GitHub host in this worktree. No owner confirmation was
  received, so the runbook qualification and reviewer-setup task remain open.
