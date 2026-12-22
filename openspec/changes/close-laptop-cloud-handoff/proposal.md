# Close-laptop cloud handoff

Give a worktree task a durable cloud owner so it can continue after the local
client disconnects. The operator can follow progress through thegn, receive a
notification when the task finishes, fails, or needs input, and create a
revocable read-only status link for someone else.

This change defines the shared workflow and its security contract. Provider
adapters and operator surfaces are implementation slices that follow this
design.

## Scope

- Hand off queued work and supported resumable running work to a cloud provider.
- Track remote state and bounded progress independently of a client connection.
- Notify through existing notification routing on terminal state or requested
  human input.
- Expose a deliberately shared, read-only status projection with state, recent
  output, diff statistics and cost when available.
- Reattach from another thegn client using the durable run identity.

## Out of scope

- Migrating an arbitrary live local process without a harness checkpoint or
  resume contract.
- A public control surface, remote input, approval, cancellation, or repository
  write through the shared status link.
- A new notification delivery provider; use existing notification channels.
- Provider-specific live verification.

## Impact

- Roadmap: J 128–129 and J 133 (durable remote worktree handoff and
  cross-host recovery); AI 422 (push notification to phone).
- Extends the existing cloud worker contract and adds authenticated owner and
  unauthenticated share surfaces. Capability catalog/scope, owner authorization,
  help-context mapping and help ratchets are required before those controls
  ship.
