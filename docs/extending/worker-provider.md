# Add an agent-only worker provider

Agent-only providers accept a task and expose worker operations without
providing a shell, PTY, SSH transport, or port-forward target. Keep provider I/O
in `thegn-svc` or another adapter crate; the shared contract in
`thegn_core::worker` is substrate-free. Implement the service adapter trait
`thegn_svc::worker::WorkerProvider`, which uses `PFuture` and `ProviderError`
with service-level request and provider-reference types.

## Implement the service contract

1. **Provider identity and billing**: implement `provider()`, `caps()`, and
   `billing_class()`. Return only the operations the provider supports. The
   runtime checks the advertised capability before calling an operation.
2. **Operations**: implement the required `spawn`, `status`, and `cancel`
   methods, plus the optional methods the adapter advertises: `events`,
   `preflight`, `events`, `send`, `interrupt`, `approve`, `collect`,
   `raise_budget`, `inventory`, `archive`, and `doctor`. Methods return
   `PFuture` with the service contract's result types; use `ProviderError` for
   provider failures. Optional methods default to `ProviderError::Unsupported`.
   Keep blocking I/O off the host event loop.
3. **Spawn identity and recovery**: `spawn` receives a `SpawnRequest` with a
   ledger `worker_id`, `WorkerSpec`, worktree, and base commit. Tag the remote
   create with `SpawnRequest::worker_id`; `inventory()` must return that token
   so recovery can match a create whose response was lost. A spawning provider
   must advertise both `SPAWN` and `INVENTORY`.
4. **Provider references**: provider operations receive the service's
   `ProviderRef`, rather than a core worker id. Keep provider references
   internal, avoid exposing credentials, and do not include raw provider errors
   in user-facing results. Return `WorkerStatus` and `CollectResult` in the
   service contract's shapes.
5. **Capabilities**: use the service `WorkerCaps` bits, including `SPAWN`,
   `STATUS`, `CANCEL`, `RESULTS`, `SEND_MESSAGE`, `BUNDLE_INPUT`,
   `BRANCH_OUTPUT`, `EVENTS`, `INTERRUPT`, `APPROVE`, `INVENTORY`, `ARCHIVE`,
   `EGRESS_CONTROL`, and `RAISE_BUDGET`. A missing bit means the runtime
   refuses the operation without a provider call.
6. **Lifecycle and errors**: keep terminal states terminal and return stable
   `ProviderError` variants. Use the shared worker state model and safe error
   summaries; never substitute provider prose for a safe summary.
7. **Placement and registration**: configure the environment with
   `placement = "agent-only"` and wire the provider into the service provider
   factory. Agent-only environments must not fall back to shell, PTY, SSH, or
   port-forward paths. Update the config kind and worker runtime registration
   together so the configured provider can actually be selected.
8. **Admission and security**: the daemon owns provider selection, billing
   admission, budgets, and active-worker limits. Resolve credentials only
   when calling the adapter; never log or include them in worker requests.
   Treat all worker output as untrusted. Before a worker result advances a
   worktree branch, verify the foreign ref and do not run hooks while fetching
   a result.
9. **Surface integration**: when adding a CLI, control API, or MCP operation,
   follow the [host capability recipe](capability.md). Add a catalog row and
   represent deferred surfaces as documented gaps with an owning issue. A
   surface intentionally excluded by policy must be removed from that
   capability row's surface set; do not record an exclusion as a deferred gap.
   `workers.approve` is human-only through the CLI, HTTP, and inbox, so its
   catalog row excludes MCP.

## Conformance and doctor rows

Pass the shared worker conformance suite before treating the adapter as
integrated. Use `thegn_svc::worker::conformance::{Subject, run_all}`. Implement
`Subject` for a test double backed by the new adapter, then call `run_all` with
a factory that creates a fresh test double for every scenario. The shared fake
is a reference subject; running only its tests does not exercise a new adapter.

The current suite unconditionally spawns and cancels workers, so a provider
without cancellation cannot pass the full suite as written. Other scenarios
are capability-gated. Make the test double implement the remote-side hooks
(`plant_unrecorded`, lost spawn response, inventory completeness, approval,
event replay, capability restriction, completion, and remote state) and use it
to exercise the new adapter's own runtime path.

The suite checks ledger-before-create, idempotent cancellation and archive,
unrecorded-worker refusal, complete versus partial inventory, reconnect
deduplication, typed refusal for unsupported operations, and collect-before-
archive behavior. Adapt the fake API or test server so every case observes the
new provider's requests and state transitions.

Implement `doctor()` with provider-owned credential, reachability, and version
rows that can be checked safely. Keep the check cheap, bounded, and free of
create or other mutating calls; return fixed, redacted details. The shared
doctor report adds ledger, routing, spend, and inventory rows. A check that
cannot be made should remain not checked rather than guessing.

## Live proof and stable graduation

Before graduation, write a provider-specific live proof that uses an owner's
authorized account, records only redacted evidence, and exercises the
capabilities the adapter advertises. For cloud workers, verify real spawn,
completion, and result handling on two separate days; include cancellation,
recovery, or other operations only when the provider advertises them. Keep the
proof reproducible and ensure it never records prompts, transcripts,
credentials, or provider error prose.

Keep the provider experimental and hidden from stable until its conformance
coverage, doctor rows, and required live proof are complete and reviewed. Then
update the capability and billing documentation, the stable-channel gate, and
the provider comparison in the cloud-worker help page together. Do not describe
an unverified operation as supported or claim stable availability before the
gate changes.

## Tests and review

Add unit coverage for each supported operation, capability refusal, request
validation, safe error mapping, lifecycle transitions, and result validation.
Use the provider-specific test double described above so the adapter itself
proves the shared contract. Do not use live credentials in fixtures.

**Gates**: the core worker model tests; provider conformance tests; the
capability-catalog coverage checks for each exposed surface; and the placement
transport-refusal regression tests.
