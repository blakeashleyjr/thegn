## Purpose

Constrain optional self-hosted scheduling to a reviewed dispatch context while
the host isolation work remains incomplete.

## Requirements

### Requirement: Self-hosted scheduling is limited to approved main dispatches

Self-hosted CI is optional and remains disabled unless the owner explicitly
enables its runner labels after reviewing the host isolation evidence. The
workflow SHALL select a self-hosted runner only for the canonical CI workflow
on the repository's `main` ref, when the workflow SHA matches the run SHA, the
isolation readiness variable is explicitly enabled, and the configured
approved actor matches both the original dispatch actor and the actor who
started the current run or rerun. Every other context SHALL use GitHub-hosted
`ubuntu-latest`.

#### Scenario: Unapproved workflow context stays on hosted runners

- **WHEN** a pull request, `pull_request_target`, reusable workflow, fork,
  schedule, non-main dispatch, SHA mismatch, unapproved actor, or rerun by a
  different actor reaches runner selection
- **THEN** the job SHALL select GitHub-hosted `ubuntu-latest`
- **AND** it SHALL NOT be assigned to a persistent self-hosted runner

### Requirement: Admitted jobs require protected environment review

Every job admitted to self-hosted runners SHALL use the protected
`self-hosted-ci` environment. Operators SHALL configure required trusted
reviewers and a deployment branch rule limited to `main`. CI jobs SHALL NOT
receive the optional `NIX_GITHUB_TOKEN` secret; workflow token permissions
SHALL remain read-only.

#### Scenario: Approved dispatch requires protected environment review

- **WHEN** the canonical workflow is dispatched from `main` with matching
  workflow and run SHAs, readiness enabled, runner labels configured, and both
  actor identities matching the approved actor
- **THEN** the job MAY select the configured self-hosted runner labels
- **AND** it SHALL enter the `self-hosted-ci` protected environment before
  executing repository code
- **AND** CI workflow code SHALL NOT receive the optional Nix token

This scheduling policy does not establish that repository code is safe or that
the host runtime, caches, or credentials are isolated. Those remain separate
THE-414 acceptance gates and require runtime evidence before readiness is
enabled.
