# Design — cloud workers core and service contract

## Core and provider boundary

`thegn_core::worker` owns pure request, capability, result, and lifecycle
values. Provider adapters own network, process, persistence, and billing I/O.
`thegn_svc::worker::WorkerProvider` defines the async service boundary over
those Workers 1 core types. It exposes capability and billing-class queries,
preflight, spawn, status, cursor-based events, send, interrupt, approve, cancel,
collect, inventory, and archive. Operations return boxed `Send` futures so a
caller can await provider I/O without adding a runtime dependency to core.
Adapters MUST never block the host event loop. Unsupported operations return a
typed service error naming the refused verb, and retry hints remain typed.

Each operation is checked against its `WorkerCaps` bit before dispatch.
`SPAWN`, `STATUS`, `CANCEL`, `RESULTS`, `SEND_MESSAGE`, `BUNDLE_INPUT`, and
`BRANCH_OUTPUT` are independent capabilities; one does not imply another. In
particular, Claude Cloud advertises message sending, bundle input, and branch
output independently. The scripted fake's service registration follows the
resolved release channel: dev admits it, stable refuses it unless a test
explicitly injects the registration.

`WorkerSpec` is the validated spawn request. `model`, `effort`, and `budget_usd`
are per-spawn overrides; managed-agent defaults resolve per-spawn, then per-env,
then global. `bundle_ref` requests bundle input and `output_branch` requests a
branch result. `WorkerEvent` carries normalized state changes, output, approval
requests with their request IDs, and artifacts. A `ResultArtifact` is a
value-only name/media-type/URI reference. The provider adapter owns staging and
URI authorization.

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
provider issues. This change adds no event-loop work, render damage path, or
SQLite schema. Polling and all adapter I/O stay outside core and return through
existing service boundaries.

## Home Manager

`[workers]` is intentionally omitted from dedicated Home Manager options in
this change. The Home Manager module exposes only its explicit option subset;
the generated configuration schema remains authoritative for direct config
files. Adding Home Manager controls would require a separate option and drift
ratchet change rather than silently declaring these settings supported.
