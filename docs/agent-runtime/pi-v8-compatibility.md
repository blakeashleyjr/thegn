# Pi runtime compatibility evidence

Status: **partial; portable V8 path unsupported in this worktree**

Issue: [THE-2334](https://linear.app/blakeashley/issue/THE-2334)

Evidence date: 2026-12-12

This record distinguishes repository facts, upstream architecture claims, and
measurements. It is not a production queue activation qualification. This lane
was instructed not to run tests or builds, and no Pi package or isolate host is
installed in the worktree.

## Compatibility matrix

| Harness, mode, substrate                                          | Verdict                             | Evidence in this worktree                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   | Checkpoint, retry, and timer ownership                                                                                                                                                                                                                    |
| ----------------------------------------------------------------- | ----------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Pi agent core in an isolated V8 runtime, Thegn-managed activation | **Unsupported / unqualified**       | `docs/rfcs/agent-execution.md` proposes `advance(checkpoint, event, recorded_inputs)` and named effects. No executable Pi bundle, V8 host, four-binding adapter, durable stand-in queue, or recovery fixture exists here.                                                                                                                                                                                                                                                                                   | The RFC proposes Thegn-owned checkpoint metadata, queue delivery, effect receipts, retries, and timers. These are not implemented or verified. Isolate state would be disposable, but no persisted checkpoint or cross-host resume was exercised.         |
| Stock Pi CLI, headless local launch                               | **Partial / unqualified**           | `crates/thegn-core/src/harness.rs` registers `pi -p {prompt}`, model selection, and `CONTINUE`. `crates/thegn-host/src/daemon/agent_open.rs` tests command resolution. These establish launch shape only. The resolved launch normally uses the configured execution boundary, but `crates/thegn-host/src/agent.rs` permits host execution for local disabled/`none` policy and the explicit run-on-host choice. The CLI sandbox claim therefore depends on the selected local policy and is not universal. | Pi owns its native process and session behavior. The inspected Thegn resolver proves launch construction, not checkpoint format, retry ownership, timer ownership, or cross-host resume. Those are unknown for this Thegn integration.                    |
| Pi Durable inside a Rivet Actor                                   | **Partial / unqualified for Thegn** | Upstream [Pi Durable](https://rivet.dev/ecosystem/pi-durable/) and [Rivet durability](https://rivet.dev/docs/actors/agents/durability/) describe durable actor-backed execution. This worktree has no Thegn adapter or delivery proof.                                                                                                                                                                                                                                                                      | Rivet Actor storage owns Pi Durable's internal state and wake behavior in that deployment. Thegn may own an external task receipt only through an adapter that defines retry and deduplication ownership. This mapping is not implemented or tested here. |

## Runtime details and measurements

| Evidence                                                                      | Result                                                                                                                                                                                                                                                         |
| ----------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Host Node runtime available in this environment                               | Node.js `v24.22.3`; V8 `13.6.233.17-node.63`; Linux x64, captured with `node -p 'JSON.stringify({node:process.version,v8:process.versions.v8,platform:process.platform,arch:process.arch})'`. This is the host Node runtime, not an isolated-vm qualification. |
| Actual Pi core package and version                                            | Not captured. No Pi package is installed or bundled in this worktree.                                                                                                                                                                                          |
| Isolate runtime package and version                                           | Not captured. No V8 isolate host is installed or bundled in this worktree.                                                                                                                                                                                     |
| Required Pi imports and cold-entry time                                       | Not captured; there is no isolate entry point to import or time.                                                                                                                                                                                               |
| RSS and process lifetime                                                      | Not captured.                                                                                                                                                                                                                                                  |
| Denial of ungranted filesystem, network, and extension access                 | Not checked. No fixture or capability boundary exists to exercise these denials.                                                                                                                                                                               |
| Persisted wait, isolate termination, fresh host, duplicate receipt, one reply | Not checked. No activation reducer or stand-in queue fixture exists.                                                                                                                                                                                           |

To qualify this row, add and run a fixture that pins the Pi package and isolate
runtime, bundles the Pi core, exposes only Thegn's model, scoped-read,
proposed-edit, and durable-command bindings, and drives the failing-test task
through a stand-in queue. The recovery check must persist a wait, dispose the
first isolate, create a fresh isolate under another host identity from only the
checkpoint and test receipt, deliver that receipt twice, and assert exactly one
reply. Record package and runtime versions, imports, cold entry, peak RSS,
process lifetime, and explicit denied-access results from that run.

## Source boundary

`crates/thegn-core/src/harness.rs` is a registry of external CLI launch
knowledge. `crates/thegn-host/src/daemon/agent_open.rs` resolves a launch
through the configured execution path. Neither is an implementation of a
JavaScript isolate, portable checkpoint format, durable activation queue, or
cross-host receipt protocol.

The stock CLI's effective isolation depends on the selected placement and
local policy. `host_fallback_allowed` in `crates/thegn-host/src/agent.rs`
allows host execution only for local placement when host execution is explicitly
permitted by disabled/`none` sandbox policy or the explicit run-on-host choice.
A command-resolution test does not establish which boundary a live launch
selected or qualify that boundary.

The production queue must not activate the portable V8 path based on this
record. The required executable fixture and runtime measurements remain open.
