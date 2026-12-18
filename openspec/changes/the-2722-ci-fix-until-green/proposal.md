# CI fix-until-green on selected remote runners

Linear: THE-2722

## Why

Thegn already surfaces failed CI logs and can hand a failure to the PR queue's
agent. It can also run a small set of typed build and test recipes on selected
Sprites and Vercel runners. Those paths do not yet connect: an agent cannot
reproduce the failed CI job through `thegn job run`, iterate against the same
job, or have the merge queue require an agent review.

## What changes

- Add a bounded CI repair session joining a failed run, its redacted log, an
  admitted agent task, and repeated selected-runner job attempts for PR and
  standalone worktree failures.
- Draft an explicit, reviewable job profile from supported CI workflow fields;
  run only the approved typed profile through `thegn job run` and existing
  selected-runner admission, snapshot, receipt, cancellation, and cost paths.
- Bound each repair session and the aggregate repository/head across all runs,
  jobs, profiles and ownership paths by durable attempt and compute spend caps.
  Reserve budget before each remote attempt and retain provider commitments
  until authoritative settlement. Only an explicit audited trusted operation
  may add a bounded budget tranche to an exhausted head.
- Show reproduction and repair progress in the right-panel CI view, including
  the job profile, attempt count, cost, and why a session is held or complete.
- Add an optional agent-review policy that can be required by the merge queue
  or published as a configured forge check when the provider supports it.

## Impact

- Specs: `ci-fix-loop`, building on `ci-inspection`, selected job runners,
  agent-task policy, and merge-queue gates.
- Implementation is split into workflow profile admission, durable repair
  orchestration and accounting, CI panel projection, and review-gate adapters.
- Existing CI log redaction and PR-queue attempt ownership remain authoritative.

## Non-goals

- Executing arbitrary GitHub Actions or GitLab workflow YAML, third-party
  actions, or unreviewed shell steps as a workflow engine.
- Running the runner on the host, silently falling back to local execution, or
  forwarding forge, model, or runner credentials into the job sandbox.
- Automatically pushing commits, opening PRs, merging, or re-running the
  provider's original workflow as proof that the remote reproduction passed.
- Treating an agent's self-reported review as an authoritative check result.
