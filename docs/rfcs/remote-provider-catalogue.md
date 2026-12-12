# Remote provider catalogue

This catalogue records provider research separately from provider qualification. A vendor-docs
review is evidence for a candidate use case, not proof that the provider has passed Thegn's live
provider or workload conformance checks.

## Maritime Agent Boxes

**Status:** Pursue a live evaluation; defer implementation and supported-provider claims.

**Candidate use:** Persistent worktree for CLI/SDK-driven agent work. Maritime describes Agent Boxes
as persistent Linux Firecracker micro-VMs with a disk mounted at `/data`, file operations, and
programmatic command execution. Its documentation says idle boxes sleep and wake on commands or
file calls, preserving `/data` until deletion. This is a plausible fit for retaining a worktree
between agent invocations, subject to checking the worktree and installed toolchain survive a real
sleep/resume cycle. [Agent Boxes documentation](https://maritime.sh/docs/persistent-sandboxes)

**Commercial terms reviewed 2026-12-12:** The published rate is $1 per month per 2 GB of memory,
awake or asleep, with 5 GB disk included and additional disk at $0.08 per GB-month. Starter is
$20/month and includes $20 in usage credit; it allows five machines awake at once. These are
published terms, not a measured Thegn workload estimate. [Maritime pricing](https://maritime.sh/pricing)

**Documented capabilities and limits:**

- Agent Boxes are described as 2 GB RAM and 5 GB disk by default, with self-serve sizing up to
  8 GB RAM and 100 GB disk. Each file transfer is limited to 100 MB.
- The REST API and SDK expose file operations and non-interactive command execution. Sleeping boxes
  wake on those operations. The REST API documents attached execution with a 60-second default and
  detached execution with a 3,600-second default. Timeouts must be finite; explicit values can
  exceed 120 seconds, but the docs do not state the maximum accepted timeout. Execution results are
  temporary, retain only the last 262,144 characters per stream, and can be lost if the VM is
  replaced. [REST API reference](https://maritime.sh/docs/api)
- The REST API says `exec` requires a `deploy`-scope key. Scoped `eu_` tokens can grant `files` or
  `console` access to one end user's agent, and project-bound `mk_` keys are limited to project
  front-door and usage routes. The docs do not establish an agent-box-specific key boundary suitable
  for Thegn's provider credential broker; verify the least-privilege flow before use.
  [Authentication and scopes](https://maritime.sh/docs/sdk/authentication) · [End-user tokens](https://maritime.sh/docs/sdk/end-users)
- The REST `exec` operation is non-interactive. The end-user `console` scope includes terminal and
  desktop WebSockets, but the reviewed docs do not specify terminal resize or reconnect behavior.
  Terminal fidelity is therefore unqualified.
- The API says deleting an agent removes its container and data volume. A read-only copy of recent
  deployment, log, and execution history remains available for seven days, so deleting `/data` does
  not immediately erase all service-side history. Confirm this retention meets Thegn's cleanup and
  credential-removal expectations. [REST API reference](https://maritime.sh/docs/api)

**Evidence and remaining checks:** This entry is based on vendor documentation read 2026-12-12;
no account-backed or live Thegn run was performed. Before pursuing an implementation, place a dirty
worktree under `/data` and verify persistence after sleep/wake; interrupt and resume agent work;
confirm the exact provider credential scopes and revocation behavior; verify deletion and the
seven-day history behavior; and test interactive terminal resize, disconnect/reconnect, and long
headless commands against the actual exec timeout behavior. Record the account plan, box size,
template/image, provider host/region if exposed, and observed costs with that evidence.
