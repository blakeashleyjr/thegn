# Let paired devices read their own inbox

Linear: THE-4321

## Why

A phone receives pushes but cannot list or clear the notifications behind them.
The inbox verbs are not in the phone policy, and `notifications.list` also needs
the `notifications` topic, which grants the whole inbox.

## What changes

- `pair phone --inbox` enables `notifications.list`, `notify.mark_read` and
  `notify.mark_all_read`.
- Device list replies contain only rows from the device's worktrees, filtered
  before the limit, so the `notifications` topic is no longer needed for them.
- Marking a row outside the device's worktrees is refused.
- Marking all read touches only rows of the device's worktrees.

## Non-goals

- Adding the inbox to the default phone policy.
- Granting `notifications.ack` to devices.
- Retiring approval requests by marking them read.
