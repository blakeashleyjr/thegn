---
id: merge-queue
title: Merge queue
parent: workflows
order: 2
contexts: [panel:merge]
actions: [integrate, merge-drain, open-merge-queue, sweep-merged]
---

# Merge queue

A **local** merge queue: finished branches queue up, and a fold-actor
lands them on `main` one by one — fold, gate, advance the ref — without
ever checking `main` out. It is on by default (`[merge_queue] enabled = true`);
set `enabled = false` to turn it off. A landing requires a successful
`gate_command` on the folded tip. If the command is empty or `gate_on = false`,
the queue holds the branch; `thegn land --trust-gate` can skip the run only when
a trusted attestation matches both the branch commit and current target tip.
Set `gate_command` to run a check on each folded tip before it lands. For this
repository, use `gate_command = "just release-gate"` to build and check a fresh
release candidate from the folded checkout. It also typechecks the macOS and
Windows code, and fails if it cannot check one of them.

## Queueing

A worktree with pipeline rows is admitted only when its newest row that is not failed, abandoned or superseded is finished and has a trusted gate attestation for the enqueued commit. A worktree whose pipeline rows all failed, were abandoned or were superseded is refused, not treated as a worktree without a pipeline. A refusal for a finished row directs the operator to run `thegn dispatch gate <row>` on the committed HEAD. An unfinished or unrecognized row must first be completed or reconciled; its refusal directs the operator to `thegn dispatch verify <row>` and an allowed `thegn dispatch set-status <row> <status>` transition. `thegn merge add <worktree> --admin --why <reason>` records an override on that pipeline row.

Add the current worktree's branch from the [[panel]]'s _merge_ section,
the sidebar row menu, or `thegn merge add` in the pane. The queue is
persisted; entries survive restarts. The section shows the active
project's queue by default; `g` widens it to every project.

The project header in the full sidebar also shows a compact queue token when
that project has active entries. It summarizes the highest-priority tier —
blocked, working, or populated — and is a shortcut to this existing Work ▸
Merge queue section. The token is omitted for empty or landed-only queues and
is not shown in rail mode. The bottom-bar summary is opt-in: set
`[bars] bottom_right = ["mq"]` if you want it alongside the other widgets.

## History shapes

With `[merge_queue] land_strategy = "rebase"`, the queue holds a branch whose
replay range contains a merge commit — including octopus and criss-cross
histories — or an unrelated/orphan root. Rebase is deliberately limited to a
linear descendant of the target, so the hold is reported as
`UnsupportedMergeHistory` with the reason that merge commits or unrelated
history cannot be replayed; no part of the branch is replayed and the target
ref does not move. Use the `merge` or `squash` strategy, or linearize the
branch, when that history should be landed.

## Landing

On native Windows, the shared headless agent runner is unsupported. A merge
conflict or gate failure handoff is rejected before an agent attempt is spent,
and `thegn config validate` warns when queue agent settings are configured.
The held row keeps the reason and reports the typed
`headless_hold_code: "unsupported_headless_platform"` field in
`thegn merge list --json` and the queue panel. It remains eligible for a
supported runner.

- **Integrate** (palette, or the section's key) drains the queue once:
  each queued branch is folded into `main` and the configured gate must pass
  before the ref advances. Without an enabled gate command, clean branches
  stay queued with a gate setup error.
- **Drain warning.** A drain prints one line (and adds it to `--json`
  `warnings`) for each queued worktree on a provider env, since commits inside
  the sandbox are not in the drain until pulled. It still drains them.
- **Drain (agent autopilot)** hands a textual conflict or red gate to a coding
  agent admitted by the configured isolation floor, then retries the fold and
  gate. The built-in task prompt includes the target branch and base commit OID,
  plus conflicted paths or the bounded gate-log tail; a custom prompt controls
  which of its available fields are included. Gate output is available only
  when the fold succeeds and a gate is enabled. A textual conflict stops before
  the gate runs, so that task has conflict details rather than gate output. The
  agent works in the queued branch's worktree, while the merge queue still
  performs the final fold and target advance. A sandbox refusal holds the row without
  spending an attempt; exhausting `agent_max_attempts` marks it `needs_human`.
  Each eligible row is claimed by the drain working it, so a concurrent drain
  skips that row with a warning; an expired claim on a still-claimable row can
  be taken over after about five minutes.
  A row for a worktree thegn has not registered is claimed only when
  `git worktree list` attributes it to this repository on the queued
  branch; otherwise it is skipped with a warning.
- `thegn merge list` shows the drain holding each row (its owner, claim
  phase and lease), and `--json` adds a `claim` object (`null` when
  unclaimed); the claim token is never shown. A landed row also shows the
  source tip, the target base and the result OID of the landing (`--json` adds
  a `landed` object, `null` when the row is not landed); rows landed by
  `thegn land` or before schema v107 show only what was recorded.
- `thegn merge list --json` and control `merges.list` rows carry
  `identity_drift`: `null`, or `{"reason": ...}` when the row is held because
  its branch or worktree identity changed since it was queued. A landed row
  whose cleanup was refused carries `cleanup_class`, the same stable class id
  as `merge sweep --json` `kept[].class`, and `null` otherwise. Re-enqueue with
  `thegn merge add` to adopt the new identity. `merge.list` (HTTP and
  MCP) also reports `cleanup_retry` (attempts, next retry time, refusal class)
  and `cleanup_hold` for landed rows whose cleanup was refused or held.
- The Merge queue panel shows the same claim: a held row is marked `claimed`,
  and Full view names the owner, claim phase and lease (or says an expired
  claim is recoverable). Landed rows with a configured grace period show the
  time remaining before automatic worktree cleanup, including in Full detail.
- `thegn integrate` does the same from any shell. It prints the branches
  it is about to fold and asks before folding any of them; `--dry-run`
  prints that plan and stops, and `--yes` skips the prompt (required to
  fold non-interactively).
  If the state database cannot be opened or the queue cannot be read, the
  integration is held during preparation and reports the database error.

For a one-off stacked fold, `thegn integrate --order a,b,c` nominates exactly
those candidate branches in that order, even when `require_enqueue` is on.
`--into branch` retargets that ordered fold to an existing local branch, and
`--from branch` resumes at a named entry after confirming the earlier entries
are already ancestors of the target. Ordered folds stop at their first
conflict and print a resume command; `--into` folds leave worktrees in place
until the eventual land of the stack branch, and `--into` is unavailable in
push mode.

### Fixing across lanes

For a deferred branch or failed gate in an ordered `--into` fold, configure the
commented `integration-fixup` recipe under `[[pipeline.stages]]` and use the
printed hint to open it. It is an ordinary stage that you can run with
`thegn session open`; `thegn integrate` only prints the handoff and never
launches an agent automatically.

Only branches you **queued** are folded. `--all`, or `[merge_queue]
require_enqueue = false`, widens it to every _eligible_ worktree branch —
which means every clean branch not already on the target, including work
still in progress. That test cannot tell a finished branch from one you
are midway through, and a land is awkward to walk back even with the
grace period below. Prefer `thegn merge add`.

`thegn merge land` and the section's `l` action land only a local, unclaimed
`ready` queue row with a gate result for the checked-out branch, and the branch
must still point at the commit the queue verified. A branch that moved after
verification is refused; run `thegn merge add` to re-enqueue it so the queue
verifies the new commits. Otherwise they refuse with the reason; use
`thegn land` to land that branch outside the queue.

- A blocked branch is re-attempted by the next drain automatically. Once
  it has burned its `agent_max_attempts` the agent stops being
  dispatched for it — `thegn merge retry` re-arms held rows only
  (`deferred`, `gate_failed`, `gate_error`, `agent_blocked`, or `needs_human`)
  after you've fixed something, and refuses every other state. The section's
  `r` gesture follows its own retry path and only rearms the saved row that is
  still held as displayed. If the row is only projected while loading or has
  no saved target branch, it reports that refresh or record repair is needed
  instead of creating or overwriting a queue row.
- A local queue row is bound to the branch tip recorded at enqueue. If the
  branch moves or disappears before a fold or fixer dispatch, the row is held
  `agent_blocked` with an `identity drift:` reason and no attempt spent. If a
  fixer runs but exits with a replaced checkout or branch, its attempt remains
  spent and the result is held. `thegn merge add` re-enqueues it against the
  current tip. This also applies when a held branch fast-forwards outside the
  fixer: `thegn merge retry` preserves the saved candidate pin, so use
  `thegn merge add` to adopt the new tip. A fixer result is recorded only after
  the original checkout identity and branch are verified, under the same
  active drain claim and saved candidate.
  The row also records which repository and Git worktree registration the path
  belonged to; if the worktree is gone, now belongs to another repository, or
  has a different registration, the row is held the same way before any fold.
  A row queued by an older thegn that did not record this identity is held the
  same way until `thegn merge add` re-enqueues it.
  Local enqueue captures physical identities for the worktree root, repository,
  and linked-worktree registration with the branch ref and candidate commit.
- If a fixing agent does not start, the row is held `agent_blocked` with no
  attempt spent; `thegn merge retry` re-arms it.
- Retrying a legacy local row keeps its missing enqueue identity. Use explicit
  `thegn merge add` to capture and adopt a fresh local snapshot; `drain --all`
  leaves existing legacy rows held.
- If Git cannot read the queued branch or fixer's checkout during a drain, the
  row is held `agent_blocked` with a `candidate unreadable:` reason and Git's
  error, without spending an attempt. Retry it once Git is readable.
- When a drain holds a row, `thegn merge add` (re-enqueue) and `thegn merge rm`
  refuse and name the drain; `thegn merge retry` and `thegn merge land` refuse;
  `thegn merge clear` removes unclaimed rows, names kept claimed rows, and exits
  non-zero. If a later dequeue fails after earlier rows were removed, the error
  reports the removed count, any claimed rows kept, and the failure cause. The
  control API answers
  `conflict` for a local row's claimed-row refusal on add and clear. A claim
  that expired on a row already marked landed (for example, if a drain stopped
  after recording the land) is released by `thegn merge rm`, re-enqueueing
  with `thegn merge add`, and worktree deletion. Live claims and expired claims
  on rows that have not landed remain subject to the existing refusal rules.
- An unrecognised stored queue status is shown as such and has no land or
  retry key.
- `thegn land` and `thegn integrate` can finish a land while an active drain
  claims the row, but they do not record the landed row and report that it was
  not recorded.
- `thegn land` also lands a linked worktree that thegn does not track (a plain
  `git worktree add` checkout). It prints that the worktree is not registered
  and records no landed row; a path matching several registry rows is refused.
- Deleting a worktree keeps its queue row while an active drain has claimed it.
- Closing a tab or removing a workspace registration (including keep-files
  removal) removes unclaimed queue rows and their events. A row held by an
  active drain stays until the drain releases it, and a recognized
  `BranchRetained` cleanup hold stays as retained history. `thegn repo forget
--apply` keeps the forget event it records after removing the queue row.
- Automatic landed-worktree cleanup (`on_landed = "remove"`/`"detach"`, the
  `expire` sweep, and `thegn merge sweep`) skips a row another drain still
  holds: nothing is removed, and the sweep lists it as `merge_claimed` without
  starting the retry delay. The next sweep collects it after the drain releases
  the row. An expired claim does not block cleanup. Before automatic cleanup
  removes a landed worktree, it compares the enqueue identity recorded for the
  row (repository and Git worktree registration) with the live checkout.
  If the worktree was removed and re-created or now belongs to another
  repository, cleanup removes nothing and keeps the entry with class `identity`
  and reason `worktree identity changed since the branch was queued (...); kept`.
  A row without a recorded identity is cleaned as before.
- Renaming a worktree that has a merge-queue row is refused, and nothing is
  renamed. While a drain holds the row the refusal names the drain; otherwise
  run `thegn merge rm` first. If the queue cannot be read, the rename is refused
  too.
- `thegn merge history` (`--worktree`, `--limit 1-200`, `--json`) lists the
  drain's own status transitions (each status it wrote, with the landed commit
  as the result) as well as retry, remove and clear outcomes, newest first: who
  acted, the status before and after, and the candidate and result commits. A
  manual outcome from `thegn merge land` (including the panel's land key),
  `thegn land` or a `thegn integrate` fold is also recorded, under operation
  `land`, `raw_land` or `integrate`, with its status before and after and result
  commit. A newly created row has no prior status. A landed drain transition
  also names the target base: the commit the target branch pointed at before
  the land, so history shows candidate, base and result for every drain
  landing. Up to 200 events, including drain transitions, are kept per
  worktree. Normal removal drops history with an unclaimed queue row; claimed
  rows and `BranchRetained` cleanup holds keep their history. Offline
  `thegn repo forget --apply` retains the forget event it records. When a matching
  queue row exists, a refused `thegn merge land` (or the panel's land key) is
  recorded as operation `land` with its outcome (for example `not_ready`,
  `candidate_moved` or `claimed`); the row stays unchanged, and an audit-write
  failure does not hide the refusal.

## Land strategy, signing, drivers

Every land advances the target ref only by an object-DB fold + gate +
compare-and-swap, defers the whole branch on any conflict, and is a no-op
for a branch already merged. Within that, `[merge_queue]` lets you shape it:

- **`land_strategy`** — `merge` (the default 2-parent merge commit),
  `squash` (one single-parent commit with the merged tree), or `rebase`
  (`linear`; the branch's own commits replayed one at a time, keeping
  their original author). `land_message` templates the merge/squash
  subject (`{branch}`, `{target}`, `{subjects}`).
  With `rebase`, a branch containing merge commits or history unrelated to the
  target is held `needs_human` before replay starts; no fixing agent runs. Land
  it with the merge or squash strategy, or linearize the branch.
- **`sign_commits`** — sign the fold/land commits thegn creates. Signing
  is always non-interactive: a locked agent, a missing key, or anything
  that would prompt stops the drain as an _infrastructure_ error with a
  reason — it never marks the branch `needs_human` and never wakes the
  fixing agent, because a signing fault is not the branch's fault.
  Automated commits have a 120-second internal fail-safe: Git is killed and
  the timeout is reported without advancing either ref (on Unix, the isolated
  signer/hook process group is killed too).
  `thegn doctor` probes signing readiness when this is on.
- **`rerere`** — reuse recorded conflict resolutions across drains from the
  queue-private cache, trained from conflict-resolving history and imported
  read-only from the repository's `rr-cache`. The private cache lives under
  thegn's state directory (`$XDG_STATE_HOME/thegn/gate/`); folds never write
  the repository's `rr-cache`. Only resolved pairs are imported. Imports
  include Git's numbered variant resolutions. When the cache exists,
  `thegn doctor` shows its entry and resolved counts; `--json` reports it as
  `source_control.rerere_cache` (`path`, `present`, `entries`, `resolved`),
  null when rerere is off or outside a repository. If the cache is unavailable,
  the fold reports the conflict as usual. A rerere-resolved merge still runs
  the gate before landing.

Folds never run a repository-configured custom merge driver. A conflict on a
path governed by one defers the branch to `needs_human` with
`custom merge driver not run by folds: <path> (merge=<name>); resolve by hand`;
no agent is dispatched. If thegn cannot read the merge configuration, the
fold holds as an infrastructure error.

A mode-160000 conflict is different: the queue defers it as a **submodule
pointer conflict**, naming the path and both ours/theirs object IDs. It never
chooses a pointer automatically and never sends that path through lockfile
regeneration, rerere, or the throwaway merge's blanket stage step. The same
structured message is available to the conflict handoff; ordinary text
conflicts retain the usual fold behavior.

Lockfile regeneration accepts content changes and deletions only within the
conflicted paths. Only the conflicted paths may change: a new path must be a
regular file, an existing path must keep its mode, and deleting one is allowed.
Anything else, or a change to any other path, falls back to the usual conflict
handling. Each accepted regeneration prints one audit line: “merge
queue: regenerated <paths> (approved outputs: exactly the conflict set) with
command `<command>` (timeout Ns) -> tree <oid>”.

### Regenerating generated files

The same path rebuilds any generated file, not only lockfiles.
`regenerate_command` runs in the throwaway merge worktree and sees the
conflicted paths in `THEGN_REGENERATE_PATHS`, one repo-relative path per line, so
one script can route each path to its generator. The thegn repository uses
`scripts/fold_regenerate.sh` this way, set in your own config:

```toml
[project.thegn]
repo_path = "/absolute/path/to/thegn"  # your main checkout, not a linked worktree

[project.thegn.merge_queue]
regenerate_paths = ["**/Cargo.lock", "docs/api/control-v1.json", "config/config.toml.example"]
regenerate_command = "bash scripts/fold_regenerate.sh"
```

If you already have a bound `[project.thegn]` block, add only the `merge_queue`
table; an unbound block is refused, which turns the queue and auto-landing off.

The list replaces the default lockfile list, so name the lockfiles again.

The `docs/api/control-v1.json` route compiles `thegn-svc`. Enable it only on a
machine where heavy builds are allowed, with a warm `CARGO_TARGET_DIR`. With
`gate_sandbox = "sealed"` the command has no network and cannot write to a
target directory outside the merge worktree, so that build starts cold or fails.
A failed command, or one that runs longer than 10 minutes, falls back to the
usual conflict handling.

## After it lands

Every landing records where it came from. **Integrate** records both the gated
source tip and the target base; a **ready land** records the admitted source
(`candidate_oid`); a **manual land** records neither, because the commits were
not admitted by thegn. The event row carries the same values.

`on_landed` decides what happens to a worktree whose branch just landed.
The default is **`expire`**: the worktree is filed into the _Merged_
folder and kept there for `merged_ttl_secs` (7 days out of the box),
then the worktree is swept away. Automatic cleanup keeps the branch ref because
it cannot atomically prove that both source and target refs are direct refs.
`thegn merge sweep` reports this limitation and retains the queue evidence for
explicit cleanup.

The grace period exists because the two halves of a land are not equally
recoverable. The branch ref is the merge commit's second parent, so it
costs one command to recreate — but the worktree **directory** holds
gitignored state (`target/`, `.direnv`, env files) that exists nowhere
else. A week is how long you have to notice.

- **Sweep merged** (palette, or `thegn merge sweep`) collects everything
  already past its grace period, now. `--force` ignores the remaining
  time and clears the lot.
  `thegn merge sweep` exits non-zero when a local worktree was refused or only
  partly cleaned up, so scripts can tell. A `claim_busy` or `merge_claimed`
  refusal also makes that sweep incomplete. Existing THE-596 branch holds and
  rows that cannot be identified as belonging to this repository are reported
  as informational and do not change the exit status.
  `thegn merge sweep --json` prints the same result as one JSON document; each
  refused entry in `kept` has a stable `class` (`database`, `identity`,
  `claim_busy`, `merge_claimed`, `unsafe`, `remote`, `resources`, `removal`),
  and `incomplete` matches the exit status.
- A refused cleanup is retried with a growing delay (5 minutes, doubling up to
  a day). Until then it is reported as informational and does not make that
  sweep incomplete; `--force` retries immediately.
- The _merge_ section's **`c`** does the same for that repo after a second
  press: it clears the landed rows and sweeps their worktrees together. Under
  `expire` a landed row _is_ the grace-period clock, so clearing one without its worktree
  would strand the worktree in _Merged_ with nothing left to collect it.
- A merged worktree you have gone back to and **edited is never removed**. A
  timed sweep keeps it and its row, and the worktree becomes eligible again
  once the changes are committed or discarded. `--force` retires only its
  landed row ("edited since landing") and leaves the worktree and branch for
  you to remove; nothing collects it afterwards.
- The sweep runs at startup and after each land. The terminal UI has no timer,
  so something that comes due while thegn is closed is collected at the next
  launch rather than at the stroke of the deadline.
  Sweep results appear in the status line; an empty startup sweep is silent.
- The pane daemon also sweeps, with no window open: on its five-minute
  maintenance pass it reads the queue and sweeps any repository that has a
  landed worktree past its grace period. That is what collects merged
  worktrees on a `thegn serve` host nobody launches a UI on. A daemon sweep
  never forces, logs what it collected, and records a worktree it had to keep
  as an unread **queue held** notification (once, until you read it).
  **Sweep merged** from the palette reports `merge queue: nothing to sweep`
  when there is nothing to do.
  After an in-app drain or panel land, worktree cleanup results appear as
  toasts. `thegn merge drain` prints them in its warnings, including in the
  `--json` `warnings` array.

Set `merged_ttl_secs = 0` to keep merged worktrees indefinitely (the same
as `on_landed = "move"`: neither `--force` nor the panel's **`c`** removes
them; **`c`** clears only the landed rows), or `on_landed = "remove"` to delete immediately
with no grace period at all.

A one-shot **`thegn land`** (the blessed alternative to `git checkout main
&& git merge`) files the worktree into _Merged_ too, but always **leaves it
in place**: it never removes the worktree or deletes the branch, whatever
`on_landed` says, because it is routinely scripted from _inside_ the worktree
it lands. It also records no queue row, so a worktree it files is **not**
expiry-swept — only branches landed through the queue (a `landed` row) are
collected. Remove such a worktree yourself once you're done with it. (Under
`on_landed = "off"` a `thegn land` instead clears any stale _Merging_ /
_Needs attention_ membership, so a fold-actor land never strands it.)
The main checkout, including a path alias to it, is never registered or filed
in a lifecycle folder. If worktree identity cannot be read, the queue reports
the error and files nothing; `thegn land` reports the same error.

`thegn land` declares the exact state-DB capabilities needed for the remote
target guard and this folder bookkeeping. It may therefore operate on the
supported older schema without migrating it. If the guard or schema preflight
is unavailable, land refuses before moving git refs. If an I/O failure occurs
only after git has already landed but before the folder update, the command
prints an explicit `sidebar lifecycle bookkeeping unavailable` degraded result
instead of silently claiming that every side effect completed.

The fold advances the ref without checking anything out, so any worktree
sitting **on** the target would be left with a stale working tree. Every
such checkout — the main one or a linked worktree — is fast-forwarded as
part of the land. One with real uncommitted work is left alone and
_named_, with the `git reset --keep` that syncs it: don't commit the
pending deletions `git status` shows there, they are the fold, not a
deletion.

## Across hosts

The queue is **anchored to the target repo** — the host where `main`
lives — because the fold happens inside that repo's object store. Queue rows
can contain registered metadata for worktrees on **other machines**, and each
row's host is shown as an `@host` chip in the _merge_ section. Before any
transport, the drain checks whether canonical-history admission supports the
source. The current drain holds SSH and provider sources as `gate_error` before
bundle ingestion contacts them.

For a source admitted by canonical-history checks, a tip from another host is
streamed into private local storage in a bundle capped at 4 GiB and bounded by
the drain's subprocess deadline. A size, timeout, producer, storage, or
validation failure defers the row with the reason.
On the dev channel, Ctrl-C or SIGTERM during a drain also cancels an in-progress
bundle transfer: its producer is stopped, no ref is published, and the row is
reported as cancelled with `gate_error` for retry on the next drain. Fetching
the bundle into the target store is bounded by the same
subprocess deadline.
On the dev channel, the consumer's `git fetch` from that bundle also stops
when the drain is cancelled instead of running until the deadline.

Run the drain **where the target repo lives**. If you invoke it from a
machine other than the target's host, thegn tells you which host to run
it on — the fold, gate, and ref-advance must be co-located with `main`.

`[merge_queue] remote_mode` chooses how an off-host worktree gets into that
target:

- **`route_to_host`** (the default) keeps the target host authoritative. A
  provider-provisioned environment or user-managed SSH worktree receives the
  host-canonical worktree id, a reachable control URL, and a dedicated
  `merge_add` token. That token can enqueue only its registered worktree; it
  cannot list worktrees or queues, stage/commit, type into a terminal, or clear
  the queue. The host re-reads the registered repo, branch, and remote location
  and uses that location to ingest the tip; it never treats the remote absolute
  path as a host-local path.
  Each drain removes up to 64 leftover ingest refs under `refs/thegn/mq/` that
  no queued entry uses. If the queue or ref list cannot be read, it removes
  none.
  An ingest ref carries the claim generation of the drain attempt that created
  it. A pre-ingest prune keeps a ref from a newer claim generation, so a late
  former owner cannot delete the current claimant's ref; the orphan sweep
  removes it after the queue row is gone.
- **`push`** folds and gates in the provider clone, advances its local target,
  and pushes that target to `origin`. It needs no inbound host control endpoint,
  but origin—not the host queue—is the convergence authority.

Route credentials live in opaque per-worktree, owner-only runtime files. A
provider receives its file after reusable-image checkpointing through the
provider's secret exec environment. A user-managed SSH target receives the same
two data lines over SSH stdin; the token never enters ssh argv, logs, transcript
text, or an artifact. SSH ownership includes account, host, connection identity,
and worktree, so worktrees sharing one remote `$HOME` cannot replace or revoke
each other. Reattach reuses a still-valid installed credential so an existing
pane keeps working; endpoint changes, expiry, or a binding mismatch rotate it
atomically. Recycling/destruction and SSH worktree deletion revoke the token
before owner metadata disappears. The host persists only the token hash.
An installed route credential is reused only while it has at least seven days
remaining; otherwise it is rotated. SSH reads are capped and time-limited, and
oversized or malformed credential files are refused.

Route-to-host merges need a live `thegn serve` TCP registration and a declared
confidential topology: `[serve] topology = "tls-terminated"` behind a loopback
TLS proxy, or `"tunnel"` for a trusted encrypted tunnel, with a reachable
`advertise_host`/`advertise_port`. Plaintext direct exposure is not eligible.

A missing endpoint does not block provisioning. When no live serving daemon
exists, or the topology is plaintext, thegn finishes provisioning the
environment without a credential. It revokes any old grant for the worktree,
removes any stale credential file, and shows one notice per worktree. Inside
that environment, `thegn merge add` then refuses with an error. The error tells
you to start `thegn serve` on the host and reopen the worktree. No token is ever
minted without a verified secure origin. The next open or reattach after
`thegn serve` is live installs the credential.

Two live daemons that advertise different origins, or an invalid `[serve]`
config, still stop provisioning with an error.

After changing the endpoint, reprovision or reattach/open the environment to
rotate the credential. A missing endpoint/token, invalid scope, unknown
worktree, stale registered location/branch, or failed remote branch lookup is
an explicit error and never creates a remote-local fallback row. If inbound
secure serving is unavailable, select `remote_mode = "push"` deliberately.

The control URL handed to a remote environment comes only from a live
`thegn serve` daemon in this state directory. Its heartbeat must be current and
within the freshness window, and the URL must be a plain origin using the
configured scheme. If live servers advertise different URLs, enqueue refuses
until only one origin is advertised.

For a branch on another host, the drain fetches its tip into a private
per-attempt ref and removes that ref afterwards. Just before moving the target
branch, it reads the source tip again; if it moved, the land stops with a
`source_moved` gate error and retries on the next drain.

## The fixing agent

Point the handoff at an agent either by naming one of your `[[agents]]`
entries — thegn supplies the headless flags for its provider — or by
writing the command yourself:

```toml
[merge_queue]
conflict_handoff = "agent"
agent = "claude"            # an [[agents]] name; thegn adds `-p …`
# agent_command = "..."     # ...or spell it out; this wins when both are set
```

An agent thegn doesn't recognize still works: the prompt is appended as
an argument. With neither key set the handoff quietly becomes "notify",
so a drain says so out loud when `agent` names nothing that exists.

**Write placeholders bare.** Values are shell-quoted for you, so
`-p {prompt}` is right and `-p "{prompt}"` hands the agent a prompt
wrapped in literal quote characters. `thegn config validate` catches it.
POSIX shell brace groups such as `{ printf '%s' {branch}; }` are supported in
command templates. The outer braces remain shell syntax and bare placeholders
inside the group are validated and substituted as usual; unknown placeholders
remain errors.

`{prompt_file}` (for example, `my-agent --prompt-file {prompt_file}`) passes
the agent an owner-only file under the worktree's git directory. Its contents
are kept out of the rendered command and `$THEGN_TASK_PROMPT`; the file path
itself is visible in the command line. thegn deletes the file when the run
ends; a remote sandbox placement refuses the run. A prompt file left by an
interrupted run is removed when a later local agent run prepares that
directory, if the regular `prompt-*` file is over 30 days old. A prompt file
that a running daemon session still holds is kept, however old; the daemon
removes it when the session ends. Without
`{prompt_file}`, an oversized prompt is shortened to fit (about 100 KiB) with
a `... task data omitted ...` marker. The `$THEGN_TASK_PROMPT` and
`$THEGN_MERGE_PROMPT` copies have the same limit, so a large prompt does not
prevent the agent from starting.

Headless agent launches do not hide process metadata from other processes.
Depending on host permissions, `/proc/<pid>/cmdline` or `/proc/<pid>/environ`
may expose command arguments or environment values. In particular, `{prompt}`
puts prompt text in the shell command line, and credentials supplied through
environment variables remain in the child environment. Use `{prompt_file}` to
keep prompt contents out of argv and environment; use credential homes for
provider authentication, while remembering that their paths can still appear
in process metadata. Owner-only file permissions protect the prompt file from
other users, not other processes running as the same user; a same-user process
that can read its visible path can read the prompt while the run is active.

If a queue agent is refused at sandbox entry, it is not started and its row
records the refusal class and fix; merge-queue rows stay
`agent_blocked`, while PR-queue rows need `needs_human`. Autopilot records the
same refusal hint in its failure state. A systemd user-scope wrapper that
cannot connect to the user bus is also held as infrastructure before an agent
attempt is spent, with the wrapper diagnostic recorded on the row.

What the agent is _told_ is yours to change. Leave a prompt empty for
thegn's built-in instructions, or override one per blocker kind:

```toml
[merge_queue.prompts]
conflict = "Fix {branch} for {target} at {target_base}. Conflicts:\n{paths}"
# gate_failure also gets {target_base} and {log}
```

Placeholders are checked against the kind (`conflict` gets `{branch}`,
`{target}`, `{target_base}`, `{worktree}`, `{paths}`, and
`{submodule_conflicts}`; `gate_failure` gets `{branch}`, `{target}`,
`{target_base}`, `{worktree}`, and `{log}`) — a typo is a config error, never a
blank sent to the agent. The target base is the OID of the target commit used for that
fold attempt.
A repo can carry its own via `[project.<slug>.merge_queue.prompts]`,
merged key by key with your global ones.

If you replace a prompt, keep its rules: the agent must commit on the
branch and must **not** push or touch the target. thegn does the fold and
ref-advance itself, which is what keeps the object store coherent.

## The gate

The folded tip is checked out into a **bare** gate worktree — a fresh
checkout of the merge commit with no dependencies installed. That is the
point (it tests the union, which exists nowhere else), but it means
`gate_command` cannot rely on a project-local toolchain: no
`node_modules`, no virtualenv, no `.direnv`. Rust works out of the box
only because `cargo` is global.

Gate setup, gate and regenerate commands, custom merge drivers and rerere,
Tests panel runs, and command-based test discovery execute candidate code on
the host without isolation, with access to its environment, files, and network.
`thegn doctor` lists these under “Host execution (no isolation)”; a non-empty
failed or errored gate log starts with a line identifying host execution.

Provision tools and dependencies with `gate_setup_command`, which runs first
and is **not** part of the verdict. Setup and gate commands must leave the
source worktree free of untracked and ignored files; put generated files and
reusable caches in an external output or cache directory instead. A setup
command that writes into the checkout is an infrastructure error, even if the
gate command would pass.

`gate_setup_timeout_secs` defaults to `1800` seconds (30 minutes), while
`gate_timeout_secs` defaults to `3600` seconds. Set either to `0` to disable its
deadline, or tune setup and gate separately. A timeout is an infrastructure hold
(`gate_error`), never a red result attributed to the candidate branch. Filesystem
operations around workspace preparation cannot be interrupted by these command
deadlines, and a process stuck in uninterruptible OS I/O can delay reaping and
keep its quarantined lease held. The matching environment overrides are
`THEGN_MERGE_QUEUE_GATE_SETUP_TIMEOUT_SECS` and
`THEGN_MERGE_QUEUE_GATE_TIMEOUT_SECS`.

With `gate_reuse_worktree = true` (the default), the gate reuses a stable
per-repository target under thegn's state directory. An explicit
`gate_target_dir` is split into a per-repository directory, so repositories do
not share a target. A gate that does not reuse its worktree always builds in a
private target and ignores `gate_target_dir`. `[disk] shared_target_dir` is a
shared root with a stable target subdirectory per worktree, which prevents local
crates from being reused across checkouts while leaving compatible compiler
results available through sccache. When `gate_target_dir` is set, doctor reports its
`<dir>/repo-<id>` layout.

Pressing Ctrl-C or sending SIGTERM during `thegn integrate`, `thegn land`, or
`thegn merge drain` cancels the fold without blaming a branch. If cancellation
stops a gate already running for a row, that row is recorded as `gate_error`;
rows not yet started remain queued. A row whose fold still reports a conflict or
red gate as cancellation arrives is held `agent_blocked` without starting a
fixing agent or spending an attempt when agent handoff is enabled and an attempt
remains. Conflicts with the default notify handoff remain `deferred`, and red
gates after one or more fixer attempts exhaust the budget remain `needs_human`.
The gate also returns `gate_error` if its command moves checkout `HEAD` or changes
the index from the pinned candidate.

When a red union is being localized, `diagnosis_max_gates` (default `8`) caps
the total gate attempts and `diagnosis_timeout_secs` (default `3600`) bounds
each setup and gate phase by the diagnosis time remaining when that prefix
starts. Setup and gate deadlines for a prefix are calculated together, so the
phase deadlines can outlast the aggregate diagnosis deadline when setup uses
most of the remaining time. Diagnosis stops without blaming a candidate when
either cap is reached. Set either value to `0` to disable diagnosis and hold the
batch without localization. Increase the caps for large repositories whose
failures need more prefixes or longer setup and test runs.

That split matters, because a gate can fail two different ways and only
one of them is about your branch:

- **`gate_failed`** — the gate ran and went red. A verdict about the
  code, and the one a fixing agent can act on.
- **`gate_error`** — the gate could not run at all (missing binary,
  setup failed, killed). An environment fact. It never wakes the agent,
  never triggers a bisect, and never blames a branch — but it is retried
  on the next drain, since the environment may be fixed by then. The human
  footer and `thegn merge drain --json` report each gate error's `phase`
  (preparation, setup, or gate) and `class` (timeout, spawn, killed,
  setup_failed, capture, poisoned, preparation, signing, source_moved, or
  cancelled). The JSON `gate_verdicts` entries carry both fields.
  `thegn integrate` and `thegn land` include the same `(phase/class)` pair in
  their gate-error messages.

Before each candidate, a reused gate worktree is cleaned of untracked and
ignored files. Its tracked files and index are checked after setup and after
the gate, and both commands must leave the worktree free of untracked and
ignored files. A changed tracked file or leftover workspace input makes the
gate an infrastructure error, not a pass. Build caches belong outside the
worktree.

## Driving it from an agent pane

thegn ships the queue's instructions to whatever coding agent you run in a
pane, so you don't hand-install anything. When the queue is enabled, each
worktree is seeded with three Claude-format assets:

- `.claude/skills/mq/SKILL.md` — `/mq`, the overview an agent finds on its
  own when you ask it to queue or check a branch.
- `.claude/commands/mq-add.md` — `/mq-add`, commit this worktree's branch
  and enqueue it.
- `.claude/commands/mq-drain.md` — `/mq-drain`, work the queue by hand:
  land what is clean, resolve the rest yourself, repeat. The
  agent-autopilot equivalent of `thegn merge drain`, for when you'd rather
  drive than configure `conflict_handoff`.

They are written at worktree-create time and back-filled at startup, and
each is added to the repo's `.git/info/exclude`, so they never show up as
untracked changes. Nothing is seeded while `[merge_queue] enabled = false`.
Edit them freely — they are rewritten on the next launch, so keep local
changes elsewhere.

### `merge.drain` over the control API

`thegn api call merge.drain --params '{"worktree":"<path>"}'` (also an MCP tool, gated
like `merge.add`) starts `thegn merge drain --json` for that worktree's repo in
the background and answers at once with `{started, repo, pid}`. The worktree
must be registered with thegn and local to the host that owns the queue. The
drain runs inside the same CPU cap as the gate. Only one drain per repo runs at
a time: a second request, or one made while another drain holds a queue claim,
is refused with "a drain is already running". When the drain finishes, one
notification summarizes it: `queue_landed` if anything landed, otherwise
`queue_held`.

## Watching

The full sidebar token and optional `mq` widget show queue depth; the _merge_
section lists entries with their gate state. Failures surface as
notifications. Deferred and red-gate holds create inbox-only `queue_held`
notices, while bookkeeping or persistence failures create inbox-only
`queue_needs_human` entries. Set `[notifications] merge_queue_hold_desktop = true`
(`THEGN_NOTIFICATIONS_MERGE_QUEUE_HOLD_DESKTOP`) to include these notices in
desktop notifications, toasts, sound, and push. The CLI `thegn merge drain`
records the same inbox notices. An unread notice for the same row and state
suppresses a repeat, including after a restart.
Persistence notices can be recorded again after the earlier notice is read.

A stored queue status thegn does not recognise appears as a red hold naming the
raw status and counts as needing human attention; status writers refuse unknown
values.
