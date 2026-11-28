# Disable plugin merge.add until daemon authorization is target-bound

Plugin `host.call` dispatch uses the local control client, which authenticates
to the daemon with local-admin authority. A plugin's `git` scope check at the
UI host therefore does not authorize the final merge-queue mutation. Until the
daemon can validate a non-forgeable plugin/session entitlement bound to a
canonical worktree and branch at that mutation, refuse plugin `merge.add`
before dispatch and audit the denied target and session.

## Scope

- Deny plugin `merge.add` calls before generic control dispatch, regardless
  of the plugin's declared scopes.
- Keep the supplied worktree string in the plugin audit record and record the
  resident session generation.
- Require a later daemon-owned implementation for canonical branch binding,
  final mutation authorization, and successful result attribution.
