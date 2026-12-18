# Design

## Existing substrate

Sprites already supports detached exec sessions through `sprite-exec
--detach`, with attach and status operations (THE-2052). That is a transport
primitive for a remote command, not a durable worktree task: it does not define
thegn's task identity, provider-neutral state, notification lifecycle, or a
safe status link. The existing worker runtime and notification inbox provide
adjacent pieces, but this workflow needs an explicit ownership and projection
contract across them.

## Durable run ownership

Thegn creates a durable handoff record before asking a provider to start work.
The record binds one run ID to the canonical repository and worktree identity,
task source, provider and provider run ID, base revision, and lifecycle state.
The run ID is the idempotency key; recovery must resolve an uncertain create by
provider inventory or status before retrying, never by starting a second run.
The local client is only an observer after the provider acknowledges ownership.

Queued tasks can be dispatched directly. A running task can be handed off only
when its harness/provider exposes a supported resume or checkpoint operation.
The handoff must establish remote ownership before releasing local ownership;
if that cannot be proven, it refuses and leaves the local task running. An
ordinary local process is never represented as migrated merely because a
remote command was started.

Provider capabilities describe durable start, resume, status/events, input
requests, output replay and result collection independently. Existing Sprites
detached exec can back a command session where these semantics are sufficient;
Vercel or later providers must advertise and implement the required operations.
Unsupported behavior is rejected before provider effects.

## State, events and notification

Persist provider events with deduplication and a bounded retention policy.
Normalize provider states to queued, starting, running, needs-input,
completed, failed and cancelled, while retaining provider detail separately.
After restart, the service reconciles every non-terminal run with its provider.
Output is an untrusted, bounded event stream and is replayable from a cursor.

Raise one ordinary notification for each transition into completed, failed or
needs-input. Deduplicate by run ID and transition/event identity. Notifications
name the task and worktree and link to thegn's authenticated run view; they do
not contain provider credentials or an unredacted transcript. Existing
notification rules, quiet hours and delivery channels remain authoritative.

## Read-only status sharing

Sharing is an explicit operator action that creates a high-entropy,
revocable capability with a bounded lifetime. The unauthenticated endpoint
accepts only that capability and returns a fixed read-only projection: run
state, last update, bounded redacted output, aggregate diff statistics and
reported cost with an explicit unknown state when cost is unavailable. It
does not expose raw diffs, source files, local paths, environment values,
credentials, provider control operations or arbitrary provider URLs. The
projection uses the shared output sanitizer and is safe to embed in a link.

The capability is stored as a verifier, shown only at creation, scoped to one
run, revocable, and expires automatically. Access is rate limited and responses
are non-cacheable. Revocation and expiry invalidate access immediately. The
authenticated owner view remains separate and can offer supported controls;
the shared projection never gains those controls.

## Reattach and result collection

Any authenticated thegn client can resolve the durable run ID, verify the
owner's repository/worktree binding, resume the provider event stream from its
cursor, and attach to live output. Reattach does not restart the agent and does
not require the original client process. A different local machine may lack
the named checkout; in that case thegn can still show run status but must
request or establish the correctly bound worktree before collecting changes.
Result collection verifies repository identity and base revision before
applying or importing changes.

## Implementation slices

1. Durable handoff model, store, idempotent dispatch and restart reconciliation.
2. Sprite provider adapter using detached exec and capability-based refusal
   for operations it cannot guarantee; then add other providers separately.
3. Authenticated run list/detail, event replay, cross-client reattach and safe
   result collection.
4. Terminal and needs-input notification routing through the existing inbox.
5. Share capability lifecycle and a read-only status endpoint/UI, with expiry,
   revocation and security review.

Each slice adds its own regression coverage and updates its relevant user help.
