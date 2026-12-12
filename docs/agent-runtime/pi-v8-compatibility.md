# Pi runtime compatibility evidence

Status: **partial; no runtime qualification performed**  
Issue: [THE-2334](https://linear.app/blakeashley/issue/THE-2334)  
Evidence date: 2026-12-12

This record separates repository facts and upstream architecture claims from
runtime evidence. It is not a pass for production queue activation. The
qualification requested by THE-2334 requires a disposable runtime run; this
lane was instructed not to build or run tests, so no package was installed or
executed and no runtime measurements are claimed.

## Compatibility matrix

| Harness and mode | Verdict | Evidence in this worktree | State and ownership |
| --- | --- | --- | --- |
| Pi core in a V8 isolate with Thegn bindings | **Partial / unqualified** | The agent execution RFC defines an `advance(checkpoint, event, recorded_inputs)` activation shape and calls for deterministic model, workspace, edit-proposal and command effects. No Pi core package, V8 isolate host, reducer, binding implementation, or compatibility fixture existed in the source paths inspected. | Proposed Thegn-managed path: Thegn owns activation/checkpoint metadata, queue delivery, effect receipts, retries and timers; the isolate computes one bounded activation and returns checkpoint/effects/wait/reply. The four bindings and ownership boundary remain unimplemented and unmeasured. |
| Stock Pi CLI | **Partial / unqualified** | `thegn_core::harness::Pi` in `crates/thegn-core/src/harness.rs` registers `pi`, builds `pi -p {prompt}`, selects models with `--model {model}`, and advertises `CONTINUE`. Existing resolver tests in `crates/thegn-host/src/daemon/agent_open.rs` pin the headless and continue command shapes. These are launch-shape checks, not a runtime qualification. | Pi CLI owns its process, native conversation and model/tool loop; Thegn resolves and sandbox-wraps its process launch. No cold-entry, RSS, process lifetime, access-denial, checkpoint or cross-host-resume evidence was captured. |
| Actor-backed Pi Durable | **Partial / unqualified for Thegn** | Upstream Rivet documentation describes a Pi Durable harness in a Rivet Actor, with conversation/tool steps in the Actor's SQLite database, sleeping while idle or waiting, and resuming saved work on wake. See [Pi Durable](https://rivet.dev/ecosystem/pi-durable/) and [Rivet durability](https://rivet.dev/docs/actors/agents/durability/). | In the documented Rivet deployment, the Actor owns Pi Durable's internal checkpoint, retry state and scheduled wake for retry/poll waits. Thegn can own an external test/task queue and receipts only through an explicit adapter contract. This worktree has no such adapter or cross-host delivery proof. |

## Requested measurements and checks

| Evidence | Result |
| --- | --- |
| Exact Pi core / Pi Durable package versions | Not captured; no package was installed or executed. |
| V8 runtime and isolate version | Not captured; no V8 host is present in the inspected repository paths. |
| Required imports and cold entry | Not captured; no isolate entry point exists in the inspected paths. |
| RSS and process lifetime | Not captured. |
| Denial of ungranted filesystem, network and extension access | Not tested; the four host bindings and deny boundary are not implemented here. |
| Kill after persisted wait, fresh isolate on another host, duplicate delivery and one reply | Not tested; there is no activation reducer or stand-in queue fixture in this worktree. |

## Implementation boundary

The RFC's proposed reference activation is new work, not a behavior hidden in
the stock harness resolver. `crates/thegn-core/src/harness.rs` is a closed
registry of external CLI launch knowledge, and
`crates/thegn-host/src/daemon/agent_open.rs` resolves that launch through the
ordinary sandbox path. Neither file owns a JavaScript runtime, portable
checkpoint format, durable activation queue, or cross-host receipt protocol.

The production queue must not activate this path based on this record. The
next qualification needs a pinned Pi core package and V8 host, four explicit
scoped bindings (model, file access, proposed edit, durable command), a
deterministic failing-test task, and a durable stand-in queue. It must record
the versions and measurements above, prove denied capabilities, then kill the
first isolate after committing its wait and prove that a fresh isolate on a
different host can receive the same test receipt twice and emit one reply.
