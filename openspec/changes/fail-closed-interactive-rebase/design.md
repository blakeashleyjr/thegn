# Design

## Current boundary

The existing rebase path already checks a pinned `HEAD` around launch,
compares the planned and observed commit sets, resolves a target parent with
explicit Git probes, creates owner-only exclusive scratch files with
process-specific names, and reports an unknown rebase state when required
markers cannot be read. The gaps are in the strength and scope of those
guarantees: range equality is set-based rather than ordered and base-bound;
planning and launch do not share a transaction; the sequence editor later
opens a mutable pathname; the index and sequencer generations are not pinned;
the remote path does not have the same safe-handle guarantees as a local
exclusive inode; and live-todo comparison/write is not an atomic compare and
swap against the sequencer.

The implementation must preserve the existing rejection of merge-containing
ranges and shallow-boundary targets. Only a verified commit with no parent in
both the parent-list and commit-object observations is a root. Any spawn,
timeout, output-limit, decode, repository, or Git failure is an error, never a
reason to choose `--root` or to skip a safety check.

## Operation transaction and plan identity

Acquire the common-directory mutation transaction before reading target,
base, `HEAD`, index, and sequencer state. Hold the same transaction through
plan construction, prepared-todo staging, Git consumption, outcome
classification, and cleanup. Bind the transaction to canonical repository
and worktree identity plus an immutable operation snapshot containing the
resolved target and base object ids, exact `HEAD`, index generation, and
sequencer generation. Revalidate the snapshot immediately before Git starts
and at each boundary where an external Git process can have changed state.
The advisory lock serializes Thegn writers but does not stop Git or an
external editor; generation checks and compare-and-swap remain required.

The planned commit sequence must equal the selected range in both membership
and order, and the approved base and `HEAD` must match the launch arguments.
Reject duplicate, omitted, extra, reordered, ambiguous, or no-longer-resolvable
commits. Any changed identity or generation aborts before starting a rewrite
or reports an uncertain outcome with recovery guidance if Git already began.

## Prepared todo handoff

Allocate a unique owner-only scratch object using exclusive creation in the
repository's private Git directory. Keep a stable file handle or equivalent
provider capability from creation through consumption. The sequence editor
must hand Git the exact bytes whose digest was approved, without reopening a
replaceable pathname or copying from a shared predictable name. Verify the
digest at the handoff boundary. Reject symlink, hard-link, reparse-point,
parent-directory, and path swaps on supported local platforms. Remote and
provider execution must expose an equivalent exclusive, no-follow,
generation-bound operation; if the provider cannot provide those semantics,
refuse the rewrite with an actionable error. Remove the staged object on
success, refusal, failure, timeout, disconnect, and owner teardown without
removing an object that has replaced it.

## Live todo editing

Treat the live todo as bytes plus file identity and generation, not as only a
parsed list. Parse recognized commands for the requested edit, but preserve
all untouched bytes, comments, blank lines, line endings, and custom commands.
If the requested edit cannot be represented without losing or changing
unrecognized content, refuse it and leave the todo unchanged.

Publish with an atomic compare-and-swap against the exact bytes and metadata
read for editing. The compare and replacement must be one filesystem/provider
operation or use a stable handle and generation token that prevents an
external sequencer or editor from changing the file between check and publish.
Do not treat semantic equality of parsed entries as proof that the file is
unchanged. A failed compare reports that the todo changed and asks the user to
reload; it must not overwrite the newer todo.

## Classification and recovery

Keep the public classification model explicit: `NotRunning`, `Running(status)`,
or `Unknown(error)`. Absence is valid only after every required marker was
successfully checked. A failed conflict probe, unreadable marker, competing
sequencer, or generation mismatch is `Unknown`, never `Done` or `Paused`.
Return concise manual recovery guidance that tells the user to inspect Git's
state and choose the appropriate continue, skip, or abort command. Never run
those recovery commands automatically.

## Slice boundaries

The tasks are ordered by prerequisites. They separate exact planning,
transaction fencing, local scratch consumption, remote/provider refusal or
support, todo round-trip safety, live-todo compare-and-swap, and outcome
classification. Each implementation slice should remain a focused change of
a few hundred lines with named acceptance tests and no unrelated Git API
refactor.
