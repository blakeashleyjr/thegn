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
Admission compares the approved profile with the particular failed job's
normalized evidence: repository identity, workflow revision, workflow/job
identity, and effective runner OS/architecture plus every supported
environment/setup mapping must match. A profile approved for another revision
or job is stale even when its recipe digest is otherwise valid. Any required
environment feature without a supported explicit mapping holds admission; it
cannot be omitted from comparison or inferred from the runner default.

## Repair session and attempt ownership

PR-owned repairs preserve the existing `pr_ci_failure` handoff and its
eligibility rules: exactly one live PR-queue row, open PR, enabled queue and
configured agent, unsettled/non-merging row, matching current PR and worktree
head, available row attempt budget, and current cached redacted failure log.
The session uses that row's PR-agent lease and shared attempt budget. A
standalone worktree repair is a separate trusted opt-in in user-owned Thegn
configuration, disabled by default. It may use a worktree-scoped durable lease
only when no live PR row owns the worktree. Multiple live PR rows or another
owner hold either path. Repo workflow data, failure logs, task output and
environment variables supplied by the worker cannot grant this opt-in.

Both ownership paths require a known provider context equal to the context
captured with the current run and cached log before dispatch. Repository,
provider host/project and authenticated account principal must match. The
provider run-attempt identifier alone may be unknown; if it is known, it must
match. Unknown or mismatched provider context, stale cache evidence, stale
head, missing redacted log, changed profile, unavailable cost bounds, or a
competing lease holds before dispatch. Cache freshness follows the CI
inspection contract; stale presentation is never repair evidence.

`off` is the default and records no candidate or dispatch. `suggest` may
present an actionable notification for either eligible ownership path, but
requires a human keypress before admission and revalidates all evidence and
ownership at that point. `auto` may dispatch only under the eligible PR-row
lease, or under the standalone lease when the trusted standalone opt-in is
enabled. The existing PR eligibility checks are unchanged. Standalone
eligibility does not weaken the PR-owned path.

The legacy `pr_ci_failure` task keeps its existing commit-and-push prompt and
behavior for non-repair handoffs. CI fix-until-green uses a distinct
repair-mode prompt/task contract: read only ingest-redacted cached logs, edit
and optionally commit in the leased worktree, request verification only
through the authenticated repair admission channel, do not push, open or
modify a PR, trigger forge CI, or claim that a local reproduction passed the
provider workflow. Enforce this at the process boundary: the worker receives
no forge credentials, inherited git credential helpers are removed, forge
network access is denied to the worker, and push-capable git operations are
blocked there. The repair admission capability is a narrow host IPC request,
not general forge or runner access. A not-started dispatch releases only the
agent admission; it does not erase provider-side setup charges. A proven exit
returns control to the repair orchestrator. A lease loss, unrelated
worktree/head mutation, unverifiable outcome, or failed revalidation
terminates the repair session in a held state without another dispatch.

The initial failed run pins the session's source snapshot and establishes its
per-head budget anchor. Under its exclusive lease, edits and commits produced
by that repair agent advance the snapshot for the next attempt only after the
host verifies the expected parent/current head and captures the new tree
digest. Every verified repair-owned descendant snapshot remains indexed to the
initial anchor and consumes that same aggregate budget; it cannot open a fresh
aggregate by changing the commit SHA. An unexpected head/ref movement or tree
change not attributable to the leased repair invalidates the session; it cannot
silently become a new session with a fresh budget. A profile change also
requires fresh approval and does not erase per-head accounting. A successful
reproduction is tied to the exact advanced snapshot named by its receipt.

The session identity includes worktree, owner, run, failed job, provider
attempt/context, head and approved profile digest. Separately, a durable
aggregate ledger is keyed by repository identity and initial failed-job head
SHA, with durable aliases for verified repair-owned descendant snapshots. It
accounts for all repair sessions on that head lineage, regardless of run ID,
failed job, provider attempt, profile digest or PR/standalone session identity.
This aggregate enforces the configured per-head attempt and compute caps;
session budgets are sublimits and cannot create additional head budget. Duplicate
events reuse their existing reservation. No automatic reset occurs on restart,
new run, new job or profile approval. A trusted user may explicitly renew a
head budget through an audited operation that shows settled spend and
unresolved commitments, adds only a configured bounded tranche, and never
clears prior accounting. Without that operation, exhaustion remains held.

Before every paid runner dispatch, an authenticated, lease-bound host admission
path atomically reserves one attempt and the maximum cost against both session
and aggregate head ledgers. It serializes parallel requests and checks that the
lease is current at reservation and dispatch. A stale or lost lease rejects
the request. The host retains runner credentials and submits only the approved
profile and pinned source. Repair workers have no forge or runner credentials.
Within a repair worker's execution context, every submission route—including
ordinary `thegn job run`, recipes and the cargo shim—must be mediated by the
host repair admission capability or refused; none may fall through to normal
submission, create another reservation or select a different profile. Repair
verification is available only through that authenticated capability, which
applies the same lease, profile, source and budget checks regardless of the
caller path. The capability is not derived from prompt text, failure logs or
worker-controlled environment. Normal non-repair `thegn job run` remains
available under its existing policy.

The provider attempt ledger is authoritative for dispatch, setup, transfer,
execution and cleanup state. The outer repair ledger mirrors its measured or
estimated spend and its still-committed reservation; it releases headroom
only after authoritative reconciliation proves the commitment settled. A
refusal before any provider resource or charge exists costs no runner attempt
spend. If sandbox setup/upload was paid before a not-started refusal, the
attempt is charged and its cap remains committed while cleanup or pricing is
unconfirmed. A successful recipe exit with deletion pending likewise retains
the full reservation. Once cleanup and provider pricing are authoritative,
settle to the provider's measured/estimated total including setup, transfer,
execution and cleanup. Unknown pricing or unconfirmed cleanup keeps the full
cap committed. An indeterminate dispatched attempt remains charged and is
never blindly replayed.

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

Review is an independent configured gate for every current eligible candidate,
whether its CI was already green or became green after repair. The candidate
trigger is eligibility for the merge-queue candidate under the configured
review policy, not completion of a repair session. Review uses a new read-only
candidate-review task contract, not the existing `PrReview` feedback task
that edits, commits and pushes to resolve `{threads}`. The host supplies a
pinned repository, candidate head and diff digest; the reviewer cannot edit
the worktree, commit, push, or publish its own verdict. The host records
structured verdict provenance (task/run identity, policy, repository, head,
diff digest and completion status) and accepts a pass only when that trusted
record is complete and still matches a fresh candidate head/diff check.

Any candidate head or diff change invalidates the verdict and schedules a new
review for the current eligible candidate. The merge queue requires the
structured passing verdict when configured. A forge required check is an
adapter over providers with an explicit check/status write capability; it is
off by default, scoped to the exact repository, ref and head, and reports
unsupported providers without pretending to publish a check. Review output is
evidence, not a merge authorization by itself; normal CI and merge-queue gates
remain in force.

## Security and failure handling

- Only ingest-redacted CI logs enter prompts or the panel.
- The job snapshot and profile are immutable for each attempt; the receipt
  identifies both digests.
- Agent and forge credentials remain on the host. Job environments contain
  only explicitly admitted non-secret values; secrets are out of scope for
  the first profile format.
- Failure logs and all other provider/task text are untrusted data; they cannot
  grant submission authority, authorize a profile, or raise a budget.
- Provider refusal before resource creation or charge has no runner spend. Any
  provider setup, transfer or cleanup commitment remains in both ledgers until
  authoritative settlement, including for not-started recipes and successful
  exits with pending cleanup. A dispatched or indeterminate attempt consumes
  the attempt limit and is never blindly replayed.
- Runner setup failures, unsupported workflow features, unmetered required
  costs, and exhausted caps are infrastructure/policy holds, not code failures
  attributed to the PR.

## Delivery slices

1. Freeze the typed workflow-profile schema, supported subset, trust boundary,
   digest, and fixture vectors.
2. Add durable session and repository/head aggregate ledgers, bounded audited
   renewal, lease-bound host admission, provider-ledger settlement, and the
   approved-profile selected-runner entry point.
3. Connect PR and trusted-opt-in standalone CI failure handoffs to a distinct
   no-push repair task, advancing only verified repair-owned snapshots and
   preserving legacy `pr_ci_failure` behavior.
4. Project session state and actions into the right-panel CI view.
5. Schedule a separate read-only candidate review for each current eligible
   candidate regardless of repair, add the optional merge-queue review gate,
   then provider-specific required-check adapters only where write capability
   is verified.

Each slice has independent fixtures. They cover profile/job mismatch and
unsupported environment holds; both ownership paths under `off`, `suggest`,
and unknown/mismatched provider context; repair-owned multi-attempt snapshot
advancement with no forge mutation; parallel, stale-lease and alternate-path
submission; per-head accounting across changed run/job/profile identities;
paid pre-dispatch and pending-cleanup settlement; and initially green review
plus review invalidation after candidate change. Live provider qualification
and proof of cancellation, indeterminate recovery, and budget settlement are
release gates before enabling automatic mode.
