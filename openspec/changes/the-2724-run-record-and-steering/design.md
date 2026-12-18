# Design

## Run identity and lifecycle

Every agent session launched by thegn receives a unique run ID before the
process starts. The ID is bound to the session, owning worktree and launch
source (interactive pane, headless `agent run`, or tracked dispatch) and is
carried in the managed agent environment. Existing dispatch identity remains
an optional link; a dispatch is not itself the run identity. A run stays
addressable after its pane closes and survives daemon restart.

THE-2714's Claude, Codex and pi lifecycle reports provide useful state
transitions but do not cover every harness or every step. Extend the managed
hook/event channel to attach reports to the exact run ID, and record host-known
events such as launch, exit, notification, command/test observations, and
diff snapshots with their source and timestamp. Harness events are optional:
the timeline must work with lifecycle-only or no-hook agents, and must label
unknown evidence instead of inferring it from prose. Provider-reported usage
and cost are recorded when available; otherwise the bundle says unavailable.

The current run record is an index, not an unbounded event sink. Bound each
event to 16 KiB, each run to 4,096 event rows and 8 MiB of serialized event
payload (whichever limit is reached first), and cap transcript/diff capture
separately. Reserve one row and 16 KiB within those limits for an overflow
marker. Make every truncation visible in both the panel and exported manifest.
When an active run reaches its ordinary-event budget, stop retaining ordinary
events and emit that bounded overflow marker; continue updating the run's
lifecycle summary so launch and final exit/state evidence remain available.
Store run metadata and event ordering in SQLite; store larger
transcript and bundle payloads in a run-scoped artifact directory under the
existing state root. Use a migration named `migrate_vNEXT` and verification
named `verify_vNEXT_schema`; the integrator assigns the literal schema version
at fold. Retain completed runs for at most 30 days and at most the 100 most
recent completed runs, whichever limit is reached first; active runs are not
evicted. Retention and cleanup must remove a run's database rows and artifacts
together and must never delete the source worktree.

## Shareable bundle and privacy

Export a versioned, single-file archive with a machine-readable manifest and
separate transcript, timeline, observed commands/tests, diff, usage/cost and
links sections. Each evidence item records its source and whether it is
complete, truncated, unavailable or unsupported. The manifest identifies the
run, harness, times, worktree-relative paths and starting/final revisions;
it does not require the original absolute worktree path to interpret the
bundle.

Export is an explicit user action. Before writing, apply a conservative
redaction pass to environment-like secrets, credential paths and configured
secret values; never package process environments, credential files, or
ignored files. Show the destination and summarize redactions. If a content
class cannot be safely redacted, omit it and mark it omitted in the manifest.
The local archive can be attached or shared by the user, but thegn performs no
network upload. Import, hosted links and public-share integration are separate
work.

## Focused-worktree timeline

Add a Runs section to the existing right panel for the focused worktree. It
lists recent and active runs, duration, lifecycle state, and the latest known
step. Selecting a run opens its bounded timeline and transcript/evidence
details; unavailable data is shown as such. A live event invalidates panel
data through the existing background-worker/channel path and wakes the host
through `TerminalWaker`. Reads and artifact loading stay off the event loop.

Any visible run-view update damages panel chrome and therefore requests `Full`
rendering, even when a step or lifecycle state changes without changing panel
geometry. `Panes` is reserved for PTY rectangle updates; it does not repaint
right-panel chrome. The ordinary Skip/Panes/Full planning contract is
unchanged. The run view adds no new help context key: it is a section of the
existing worktree panel and is documented on `panel` help.

## Stop, steer and fork

Register stop and steer only for a run that still owns its live session;
register fork when the source worktree still exists at the run's captured
worktree generation and its current state can be captured. A completed run may
therefore remain forkable while its original worktree generation is intact,
but its stop and steer actions are unavailable. A notification exposes the
actions eligible for its linked run, and no actions when the run no longer
resolves. Before performing any side effect, the worker revalidates run ID,
live-session ownership where required, worktree identity and generation. It
revalidates again after steer text entry and immediately before sending the
message. Stop requests termination through the existing host-owned
session/process lifecycle, reports its result, and is safe to repeat. It does
not claim a run stopped until process exit is observed.

Steer opens a text-entry flow and sends the message through an explicit
harness input capability. Harnesses without a supported live-input route
show the action as unavailable with a reason; do not paste into an arbitrary
PTY or queue a message that may arrive in a later unrelated session. The
message is recorded as a user-authored run event.

Fork creates a new linked worktree from the run's current state without
stopping or mutating the original. The initial commit is the run worktree's
current HEAD; the fork also receives its tracked working-tree diff and
non-ignored untracked files captured at request time. Capture uses a bounded
consistency check: fingerprint HEAD, index, tracked-file contents and eligible
untracked-file contents before and after reading the snapshot; retry once if
they differ, then refuse without publishing a fork if they still differ. Do
not claim an atomic snapshot when the source keeps changing. It does not copy
ignored files, credentials or runtime state. If a credential path is tracked
in the source HEAD, refuse before creating/publishing the fork, because
checking out that commit would materialize the credential in the new
worktree. If applying the snapshot would overwrite or conflict with existing
content, fail without changing either worktree. The new worktree receives a
new run only when the user separately launches an agent there.

All process control and git/snapshot work runs off the event loop. Results
return over the existing worker channel and wake the loop; there are no
detached sleepers. The run ID and captured worktree generation fence delayed
results so a stale stop/fork completion cannot update a newer session or
different worktree.

## Help and extension gates

Before implementation, follow `docs/extending/README.md` and the action,
capability, and help-page recipes for palette actions, run-control entry
points, and panel documentation. Keep recording and storage in the appropriate
core/service seams; process and UI ownership remain in the host. No new
external capability is introduced by this design. The panel's existing
`panel:*` help context maps to `docs/help/panel.md`.

## Alternatives considered

- **Reuse dispatch rows as run records** — rejected because interactive runs
  and untracked headless runs also need records, while one dispatch can have
  its own orchestration lifecycle.
- **Keep the bundle only in SQLite** — rejected because transcripts and diffs
  are variable-sized evidence and export should not require a database dump.
- **Treat the PTY as a universal steering channel** — rejected because input
  semantics vary by harness and could target a shell or a later prompt.
- **Fork only the current commit** — rejected because it loses the live
  tracked edits that make a running agent's current state useful.
