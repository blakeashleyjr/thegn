# Fix thegn-svc git hunt follow-ups (THE-3430)

## Why

HUNT-svc-16 found four defects in the service-side git layer: a local-branch
merge that resolved to a same-named tag, a filter-process timeout that killed
only the shell wrapping a filter driver, an over-long filter pathname that
killed the filter instead of being refused, and a cherry-pick doc comment that
promised a refusal git does not perform.

## What Changes

- The branch menu qualifies selected local branches as `refs/heads/<branch>`
  before `BranchOps::merge`; that method otherwise preserves revision operands
  such as remote-tracking refs and commit ids. `create_branch` keeps accepting
  revision bases, while `create_branch_from_local_branch` qualifies a known
  local-branch base.
- On Unix, owned filter-process children run in their own process group;
  timeout and shutdown kills signal the whole group while the leader is still
  unreaped.
- A filter request whose `pathname=` line would exceed one pkt-line is refused
  as `InvalidPath` before anything is written.
- `CherryOps::cherry_pick` documents that, with a mainline, git applies a mixed
  merge/non-merge selection.

## Impact

Merging from the branch menu now always merges the selected local branch. On
Unix, a stalled shell-wrapped filter no longer leaks a process and an I/O
thread per timeout.
