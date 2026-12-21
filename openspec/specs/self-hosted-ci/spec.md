## Purpose

Constrain optional self-hosted scheduling to a reviewed dispatch context while
the host isolation work remains incomplete.

## Requirements

### Requirement: Self-hosted scheduling is limited to approved main dispatches

Self-hosted CI is optional and remains disabled unless the owner explicitly
enables its runner labels after reviewing the host isolation evidence and
server-side runner-group workflow restrictions. Setup SHALL refuse runner
registration because repository workflow expressions cannot constrain other
workflows that can select a registered runner. The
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

### Requirement: Every self-hosted job has a disposable host boundary

The runner broker SHALL launch each job in a fresh systemd `DynamicUser` with
a disposable runtime directory and synthetic HOME. The job SHALL receive only
its runtime directory as writable host state, a read-only runner source tree,
and a minimal PATH. The job unit SHALL hide host homes, sibling runner state,
and Thegn control paths, and SHALL terminate its full cgroup on stop or timeout.
Setup SHALL fail closed when `systemd-analyze verify` rejects a required unit
property, including warnings, and SHALL launch a credential-free probe before
registration. Optional mask targets SHALL be handled when absent. The host Nix
daemon socket SHALL be inaccessible to jobs. The host Nix store may be shared
only as read-only state inside jobs after daemon access is removed.

#### Scenario: Job completion discards its writable state

- **WHEN** a self-hosted job exits, is cancelled, reaches its runtime limit, or
  its runner loop restarts
- **THEN** systemd SHALL stop the job's cgroup and discard its runtime directory
- **AND** a following job SHALL receive a fresh HOME and workspace

This repository-side boundary does not prove the host kernel enforces every
restriction. Operators SHALL keep self-hosted readiness disabled until a
same-slot host canary proves host-secret denial, cross-job cleanup, and
descendant termination. Protected jobs SHALL remain secretless until a
task-bound credential broker exists; caches SHALL remain disabled unless their
inputs are authenticated and artifacts are independently validated.

Registration SHALL remain disabled until the broker uses a dedicated
non-admin identity, each workspace has a separately bounded disposable storage
allocation, and the host canary has trusted positive controls plus host-side
receipts for cancellation, timeout, failure, and restart. Those platform
requirements are pending; source-level tests do not substitute for host proof.

This scheduling policy does not establish that repository code is safe or that
the host runtime, caches, or credentials are isolated. Those remain separate
THE-414 acceptance gates and require runtime evidence before readiness is
enabled.
