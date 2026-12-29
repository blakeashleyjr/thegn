# Design — fenced merge-queue transitions

## State vocabulary

The canonical known states are `queued`, `folding`, `verifying`, `ready`,
`landed`, `deferred`, `gate_failed`, `gate_error`, `agent_blocked`,
`agent_running`, and `needs_human`. Persisted values outside this vocabulary
are `unknown`; readers preserve and report them as unknown, and no mutation may
silently coerce one to `queued`. A schema migration may add columns or indexes,
but must leave an unknown status intact until an explicit operator recovery
action resolves it.

The database owns the transition decision. `thegn-core` exposes typed
operations, transition requests, and outcomes; host/UI/API callers do not
reimplement status policy. Every successful transition is one SQL transaction
that checks the row identity and all supplied fences before changing status,
metadata, and audit event together. A failed comparison returns a structured
conflict and writes no queue mutation. Rejection audit may be appended in the
same transaction without changing the queue row.

## Transition table

This is the authoritative operation matrix for this change. Unknown statuses
are not legal sources for any operation except read-only inspection and explicit
recovery. Every row mutation compares the row identity observed by the caller.

| Operation                    | Required source                                                                | Destination/effect                                                                                                          | Required ownership and identity                                                                             |
| ---------------------------- | ------------------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------- |
| Enqueue new row              | absent                                                                         | `queued`                                                                                                                    | Canonical worktree key; captured candidate OID when available                                               |
| Re-enqueue existing row      | `landed`, an explicitly retryable held state, or `ready` whose candidate moved | `queued`                                                                                                                    | Exact expected status/version; no live claim; replacement candidate OID                                     |
| Driver claim                 | `queued`                                                                       | `folding`                                                                                                                   | Atomic owner token, new claim generation, lease, expected row version and candidate OID                     |
| Drain admission of held row  | `deferred`, `gate_failed`, `gate_error`, `agent_blocked`, or `needs_human`     | Same status while claim is acquired; driver then begins a new attempt                                                       | Atomic owner token, new claim generation, lease, expected row version and candidate OID                     |
| Driver fold/gate progress    | `folding`                                                                      | `verifying`, `deferred`, `gate_failed`, `gate_error`, `ready`, `landed`, `agent_running`, `agent_blocked`, or `needs_human` | Current owner token/generation, expected status/version and candidate OID                                   |
| Driver gate completion       | `verifying`                                                                    | `ready`, `landed`, `deferred`, `gate_failed`, `gate_error`, `agent_running`, `agent_blocked`, or `needs_human`              | Current owner token/generation, expected status/version and candidate OID; result OID for `ready`/`landed`  |
| Driver agent completion      | `agent_running`                                                                | `folding`, `deferred`, `gate_failed`, `gate_error`, `agent_blocked`, or `needs_human`                                       | Current owner token/generation, expected status/version and candidate OID                                   |
| Expired claim recovery       | `folding` or `verifying`                                                       | Same status; new owner and generation                                                                                       | Expired lease, exact source status/version and candidate OID; recovery does not itself advance the status   |
| Expired landed-claim cleanup | `landed` with expired claim                                                    | Same status; claim released                                                                                                 | Exact expired claim identity; generation remains monotonic                                                  |
| Retry                        | `deferred`, `gate_failed`, `gate_error`, `agent_blocked`, or `needs_human`     | `queued`                                                                                                                    | No live claim; expected status/version and candidate OID                                                    |
| Queue-aware land             | `ready`                                                                        | `landed`                                                                                                                    | Exclusive land claim; expected status/version, candidate OID, ready result OID, and target-ref CAS base OID |
| Remove                       | Any known unclaimed row                                                        | absent                                                                                                                      | Expected row identity; a live claim or unknown status conflicts                                             |
| Clear                        | Each known unclaimed row in the repo                                           | absent                                                                                                                      | Per-row expected row identity; claimed and unknown rows are retained and reported                           |
| Raw/manual land              | No queue approval; may record separate manual-land provenance                  | No `ready` transition                                                                                                       | Clearly separate trust contract; never treated as queue approval                                            |

No operation may use a broad `status != ...` predicate. The transition table is
the complete allowlist; an omitted source/destination pair is a conflict.
Drain may directly admit a retryable held row for another attempt without an
operator retry; this keeps the held status while acquiring the claim, then
requires the same fenced driver transitions as any other attempt. Operator
retry separately changes a held row to `queued`. Remove and clear never cancel
a live claim and never delete an unknown status. A future fenced cancellation
protocol would need its own operation, owner proof, and audit record.

## Version and ownership fences

The row version is a monotonic identity stored independently of the queue row
and incremented for every successful mutation, including deletion/re-enqueue.
Timestamps remain descriptive metadata and are not concurrency tokens. Driver
transitions compare both the row version and the claim owner/generation; claim ownership alone is not enough
to authorize a write after another transition by the same owner. Candidate OID
is checked whenever the operation's result depends on a source commit. Ready
land also checks the stored result OID and the live candidate before starting
the fold, then records landed only if the expected row and target base still
match.

Conflicts are typed values with the worktree key and relevant expected/actual
status, version, owner generation, or OID. Surfaces render those values
consistently and do not retry a conflict implicitly.

## Audit events

Each attempted operator transition records actor, operation, old/new status,
row version, candidate/result/target-base OIDs, outcome, and timestamp.
Successful driver transitions record the same identity fields. Rejections
record the conflict category and expected/observed row identity, without
pretending a state change occurred. Existing bounded retention remains per
worktree. CLI history and the control API return the same event fields and
ordering.

## Surface ownership

The CLI and TUI call the core typed operation and display its typed outcome.
The control API, MCP, and plugins expose the same operation set and conflict
shape; they may apply capability authorization before dispatch, but may not
add, remove, or reinterpret legal transitions. The CLI's `merge land` and the
TUI ready-land action use queue-aware land. The raw `thegn land` command stays
visibly separate, does not approve a queue row, and does not claim that a
branch passed the queue gate.

## Test strategy

Use table-driven tests over all eleven known statuses plus an unknown value and
each mutation operation. For every rejected pair, assert status, version,
commit provenance, and successful-event count are unchanged; separately
assert the rejection event and typed conflict. Database tests exercise each
CAS predicate. Driver tests prove expected status/version/claim/candidate are
present on every transition. Cross-surface contract tests compare advertised
operations and serialized conflict/event shapes.

Race tests use synchronized competing writers rather than timing sleeps. Race
drain against retry, remove, clear, and ready-land; assert exactly one legal
writer wins, a stale writer receives a conflict, no candidate/result OID is
lost, and no fold or target-ref action is duplicated.
