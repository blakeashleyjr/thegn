# Design — cloud workers core contract

## Core and provider boundary

`thegn_core::worker` owns pure request, capability, result, and lifecycle
values. Provider adapters own network, process, persistence, and billing I/O.
The object-safe `WorkerProvider` interface returns boxed `Send` futures so a
caller can await provider I/O without adding a runtime dependency to core.
Adapters MUST never block the host event loop.

The trait exposes `capabilities`, `spawn(&WorkerSpec) -> WorkerId`,
`status(&WorkerId) -> WorkerSnapshot`, `cancel(&WorkerId) -> ()`,
`results(&WorkerId) -> Vec<ResultArtifact>`, and
`send_message(&WorkerId, &str) -> ()`. Each operation is checked against its
own `WorkerCaps` bit before dispatch. `SPAWN`, `STATUS`, `CANCEL`, `RESULTS`,
`SEND_MESSAGE`, `BUNDLE_INPUT`, and `BRANCH_OUTPUT` are independent
capabilities; one does not imply another. In particular, Claude Cloud advertises
message sending, bundle input, and branch output independently.

`WorkerSpec` is the validated spawn request. `model`, `effort`, and `budget_usd`
are per-spawn overrides; managed-agent defaults resolve per-spawn, then per-env,
then global. `bundle_ref` requests bundle input and `output_branch` requests a
branch result. `WorkerEvent` carries normalized state changes, output, and
artifacts. A `ResultArtifact` is a value-only name/media-type/URI reference.
The provider adapter owns staging and URI authorization.

## Lifecycle and errors

| Current state | Allowed next states |
| --- | --- |
| `Queued` | `Starting`, `Cancelled`, `Failed` |
| `Starting` | `Running`, `Cancelled`, `Failed` |
| `Running` | `Completed`, `Cancelled`, `Failed` |
| `Completed` | none |
| `Failed` | none |
| `Cancelled` | none |

Illegal transitions return `invalid_transition`; terminal states never reopen.
The stable error codes are `unsupported_capability`, `invalid_request`,
`not_found`, `not_authorized`, `budget_exceeded`, `provider_unavailable`,
`invalid_transition`, and `failed`. Each code has a separate safe human summary.
Provider prose, credentials, and raw secret material are not included in that
summary. Result retrieval returns only the artifacts the adapter has validated;
it does not implicitly mark a worker successful or change its lifecycle state.

## Routing and admission

`[workers]` applies global limits. Metered work requires both
`allow_metered = true` and a positive remaining `metered_daily_usd`; zero keeps
its documented meaning of no metered spend. The `route` value chooses
`included`, `metered`, or `auto`; `auto` prefers eligible included capacity,
then eligible metered capacity. A worker is rejected when active count reaches
`max_active` (zero disables dispatch), or local headroom is below
`min_headroom_pct`. Route and budget policy are evaluated before provider
dispatch. Model, effort, and budget are request preferences, not provider
authority.

Managed Agents is metered. Its effective model, effort, and budget are resolved
from the per-spawn request first, the selected environment second, and global
`[workers]` defaults last. Provider-specific kind registration and adapter
implementation remain in THE-2849 and THE-2852.

## Placement and refusal

`Placement::AgentOnly { provider, environment }` represents an environment
that accepts worker work but has no user shell transport. The shared typed
`transport_refusal()` renders “`<env>` runs cloud workers only; use
`thegn worker spawn --env <env>`”. Shell panes, exec, Jobs, port forwarding,
sync, devcontainer, mise activation, and `connect = "ssh"` must check it before
process, network, or host-fallback setup. This base has `env pull` and
`env sync-retry`; no `env exec` or literal `env sync` subcommand exists. The
existing execution and sync entry points use the same guard, and future verbs
that acquire a placement must call it before effects.

## Channel and event loop

`Feature::CloudWorkers` is Experimental until a provider graduates. Stable
config admission removes `agent-only` envs and surfaces the shared standard
channel-disabled message; dev keeps them. Provider kinds remain owned by their
provider issues. The base change adds no event-loop work or render damage
path. Polling and all adapter I/O stay outside core and return through existing
service boundaries.

## Runtime, ledger and driver (THE-2877)

Amends the statement above: schema v125 adds `cloud_workers` (id, env,
provider, provider ref, worktree, base SHA, state, roster row id, cost,
created/updated) and the append-only `cloud_worker_events` log.

* `thegn_svc::worker::WorkerProvider` is the service-layer contract
  (`preflight`, `spawn`, `status`, `events(since)`, `send`, `interrupt`,
  `approve`, `cancel`, `collect`, `inventory`, `archive`, plus `caps()` and
  `billing_class()`). The small `thegn_core::worker::WorkerProvider` adapter
  trait stays as the lower-level core contract; `WorkerCaps` gained the extra
  capability bits. Unsupported verbs are a typed refusal before any provider call.
* Intent first: the ledger row and its `agent_dispatches` roster row
  (`agent_name` = provider, `task_kind` = `cloud_worker`, `source_key` = worker
  id) are written before the provider create. The worker id is the provider's
  idempotency token. A lost create response is resolved by `inventory`: a
  matching token is bound, a **complete** listing without it fails the intent,
  a partial listing leaves it unresolved. Remote workers with no ledger row are
  reported and never acted on.
* Roster mapping: queued -> `queued`, starting -> `spawning`, running ->
  `running` (`waiting_human` while an approval request is open), completed ->
  `done`, failed -> `failed`, cancelled -> `abandoned`.
* The event log is deduped by provider event id and bounded (1000 per worker);
  approval requests are derived from it, so a reconnect cannot duplicate or
  lose one.
* One driver task per non-terminal worker, on the service runtime with SQLite
  on `spawn_blocking`; exponential backoff, `retry-after` honoured; a restart
  reattaches every non-terminal worker. A completed worker must be collected
  before it is archived.
* `fake-worker` is dev channel only and the reference subject of the
  conformance suite every provider must pass.

## Home Manager

`[workers]` is intentionally omitted from dedicated Home Manager options in
this change. The Home Manager module exposes only its explicit option subset;
the generated configuration schema remains authoritative for direct config
files. Adding Home Manager controls would require a separate option and drift
ratchet change rather than silently declaring these settings supported.
