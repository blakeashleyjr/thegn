# Add an agent-only worker provider

Agent-only providers accept a task and expose worker operations without
providing a shell, PTY, SSH transport, or port-forward target. Keep provider I/O
in `thegn-svc` or another adapter crate; the shared contract in
`thegn_core::worker` is substrate-free.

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
   and provider selection before dispatch. Resolve provider credentials only
   when calling the adapter; never log or include them in worker requests.
   Treat worker output and summaries as untrusted data. Do not run hooks while
   fetching a result.
7. **Surface integration**: when adding a CLI, control API, or MCP operation,
   follow the [host capability recipe](capability.md). Add a catalog row and
   represent every deliberately unimplemented surface as a documented gap.

## Tests and review

Add unit coverage for each supported operation, capability refusal, request
validation, safe error mapping, lifecycle transitions, and result validation.
Use a shared fake provider for conformance tests so provider adapters prove the
same contract. Do not use live credentials in fixtures.

**Gates**: the core worker model tests; provider conformance tests; the
capability-catalog coverage checks for each exposed surface; and the placement
transport-refusal regression tests.
