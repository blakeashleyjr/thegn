# Add an agent-only worker provider

Agent-only providers accept a task and expose worker operations without
providing a shell, PTY, SSH transport, or port-forward target. Keep provider I/O
in `thegn-svc` or another adapter crate; the shared contract in
`thegn_core::worker` is substrate-free. The service adapter implements
`thegn_svc::worker::WorkerProvider`; the core module owns the shared
`WorkerCaps`, `BillingClass`, request and result types, and lifecycle policy.

## Implement the contract

1. **Capabilities**: implement `WorkerProvider::capabilities()` with only the
   operations the provider supports. `WorkerCaps` has independent bits for
   `SPAWN`, `STATUS`, `CANCEL`, `RESULTS`, `SEND_MESSAGE`, `BUNDLE_INPUT`, and
   `BRANCH_OUTPUT`; one bit does not imply another. Check a bit before calling
   the corresponding provider operation and return
   `WorkerError::UnsupportedCapability` when it is absent.
2. **Async operations**: implement `spawn`, `status`, `cancel`, `results`, and
   `send_message` using `WorkerFuture`. The trait returns boxed `Send` futures
   so provider I/O can be awaited outside the host event loop without adding a
   runtime dependency to core. Do not block the event loop.
3. **Requests and results**: validate `WorkerSpec` before dispatch. Treat its
   prompt as task data, and preserve its model, effort, budget, billing class,
   bundle reference, and output branch according to provider support. Return
   `WorkerId`, `WorkerSnapshot`, and `ResultArtifact` values without leaking
   credentials or raw provider errors.
4. **Lifecycle and errors**: use `WorkerState::legal_transitions()` as the
   shared transition policy. Keep terminal states terminal. Map failures to
   the stable `WorkerError` variants and codes; `WorkerError::message()` is the
   safe user-facing summary and must not be replaced with provider prose.
5. **Placement**: register agent-only environments as
   `Placement::AgentOnly`. They may launch worker operations, but shell, PTY,
   SSH, and port-forward paths must return the shared transport refusal before
   starting a process or falling back to the host.
6. **Admission and security**: validate billing, budget, active-worker limits,
   and provider selection before dispatch. Metered dispatch requires both
   config-owned `workers.allow_metered = true` and a budget on that spawn;
   enforce `workers.metered_daily_usd` before dispatch. A caller, including
   MCP or Lead, cannot enable metered work or authorize a budgetless metered
   spawn. Resolve provider credentials only when calling the adapter; never
   log or include them in worker requests. When forwarding transcripts,
   summaries, or PR text to an orchestrator, wrap them in the shared untrusted
   data envelope with `untrusted: true`. Before any worker result advances a
   worktree branch, run the shared foreign-ref verification. Do not run hooks
   while fetching a result.
7. **Surface integration**: when adding a CLI, control API, or MCP operation,
   follow the [host capability recipe](capability.md). Add a catalog row and
   represent deferred surfaces as documented gaps with an owning issue. A
   surface intentionally excluded by policy must be removed from that
   capability row's surface set; do not record an exclusion as a deferred gap.
   `workers.approve` is human-only through the CLI, HTTP, and inbox, so its
   catalog row excludes MCP.

## Conformance and doctor rows

Pass the shared worker conformance suite before treating the adapter as
integrated. It checks supported verbs, capability refusals, lifecycle and
recovery behavior, inventory, collection, and archive rules. A provider may
advertise fewer capabilities than the suite's full fake, but every advertised
capability must have a working operation and every omitted one must be refused
before provider I/O.

Implement `doctor()` with the provider-owned credential, reachability, and
version rows that can be checked safely. Keep the check cheap, bounded, and
free of create or other mutating calls; return fixed, redacted details. The
shared doctor report adds ledger, routing, spend, and inventory rows. A check
that cannot be made should remain not checked rather than guessing.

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
Use a shared fake provider for conformance tests so provider adapters prove the
same contract. Do not use live credentials in fixtures.

**Gates**: the core worker model tests; provider conformance tests; the
capability-catalog coverage checks for each exposed surface; and the placement
transport-refusal regression tests.
