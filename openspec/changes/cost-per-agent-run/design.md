# Design

## Accounting model

An agent run is the accounting unit. The host assigns it a stable opaque
`run_id` at launch and carries that identity to the model proxy and run
completion path. The host-authenticated run attribution is bound to the
host-issued caller scope (agent, worktree, and workspace); a caller cannot
select or change its run identity independently of that scope. A run belongs
to one worktree and may include requests served by multiple model backends and
compute providers. Run, worktree, provider, and global rollups are projections
of the same immutable, metadata-only cost events; a retry or replay must not
count one provider event twice.

Proxy usage is accounted against the authenticated run identity. Direct-
provider and harness-only runs use attributable harness usage when available,
including token categories and measured or price-book-estimated model cost.
If usage is unavailable or incomplete, the missing dimensions remain unknown;
they are not inferred as zero. Harness records that correspond to proxy calls
must reconcile against the authenticated proxy request identity and never
duplicate those calls.

Model accounting keeps separate dimensions:

- **Metered model cost** records proxy provider-reported cost where available,
  otherwise the existing price-book estimate, with source and confidence
  retained per event. Unknown cost remains unknown and is never silently
  recorded as zero.
- **Token usage** records input, output, and cache token counts from the proxy
  receipt. A harness usage report may fill missing fields, but must reconcile
  against a proxy request identity so it cannot double-count the same call.
- **Subscription-equivalent value** applies the selected model's reference
  metered price to tokens served on a subscription lane. It is displayed as an
  estimate of equivalent value, not provider spend. It is excluded from
  monetary spend caps; token caps may still count those tokens.

Compute events use a run-attributable provider usage source or an explicitly
estimated allocation based on the provider's reported usage or its configured
or published rate already used by fleet cost accounting. Only intervals in which
the run is actively executing in the remote environment accrue run-attributed
compute. Paused, queued, and idle intervals show $0 run-attributed compute.
Actual provider spend for a still-running idle environment remains in the
existing fleet/provider report and must not be described as free provider
usage. Account-wide readings that include unrelated hosts or workloads are
never treated as measured usage for each active run. If a source cannot
separate unrelated usage, the run amount is unknown unless a documented
allocation model can separate it; any such allocation is labeled estimated.
When a separated account total covers overlapping runs but lacks per-run
measurements, an explicit allocation model may divide it by each run's active
compute-time and must not duplicate the same amount. The event source,
interval, rate, and estimate status are retained so a partial or delayed
provider reading is visible as a lower bound, estimate, or unknown.

## Budgets and enforcement

Budgets are independently configurable for an agent run, worktree, and
provider. Each configured cap names its metric (tokens, metered model USD,
compute USD, or combined metered USD), and each applicable scope is evaluated
before admitting work, as usage accrues, and after settling usage. Run caps
cover that run's lifetime; worktree and provider caps use the existing
rolling-window model proxy budget semantics. A request or job is admitted
only if all applicable caps and kill switches allow it. An absent or
incompatible authenticated run attribution is rejected before run budget
evaluation or upstream dispatch. A direct-provider launch with a configured
hard cap is admitted only when its harness path can provide the attribution,
usage bounds, and control needed to enforce that cap; otherwise launch is
refused and the reason is surfaced. Warn-only operation may proceed with
unavailable usage marked unknown.

At 80% of a cap, the host emits one notification for that scope/window/cap;
recovery below the threshold rearms the warning. At 100%, the default remains
warn-only. Once configured, the selected hard-cap action is mandatory:
`pause_run` pauses the affected run at its next safe run-control boundary and
blocks further work admission for it; `refuse_remote_jobs` refuses each new
remote-job admission governed by the capped scope while allowing already
admitted jobs to continue. The latter action does not terminate existing jobs
or pause their owning runs. Model requests remain subject to their own
applicable model budgets. Settlement records are committed before
notifications or external report delivery, and delivery failure cannot change
a completed run's outcome.

Concurrent work must reserve a conservative amount before dispatch, then
settle against the final receipt. In-flight token and model usage and
run-attributable compute are periodically accrued and evaluated so a long
running operation can cross warning or hard thresholds before final
settlement. Reservations are scoped and idempotent, are released on dispatch
failure, and prevent parallel requests from crossing a hard cap due to a
read-then-write race. A time-based remote job reserves its configured maximum
runtime at the applicable rate, or renews a bounded reservation before its
current reservation expires; if the maximum exposure cannot be bounded or
renewed, it is not admitted or renewed under a hard USD cap. Unknown prices do
not satisfy a USD hard cap: when a hard USD cap applies, work whose maximum
exposure cannot be bounded is refused; warn-only budgets can proceed with an
unknown marker.

## Persistence and boundaries

The model-proxy request row currently has agent/worktree/workspace identity but
no run identity. Add the run attribution through a versioned, host-authenticated
host-to-proxy launch/request contract bound to the caller scope, and a new
run-cost ledger; do not infer a run from a worktree path or merge multiple runs
sharing a worktree. Reject absent or incompatible run attribution before
budget evaluation or provider dispatch on run-accounted proxy requests. Keep
the ledger and budget adapter synchronous and substrate-free in core, with
SQLite work off the UI event loop. Provider polling, proxy reads, rollups, and
forge writes run on existing background/service paths and wake the UI only
when a visible notification or snapshot changes.

Compute attribution consumes the provider's active interval and existing
Sprites/Vercel pricing or usage seams. It does not alter the provider's own
fleet billing rules, fleet budget admission, resource lifecycle, or
idle-expiry deadlines. Preserve the existing compute provider's billing-state
classification as the source of provider cost; run attribution is a separate
allocation over active run intervals.

Run cost summaries contain identifiers, token counts, costs, cost-source
labels, and time intervals only. They never include prompts, completions,
transcripts, tool arguments, credentials, or raw provider responses. A linked
issue or PR receives a stable, replaceable summary keyed by run identity; do
not post one comment per event. If the tracker or forge lacks an idempotent
update operation, the implementation must establish a safe marker/deduplication
strategy before enabling automatic publication.

## Surfaces and event loop

The first surface is a completed-run cost summary and a run/worktree/provider
breakdown in the existing usage/cost surfaces. The 80% warning uses the
existing notification path. Hydration and cost aggregation stay off-loop;
the host delivers a compact snapshot through the existing waker path. No new
render damage channel is required beyond the notification and usage surfaces'
normal updates. If a new interactive surface is selected during
implementation, it must name its `panel:*` or `zone:*` help context and update
the matching `docs/help/` page.

## Storage and configuration

This requires additive durable run identity, cost-event, reservation, and
budget state. The implementation must use the next database migration assigned
at integration time and bump `user_version` once for the integrating wave; this
design does not reserve a literal schema version. New configuration must have
explicit disabled-by-default enforcement, validation, examples, and config
ratchet coverage. Warning-only budgets can be enabled independently of hard
actions.

## Delivery slices

1. Define run identity propagation, proxy/harness usage reconciliation, event
   provenance, and idempotent ledger settlement.
2. Attribute Sprites/Vercel active compute intervals and expose separate
   measured/estimated/unknown run cost, preserving fleet billing semantics.
3. Add run/worktree/provider budget configuration, reservations, 80% warning
   dedupe, and 100% pause/refuse actions.
4. Add usage surfaces and completed-run summaries, with notification delivery
   and safe issue/PR publication.
5. Add regression coverage, help/config documentation, migration compatibility
   checks, and merge-gate evidence.

## Decisions carried into implementation

- Subscription-equivalent value is informational and not charged to monetary
  budgets; its tokens remain eligible for token caps.
- Idle is free only in the per-run compute allocation. Provider billing remains
  authoritative and may continue during environment idle time.
- Budget notifications and external publication are downstream of durable
  settlement and never run on the UI event loop.
- A 100% action is opt-in. The default does not pause an agent or reject remote
  work.

## Open questions

- Which run lifecycle event is authoritative for active compute intervals when
  harness activity and remote-provider state disagree?
- Which existing forge/tracker write seam supports a stable update key for one
  run summary across comment edits, issue changes, and PR creation?
- Which model price book and cache-token pricing rules produce the
  subscription-equivalent estimate, and how should missing reference prices be
  displayed?
- Should provider caps mean a specific provider account or provider kind by
  default? Configuration must make the chosen identity explicit before
  enforcement ships.
