# THE-423 implementation handoff

## Scope delivered

Added a separate `retire-release` workflow for the outstanding break-glass
retraction case. It runs only from `main`, requires the `release-retirement`
environment approval and exact `RETRACT <tag>` confirmation, rejects drafts,
checks the API result's tag identity, deletes by release ID, and retains the
Git tag. Release creation and retirement remain separate from publication.

THE-423-S1 adds a compare-and-swap publication ledger under a tag-hashed
`refs/heads/release-publication-ledger/` ref. Both publication brokers persist
their manifest-bound old and candidate target tips before pushing, wait for
both intents, and persist observed outcomes. New workflow runs can read this
record directly without Actions artifact retention.

## Evidence

- Compared the release path at base commit
  `86ead72ccd74ae50124a2a7a691bc1df3b2befed`: `.github/workflows/release.yml`
  already uses no-replacement digest planning and manifest verification;
  `packaging/release.py` already emitted per-target receipts and a run-scoped
  saga artifact before this lane added the protected-ref ledger.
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
- Configure a repository ruleset for `release-publication-ledger/*` so only the
  release workflow identity can update the ref. The workflow source cannot
  enforce this repository setting.
- The cross-target saga artifact remains a 90-day summary, but recovery state
  now lives in the protected-ref ledger. Automatic remote-tip reconciliation
  and deterministic roll-forward after a partial push remain unimplemented.
- Added tests cover concurrent intent CAS, a crash before the first push,
  conflicting manifest refusal, and fresh-run readback. Crash injection after
  a successful external push but before outcome persistence remains open.
- The shared AgentMemory/Linear service was unavailable in this session, and
  `just agent-context THE-423` reports this issue outside the reviewed active
  inventory, so no external issue handoff or memory record was written.
