# Design — CI fix-until-green

## Existing contracts this extends

The archived THE-114 work already makes failed-job log tails redacted and
available to the PR queue's `pr_ci_failure` handoff. That handoff is owned by
the PR queue and shares its per-row agent-attempt budget. Keep that ownership;
THE-2722 adds remote reproduction and verification to the existing task rather
than introducing a second CI-failure dispatcher.

`thegn job run` currently accepts typed `cargo-build` and `cargo-test` recipes
and runs them only on the selected runner. It snapshots and pins worktree
inputs, uses the Sprites/Vercel attempt ledgers, and returns a bounded receipt
with outcome and cost evidence. Workflow-derived jobs must become typed,
approved recipes before using this path; they must not bypass its admission or
accounting by launching raw commands directly.

## Workflow profile boundary

Create a workflow-profile draft from a supported CI provider's normalized
workflow and failed-job metadata. A draft records the source repository and
revision, workflow/job identity, runner OS/architecture, bounded setup
requirements, and the mapped build/test recipe. The importer recognizes only
declared constructs with a Thegn recipe equivalent. Unsupported `uses:`
actions, dynamic matrices, secrets, services, privileged containers, and
expressions remain explicit unresolved fields; they are never silently
translated to shell.

The user reviews and saves the draft in trusted Thegn configuration before a
profile can execute. The saved profile is versioned and its digest is included
in every run receipt. Repo-authored workflow data can suggest a profile but
cannot grant runner access, raise resource/spend ceilings, supply credentials,
or enable automatic dispatch. Initial support should cover direct `run:` steps
that map to the closed recipe vocabulary; a profile needing behavior the job
contract cannot express is held with a concrete unsupported-feature reason.

## Repair session and attempt ownership

One repair session is keyed by worktree, PR-queue row (when present), CI run
and failed job, provider attempt/context when known, head SHA, and profile
digest. When exactly one live PR-queue row owns the worktree, the session uses
that row's existing agent lease and attempt budget. When no live PR row owns
the worktree, the durable repair-session ledger owns an independent
worktree-scoped lease and attempt budget. Multiple live PR rows, a competing
session, a stale head, changed profile, or missing redacted log holds before
spending an attempt. This keeps the existing single-owner rule while allowing
standalone worktree CI failures to opt into repair.

The admitted agent reads the cached redacted excerpt, edits the owning
worktree, and invokes the typed profile through `thegn job run`. After each
proven failure it may make another repair and invoke another attempt. A pass
means the same profile exits successfully against that attempt's captured
source snapshot; it does not claim that the forge's full workflow passed. No
automatic push or forge rerun follows. A new head or profile starts a distinct,
explicitly admitted session rather than inheriting stale evidence.

The durable session ledger reserves the next attempt and its maximum cost
before dispatch. The provider's existing per-attempt ledger remains the source
of runner execution truth. Before an attempt, the combined repair budget must
have room for the configured maximum reservation. A completed receipt settles
the reservation to measured or provider-estimated cost; unknown cost and
indeterminate execution retain the reservation until reconciled. A budget
cannot be reset by restarting the agent or replaying the failure event.

The cap in this change is a compute cap. Agent-model usage is included only
when the configured model path has authoritative metering; otherwise the UI
labels it unmetered and policy cannot claim an all-in spend ceiling. This
avoids presenting selected-runner spend as total automation cost.

## UI and completion

The right-panel CI section exposes a repair action and session state: waiting
for approval, drafting profile, reproducing, agent working, verifying, passed,
budget/attempt held, or needs human. It presents the profile digest, source
SHA, current attempt, cumulative runner cost and bounded receipt/log links.
Status is projected from durable session and runner records; UI refresh does
not start work or poll providers on the event loop.

## Optional agent review

Review is a separate configured stage after the repair profile passes. It uses
the existing review agent-task kind and a pinned diff/head SHA. The merge queue
may require its structured review verdict before landing. A forge required
check is an adapter over providers with an explicit check/status write
capability; it is off by default, scoped to the exact repository, ref and
head, and reports unsupported providers without pretending to publish a
check. Review output is evidence, not a merge authorization by itself; normal
CI and merge-queue gates remain in force.

## Security and failure handling

- Only ingest-redacted CI logs enter prompts or the panel.
- The job snapshot and profile are immutable for each attempt; the receipt
  identifies both digests.
- Agent and forge credentials remain on the host. Job environments contain
  only explicitly admitted non-secret values; secrets are out of scope for
  the first profile format.
- Provider refusal before dispatch spends no attempt cost. A dispatched or
  indeterminate attempt consumes the attempt limit and keeps its reserved
  spend until reconciliation; it is never blindly replayed.
- Runner setup failures, unsupported workflow features, unmetered required
  costs, and exhausted caps are infrastructure/policy holds, not code failures
  attributed to the PR.

## Delivery slices

1. Freeze the typed workflow-profile schema, supported subset, trust boundary,
   digest, and fixture vectors.
2. Add durable repair-session ownership, attempt reservations, spend settlement,
   and the `thegn job run` profile entry point on selected runners.
3. Connect CI failure handoff and agent iteration to that session, preserving
   PR-queue leases and attempt accounting.
4. Project session state and actions into the right-panel CI view.
5. Add the optional merge-queue review gate, then provider-specific required
   check adapters only where write capability is verified.

Each slice has independent fixtures and ratchets. Live provider qualification
and proof of cancellation, indeterminate recovery, and budget settlement are
release gates before enabling automatic mode.
