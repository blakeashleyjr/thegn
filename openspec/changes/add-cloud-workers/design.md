# Design — cloud workers core contract

## Core and provider boundary

`thegn_core::worker` owns pure worker data and lifecycle decisions. Provider
adapters own network, process, persistence, and billing I/O. The contract has
no async methods and introduces no runtime dependency in core. Operations
return typed `WorkerError` values with stable machine codes; provider detail
must not include credentials.

`WorkerCaps` describes the optional operations an adapter supports. A
`WorkerSpec` is the validated request, `WorkerEvent` carries lifecycle
observations, and `ResultArtifact` is a value-only reference/metadata record.
`WorkerState` transitions follow an explicit table; terminal states cannot
transition back to active states. Billing classes distinguish included
capacity from metered work so routing can apply policy before dispatch.

## Placement and refusal

`Placement::AgentOnly { provider }` represents an environment that accepts
agent work but has no user shell transport. `transport_refusal()` returns the
single canonical message used by shell, exec, Jobs, port-forward, sync,
devcontainer, mise activation, and SSH-connect entry points. The guard belongs
at the shared placement boundary when possible; callers must fail before
spawning a process or attempting a network operation.

## Routing and configuration

`[workers]` selects a route and establishes conservative budget constraints.
Metered routing defaults off. `min_headroom_pct` and `max_active` bound local
admission; `metered_daily_usd` bounds daily spend. Model, effort, and budget
defaults are request preferences and do not grant provider authority.

`Feature::CloudWorkers` remains experimental until the first provider
graduates. Stable-channel config admission removes/hides agent-only kinds and
uses the existing standard channel message; no beta terminology is introduced.

## Event loop, rendering, and persistence

This contract changes no render damage channel and adds no event-loop work.
Any adapter polling, network call, or process operation belongs off-loop and
must return through existing service boundaries. No SQLite schema change is
required for the core contract.

## Results from THE-2873

The available issue brief resolves the competing provider shapes as one
`AgentOnly` placement and a capability-bearing worker contract. The linked
Linear epic itself was unavailable in this environment; the interface here
therefore follows the supplied acceptance criteria and keeps provider-specific
operations out of core.
