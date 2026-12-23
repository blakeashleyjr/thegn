## ADDED Requirements

### Requirement: Device list replies are filtered to the device's worktrees

For a device caller, `sessions.list` SHALL return only sessions whose
`worktree` exactly matches a worktree in the device policy after trailing
slashes are removed. Sessions without a worktree SHALL be dropped. The reply
SHALL clear `pid`, `cwd`, `recording` and `forked_from` for every retained
session.

For a device caller, `overview.get` SHALL return only worktree rows whose
`worktree` matches the device policy, in their existing order and subject to
the requested limit after filtering. It SHALL drop `roster`, `merge_queue`,
`pr_queue`, `ci_failing`, `approvals_pending`, `notifications`,
`calendar_today` and `partial`, and SHALL set `device_filtered` to `true`.
Device supplied workspace selectors SHALL NOT widen or narrow the host fetch.
The device overview SHALL expose only `generated_at`, `worktrees` and
`device_filtered`.

Replies to non-device callers SHALL remain unchanged.

#### Scenario: Device sessions are filtered and host fields cleared

- **WHEN** a device lists sessions with allowed, disallowed and worktree-less
  session rows
- **THEN** only rows for allowed worktrees are returned, with `pid`, `cwd`,
  `recording` and `forked_from` cleared

#### Scenario: Device overview contains only its allowed worktrees

- **WHEN** a device requests an overview while supplying a workspace selector
- **THEN** the reply contains only its allowlisted worktree rows, applies the
  requested limit after filtering, drops cross-worktree sections and includes
  `device_filtered: true`

#### Scenario: Ordinary overview replies are unchanged

- **WHEN** an ordinary caller requests an overview
- **THEN** the adapter forwards the request unchanged and returns the ordinary
  overview reply unchanged

### Requirement: Device overview needs no notifications topic but the inbox does

A device caller that authenticates with its bound Iroh peer, holds the
required scope and has a device policy allowing `overview.get` SHALL receive
the filtered device overview without a `notifications` topic grant. The
device's `notifications.list` SHALL still require the `notifications` topic
grant and SHALL be refused with `forbidden_topic` without it. The ordinary
pairing requirement and the admitted-dispatch restriction SHALL remain
unchanged: an ordinary pairing without `--allow-topic notifications`, and an
in-process dispatch admitted for a remote sender, SHALL still be refused
`overview.get` and `notifications.list` with `forbidden_topic`. The local
owner and the Lead-confined caller remain exempt.

#### Scenario: A paired device reads its filtered overview without the notifications topic

- **WHEN** a peer-bound device with read scope and the `overview.get`
  capability calls `overview.get` without a `notifications` topic grant
- **THEN** the request succeeds with the filtered device overview

#### Scenario: A device still needs the notifications topic for its inbox

- **WHEN** a peer-bound device without a `notifications` topic grant calls
  `notifications.list`
- **THEN** the request is refused with `forbidden_topic`

#### Scenario: Ordinary pairings and admitted dispatches still need the notifications topic

- **WHEN** an ordinary pairing without `--allow-topic notifications`, or an
  in-process dispatch admitted for a remote sender, calls `overview.get` or
  `notifications.list`
- **THEN** the request is refused with `forbidden_topic`
