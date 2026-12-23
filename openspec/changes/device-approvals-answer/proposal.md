# Let paired devices list and answer approvals

Linear: THE-3194

## Why

The app can receive approval pushes, but answering without the inbox requires
the owner to use a terminal or the signed push path. A paired device needs a
worktree-scoped way to list and answer a pending request.

## What changes

- `pair phone --approvals` enables `approvals.list` and `approvals.answer`.
- Device list replies hide approval history and include only pending requests
  whose worktree is resolved from the stored approval notification row.
- Answering checks the selected request's stored worktree and records the verified
  pairing id as its approver.
- `approvals.redeem` remains an inbox-only answer path for remote tokens.
- The mobile app requires biometric confirmation before it sends an answer.

## Non-goals

- Binding request worktrees to dispatch rows.
- Applying device worktree filtering to other approval or session operations.
- Enforcing app biometrics in the daemon.
