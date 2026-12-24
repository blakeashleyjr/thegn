## ADDED Requirements

### Requirement: Device notification lists are allowlist filtered

A paired device whose policy permits `notifications.list` SHALL receive only
rows whose worktree is allowed by the device policy, preserving order and
applying the caller's limit after filtering. Rows without a worktree SHALL be
omitted. `unread_total` SHALL count only unread rows inside the allowlist. The
call SHALL NOT need a `notifications` topic grant. The service considers the
newest 500 rows that match the request's other filters.

#### Scenario: Device sees only its own rows

- **WHEN** a device lists notifications with allowed, disallowed and untagged
  rows
- **THEN** it receives only the allowed rows, and `unread_total` counts only
  those

#### Scenario: Default phone has no inbox

- **WHEN** a device paired without `--inbox` calls `notifications.list`,
  `notify.mark_read` or `notify.mark_all_read`
- **THEN** the request is refused with 403

### Requirement: Devices mark read only within their allowlist

For a device caller, `notify.mark_read` SHALL be refused with 403 and audited
as `device_policy` unless the id names a row of an allowed worktree among the
newest 500 notifications. An unknown id SHALL receive the same refusal as a
disallowed one. `notify.mark_all_read` SHALL mark only unread rows of allowed
worktrees among the newest 500 unread notifications, narrowed to `worktree`
when given, and SHALL be refused with 403 when `worktree` is not allowed.
Neither call SHALL retire an approval request. Non-device callers SHALL be
unaffected.

#### Scenario: Marking a foreign id is refused

- **WHEN** a device marks read a notification outside its allowlist
- **THEN** the request is refused with 403 and the row stays unread

#### Scenario: Mark all read leaves foreign rows unread

- **WHEN** a device marks all read while other worktrees have unread rows
- **THEN** its own rows are marked read and the other rows stay unread
