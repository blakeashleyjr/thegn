# Remote provider catalogue

This catalogue records provider research separately from provider qualification. A vendor-docs
review is evidence for a candidate use case, not proof that the provider has passed Thegn's live
provider or workload conformance checks.

## Maritime Agent Boxes

**Status:** Pursue a live evaluation; defer implementation and supported-provider claims. The
evaluation remains open because no Maritime account or credentials are available in this worktree
environment.

**Candidate use:** Persistent worktree for CLI/SDK-driven agent work. Maritime describes Agent Boxes
as persistent Linux Firecracker micro-VMs with file operations and programmatic command execution.
The files API reports each template's actual volume root; `/data` is the usual root, not a guaranteed
path. Its documentation says idle boxes sleep and wake on commands or file calls, preserving the
persistent volume until deletion. This is a plausible fit for retaining a worktree between agent
invocations, subject to checking the worktree and installed toolchain survive a real sleep/resume
cycle. [Agent Boxes documentation](https://maritime.sh/docs/persistent-sandboxes) ·
[REST API reference](https://maritime.sh/docs/api)

**Commercial terms reviewed 2026-12-12:** The published rate is $1 per month per 2 GB of memory,
awake or asleep, with 5 GB disk included and additional disk at $0.08 per GB-month. Starter is
$20/month and includes $20 in usage credit; it allows five machines awake at once. These are
published terms, not a measured Thegn workload estimate. [Maritime pricing](https://maritime.sh/pricing)

**Documented capabilities and limits:**

- Agent Boxes are described as 2 GB RAM and 5 GB disk by default, with self-serve sizing up to
  8 GB RAM and 100 GB disk. Each file transfer is limited to 100 MB.
- Execution behavior depends on the agent runtime. The current REST reference describes detached
  execution for agents that support it: attached calls default to 60 seconds and detached calls to
  3,600 seconds; timeouts must be finite, and explicit values can exceed 120 seconds. Every accepted
  execution gets an ID, with retrieval and cancellation endpoints. A client disconnect or request
  timeout does not cancel a command; a repeated POST starts a second execution, so a lost submission
  response cannot safely be handled by blindly resubmitting. Older agents support attached
  execution only, capped at 120 seconds, with no execution IDs, retrieval, or cancellation. The
  selected template/runtime has not been tested, so its behavior and recovery path remain unknown.
  Results retain only the last 262,144 characters per stream and can be lost if the VM is replaced.
  [REST API reference](https://maritime.sh/docs/api)
- There are two documented credential paths, with different privileges. The REST API reference
  requires a `deploy`-scope API key for exec submission, retrieval, and cancellation. The end-user
  SDK guide says a short-lived `eu_` token scoped to one agent can use `console` for terminal and
  desktop WebSockets and `POST /exec`; it does not list execution retrieval or cancellation under
  that scope. Therefore delegated submission is documented, while delegated retrieval and
  cancellation are not established for delegated tokens; the documented path for both is the
  broader `deploy` API-key path. The SDK describes revoking all tokens for an end user, but the
  effective revocation behavior has not been exercised. A delegated `files` token opens file list,
  download, upload, write, move, and delete
  routes for that agent. The list API reports the mounted volume root, usually `/data`, but download
  accepts any absolute in-container path. Per-agent token scope therefore does not establish a
  worktree-only read boundary. Verify these scopes and revocation behavior before use in Thegn's
  credential broker. [REST API reference](https://maritime.sh/docs/api) ·
  [End-user token scopes](https://maritime.sh/docs/sdk/end-users)
- The REST `exec` operation is non-interactive. The end-user `console` scope includes terminal and
  desktop WebSockets, but the reviewed docs do not specify terminal resize or reconnect behavior.
  Terminal fidelity is therefore unqualified.
- The API says deleting an agent removes its container and data volume. A read-only copy of recent
  deployment, log, and execution history remains available for seven days, so deleting `/data` does
  not immediately erase all service-side history. Confirm this retention meets Thegn's cleanup and
  credential-removal expectations. [REST API reference](https://maritime.sh/docs/api)

**Live evaluation:** Not performed. On 2026-12-12 the evaluation environment had no `/data` mount
and no Maritime credential variables; `thegn info` also failed because configured stored hosts were
unavailable. No box or dirty worktree was created, and no sleep/wake, interruption/recovery,
credential, deletion/history, terminal resize/reconnect, or attached-exec behavior was observed.
Keep THE-2310 open until a Maritime account is available and a representative headless run can be
made. The partial evidence is this vendor-document review; it does not qualify a provider or settle
the live checks. During that run, place a dirty worktree under the template's reported volume root
(usually `/data`), then record sleep/wake and interruption recovery, actual credential scope and
revocation, deletion and seven-day retained history, terminal resize/reconnect, and the selected
runtime's attached-exec limits and dropped-request recovery. Record the account plan, box size,
template/image, provider host/region if exposed, and observed costs.
