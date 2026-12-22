# Report the device policy summary from `/v1/me`

Linear: THE-3152

## Why

The app needs to show what a paired device is allowed to do and for which
worktrees without guessing from refusals. The bound device policy already
carries those facts, but `/v1/me` does not return them.

## What changes

- A device token's `/v1/me` reply includes a `device` object with `kind`,
  `capabilities`, `worktrees`, `max_input_bytes` and
  `input_agent_panes_only`.
- `worktrees` are the policy's stored path strings, unmodified, so the app can
  match them against `overview.get`.
- The existing `expires_at` and `hard_expires_at` fields remain.
- Replies for ordinary tokens are unchanged and have no `device` key.
