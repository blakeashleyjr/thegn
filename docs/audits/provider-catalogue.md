# Provider catalogue: evaluation records

This catalogue records remote execution candidates that have a concrete
provider fit but need evidence before Thegn adopts a provider integration.
Evidence labels distinguish vendor documentation from live verification.

## DigitalOcean Harness Runtime

- **Reviewed:** 2026-12-18; vendor documentation rechecked after the
  2026-11-18 baseline review. No account-backed or live test was run.
- **Priority:** pursue a bounded live evaluation; defer integration.
- **Candidate use:** headless jobs that need arbitrary commands, file and
  directory transfer, or access to a sandbox service, operated through
  `doctl` or the API. The `harness: none` sandbox starts without an agent and
  exposes `exec`, `upload`, `download`, and `port-forward`.
- **Create and execute:** `doctl harness-runtime create --template sandbox`
  creates a no-harness sandbox and waits until it is ready. `exec` runs a
  command in `/workspace` by default and returns output and exit status; calls
  are independent, so working-directory changes do not persist. The API can
  keep stdin open for a running command, but interactive stdin must be enabled
  for the team or requests return `403`, and older sessions created from an
  incompatible template image return `409`. An individual `exec` can be used
  for command jobs, but the interactive stdin feature is not evidence of a
  PTY. See the [interactive stdin
  guide](https://docs.digitalocean.com/products/managed-agents/agent-harness-runtime/how-to/send-exec-stdin/).
- **Transfer and networking:** files and directories move both ways, with a
  maximum size of 50 GiB per file. Port forwarding makes a guest TCP port
  available through an authenticated local tunnel; it is not a public URL.
  Transfers are staged. Confirm behavior and limits for a representative
  worktree archive during qualification.
- **Lifecycle and retained state:** the no-harness guide documents
  `idle_timeout` and `keep_warm` with the same behavior as agent sessions: the
  default idle pause is 15 minutes, `keep_warm` prevents idle pause, and
  `exec` and port-forward activity resets the idle timer. Either activity can
  also resume a paused sandbox. A paused sandbox runs nothing, including
  background commands, so long-running headless jobs need an explicit idle
  policy and deadline; qualify actual account behavior before relying on it.
  The vendor documents checkpoint, fork, and rollback for no-harness sessions.
  Fork and rollback require the Environment Config saved when the sandbox was
  created; config-less inline sessions cannot use them. A fork is an
  independent session and consumes another concurrency slot. Pausing stops
  compute charges but retains session state and holds its slot; removing the
  session releases the slot and removes its snapshots and checkpoints. A
  checkpoint can also be deleted while keeping the session. Snapshot and
  checkpoint storage costs $0.05/GiB-month and continues accruing while
  paused, including at zero balance. The Environment Config survives session
  removal, and each fork requires its own cleanup. An optional persistent
  workspace also survives removal and must be deleted separately. Verify
  destruction, retained resources, and billing settlement during
  qualification. See the [Run a Sandbox
  guide](https://docs.digitalocean.com/products/managed-agents/agent-harness-runtime/how-to/run-sandbox/),
  [Agent Adapters](https://docs.digitalocean.com/products/managed-agents/agent-harness-runtime/concepts/agent-adapters/#sandboxes-without-a-harness),
  [checkpoint, fork, and rollback guide](https://docs.digitalocean.com/products/managed-agents/agent-harness-runtime/how-to/checkpoint-fork-rollback-sessions/),
  [pricing](https://docs.digitalocean.com/products/managed-agents/agent-harness-runtime/details/pricing/#snapshots-and-checkpoints),
  [session states](https://docs.digitalocean.com/products/managed-agents/agent-harness-runtime/concepts/sessions/#session-states),
  [Manage Sessions](https://docs.digitalocean.com/products/managed-agents/agent-harness-runtime/how-to/manage-sessions/),
  and [persistent workspaces](https://docs.digitalocean.com/products/managed-agents/agent-harness-runtime/how-to/use-persistent-workspaces/).
  Creating a sandbox also saves an Environment Config; removing the session
  does not delete that config, so cleanup must account for it.
- **PTY:** not established by the reviewed documentation. `keep_stdin_open`
  allows stdin to be written to a command; the docs do not promise a terminal
  device, terminal resize, or shell reattachment. The terminal attached by
  `doctl harness-runtime launch` is an agent-session interface and does not
  prove a general-purpose PTY for `harness: none`. See the [interactive stdin
  contract](https://docs.digitalocean.com/products/managed-agents/agent-harness-runtime/how-to/send-exec-stdin/).
- **Commercial terms and account controls:** at full allocation, the published
  rates are $0.0535/hour for 1 vCPU / 1 GB and $0.126/hour for 2 vCPU / 4 GB.
  CPU is charged on actual consumption, memory on allocated capacity, and
  session storage separately at $0.05/GiB-month; public egress is
  $0.01/GiB. A funded Agent Droplets subscription balance, promotional credit,
  Inference and Agents balance, or general prepay balance is required to start
  sessions. Usage draws first from the Agent Droplets subscription balance,
  then promotional credits, the Inference and Agents balance, and general
  prepay balance. The subscription alone cannot cap spend; usage continues
  from the other balances, and auto-reload can replenish the Inference and
  Agents balance. A dedicated Inference and Agents balance isolates these
  workloads from other DigitalOcean products, while organization teams share
  the organization's balances; only a standalone team has separate balances.
  Harness Runtime has no per-session or per-product spend limit. When all
  applicable balances are empty, sessions pause at a safe stopping point, but
  retained checkpoints continue to incur storage charges. Thegn would need
  to account for all balances and replenishment, impose a per-job budget and
  deadline, and settle retained storage when stopping; the service does not
  supply a Harness Runtime spend cap. See [How Your Usage Is Paid
  For](https://docs.digitalocean.com/products/managed-agents/agent-harness-runtime/how-to/pay-for-harness-runtime/#how-your-usage-is-paid-for).
- **Evidence and remaining limits:** vendor docs only; no account, sandbox,
  API credential, or `doctl` lifecycle was exercised. Review covered the
  [harness-free sandbox guide](https://docs.digitalocean.com/products/managed-agents/agent-harness-runtime/how-to/run-sandbox/),
  [session concepts](https://docs.digitalocean.com/products/managed-agents/agent-harness-runtime/concepts/sessions/),
  [API reference](https://docs.digitalocean.com/products/managed-agents/agent-harness-runtime/reference/api/harness-runtime/),
  [file transfers](https://docs.digitalocean.com/products/managed-agents/agent-harness-runtime/how-to/transfer-files/),
  [port forwarding](https://docs.digitalocean.com/products/managed-agents/agent-harness-runtime/how-to/forward-ports/),
  [Agent Adapters](https://docs.digitalocean.com/products/managed-agents/agent-harness-runtime/concepts/agent-adapters/),
  [limits](https://docs.digitalocean.com/products/managed-agents/agent-harness-runtime/details/limits/),
  [pricing](https://docs.digitalocean.com/products/managed-agents/agent-harness-runtime/details/pricing/),
  [how balances pay for usage](https://docs.digitalocean.com/products/managed-agents/agent-harness-runtime/how-to/pay-for-harness-runtime/),
  and the [interactive stdin guide](https://docs.digitalocean.com/products/managed-agents/agent-harness-runtime/how-to/send-exec-stdin/).
  Current published limits include up to 100 concurrent sessions per team,
  depending on account tier/history, a 744-hour monthly active-compute cap per
  session, and a 900-second maximum timeout for streaming exec with open stdin.
  Rates and account-specific limits can change.
- **Qualification still needed:** with a funded account, create a tagged
  no-harness session; exercise create, upload/download byte equality, command
  stdout/stderr and non-zero exit status, port forwarding, pause/resume state
  retention, checkpoint, fork, rollback, and removal. Confirm team-level
  interactive stdin enablement and use a template image that supports it;
  record whether a PTY can be allocated and resized and whether a command
  survives client disconnect. Record the effective API scopes and account
  limits, all available balances and auto-reload settings, and whether the
  job budget/deadline stops work as intended. After removal, verify session,
  snapshot, checkpoint, Environment Config, fork, and persistent-workspace
  cleanup and storage settlement. Compare session and storage settlement
  with a Droplet for the target job. All these documented capabilities and
  account-specific outcomes remain subject to live qualification.
- **Decision:** pursue that bounded evaluation only; defer integration and
  any claim of PTY support. The documented execution and transfer surface is a
  credible headless-job fit, but missing PTY evidence, lack of service spend
  limits, and absent live lifecycle and billing results leave key Thegn
  requirements unsettled.

## Jcode Cloud

- **Reviewed:** 2026-12-12; refreshes the evidence date in THE-2314's brief.
- **Candidate use:** harness-linked hosted agent VM sessions.
- **Decision:** **Defer** a native Thegn sandbox provider. Retain Jcode as a
  possible harness integration if Thegn adopts Jcode as an agent harness.
- **Supported use found:** Jcode advertises Jcode Cloud for cloud sessions and
  cloud agent VMs. Its plan page says subscriptions include 50 machine-hours
  each month per $10 of plan value. The Jcode mobile app documents two
  harness-linked cloud workflows: it can wake the account's cloud machine and
  inspect saved state over authenticated, host-key-pinned SSH; it can also
  continue a synced local conversation in a new cloud session. Continuation
  carries over synced visible conversation text only, not files, running
  processes, tools, hidden reasoning, or provider credentials. These are
  concrete app-mediated workflows, not an independently addressable VM
  service.
- **Lifecycle and access:** the mobile app's SSH inspection is a fixed,
  read-only operation, and conversation continuation uses Jcode's account API
  to transfer visible text into a new cloud session. Neither guide documents
  an independently supported third-party contract to lease or address a VM,
  execute arbitrary workloads, or release/tear it down. The current Jcode SDK
  documents local instance launch and session lifecycle; its remote connection
  mode attaches to a user-started Jcode daemon. It does not document leasing
  Jcode Cloud VMs. The mobile guides describe authentication within the Jcode
  app/account workflow, not credentials or an API contract for an independent
  client.
- **Billing:** current pricing lists $10/month, $40 of monthly inference
  credit, and 50 Jcode Cloud machine-hours; every additional $10 of plan
  corresponds to 50 more machine-hours. This differs from the $20 inference
  credit in the initial issue brief. The page documents an adjustable extra
  usage limit for inference, not cloud compute. It gives no standalone
  marginal sandbox-hour price, cloud overage control, or post-quota billing
  rule. A supported third-party overage billing contract is still absent.
- **Evidence and limits:** `vendor docs` only; no account, VM, API, or live
  lifecycle verification was performed. Reviewed sources: [Jcode pricing](https://jcode.sh/pricing),
  [Jcode docs](https://jcode.sh/docs), [Jcode SDK](https://jcode.sh/sdk),
  [Jcode product page](https://jcode.sh/), [Jcode mobile cloud machine guide](https://github.com/1jehuang/jcode-mobile/blob/main/docs/CLOUD_MACHINE.md#inspect-saved-state),
  and [Jcode mobile synced continuation guide](https://github.com/1jehuang/jcode-mobile/blob/main/docs/SYNCED_CONTINUATION.md#continue-a-synced-local-session-in-cloud).
  Pricing and product details can change; recheck before reconsidering.
- **Revisit when:** Jcode publishes a supported external API or provider
  integration that documents independent VM leasing and addressing, arbitrary
  execution, teardown, authentication, and billing after included
  machine-hours. A harness-specific integration can be evaluated separately
  if Jcode becomes a supported Thegn harness.
# Remote sandbox provider catalogue

This catalogue records candidate providers and the evidence that supports their
use. Vendor documentation is source evidence, not a substitute for a live
qualification run.

## Superserve

**Reviewed:** 2026-12-12, vendor documentation. The earlier research note dated
2026-11-18 is superseded by this review. No account-backed or live test was run.

**Candidate use:** headless agent jobs and streamed processes through the CLI or
SDK. The SDK documents commands that stream stdout and stderr and interactive
process sessions with stdin and signals. A dropped `spawn()` connection stops
its process, and reconnecting to the sandbox allows the client to start a new
session. Callback-streamed `run()` also stops its command on disconnect; a
`run()` without callbacks can continue until exit or timeout. This distinction
determines which jobs can survive a dropped client connection. It does not
establish that an interactive process has a terminal allocated to it.

| Area | Evidence and assessment |
| --- | --- |
| CLI lifecycle | The CLI documents sandbox create, list, get, update, pause, resume, and delete. It also documents snapshot create/list/get/rename/delete/wait and `superserve shell`. |
| SDK lifecycle | The SDK documents create/connect, pause/resume/kill, and snapshot creation, listing, rename, deletion, and forks. Pause persists VM memory and disk; resume continues processes. |
| CLI file transfer | The CLI documents `files ls/cat/write/upload/download` and `cp` between the local machine and a sandbox; its quickstart stages a local directory with `superserve cp`. |
| SDK file transfer | The SDK documents text and binary reads/writes plus directory download as ZIP. To upload a directory, pack it into a tar archive, write that archive to the sandbox, and run a command there to extract it. The SDK handles data-plane routing and authentication. |
| Interactive processes | `commands.spawn()` supports stdin writes/close, signals, and streamed output. If its connection drops, the process stops; reconnecting to the sandbox lets the client start a new session, not reattach to the old one. Callback-streamed `commands.run()` also stops its command on disconnect, while `run()` without callbacks continues until exit or timeout. This is documented process streaming, not proof of PTY allocation. |
| Terminal behavior | The CLI documents `shell`, but the reviewed docs do not establish PTY allocation details, resize behavior, or reconnecting to a terminal session. Verify all three independently from streamed stdin before treating this as a terminal provider. |
| Snapshots and forks | A snapshot captures memory and disk; forks start with files, packages, and running processes and are independent. Snapshots survive deletion of their source sandbox and must be deleted separately. Deleting a snapshot leaves existing forks intact, so cleanup must delete forks and snapshots separately. Per the docs, secrets deleted since the snapshot are omitted; attached secrets are restored, but already-running processes retain their old environment and must be restarted to use them. Check cleanup and actual fork behavior in a live run. |
| Credential brokering | Vendor docs describe host-scoped secret substitution: sandbox code receives a stand-in token, and the platform attaches the credential to outbound requests for allowed hosts. Docs describe secret revocation as fail-closed and detaching a secret as effective for an existing process within about a minute. Open authenticated WebSockets are checked periodically and close shortly after secret deletion or when network rules stop allowing the host. Verify rejection of new requests, closure timing for an existing WebSocket, and revocation behavior in a live run before relying on this boundary. |
| Commercial terms | The pricing page currently lists Developer at $20/month including $20 usage; compute at $0.0504/vCPU-hour, memory at $0.0162/GiB-hour, and storage at $0.000108/GiB-hour. Storage applies while templates and retained sandbox diffs remain stored, including while paused. Rates and plan terms can change. |

**Decision:** pursue a bounded, account-backed qualification; defer changing the
community-plugin disposition and defer integration. The docs make Superserve a
credible headless-job and streamed-process candidate, but they do not answer the
terminal contract. The qualification must compare CLI and SDK lifecycle and
file transfer, independently test PTY allocation, resize, and terminal
reconnect, then test fork and snapshot cleanup and credential revocation. Record
the results before changing the plugin disposition.

### Sources reviewed

- [CLI](https://docs.superserve.ai/cli) — command groups, lifecycle and file-transfer commands, `shell`, snapshots, and secrets; the [quickstart](https://docs.superserve.ai/cli#quickstart) copies a local directory with `superserve cp`.
- [Interactive processes](https://docs.superserve.ai/commands/sessions#if-the-connection-drops) — stdin, signals, and `spawn()` process termination on connection drop; reconnecting to the sandbox allows a new session.
- [Stream command output](https://docs.superserve.ai/commands/streaming#if-the-connection-drops) — callback-streamed `run()` stops its command on disconnect, while `run()` without callbacks continues until exit or timeout.
- [Pause, resume, and delete](https://docs.superserve.ai/sandbox/lifecycle) — lifecycle state and persisted process behavior.
- [Read and write files](https://docs.superserve.ai/filesystem/read-write) — binary/text transfer, directory upload by tar/write/extract, and directory download as ZIP.
- [Snapshots and forks](https://docs.superserve.ai/sandbox/snapshots#list-rename-and-delete) — snapshot contents, fork behavior, secret handling, persistence after source deletion, and existing forks surviving snapshot deletion.
- [Secrets](https://docs.superserve.ai/secrets/overview), [binding](https://docs.superserve.ai/secrets/binding#supported-connections), and [audit](https://docs.superserve.ai/secrets/audit) — host scope, detach/revocation behavior, periodic checks of open WebSockets, and audit surface.
- [Pricing](https://www.superserve.ai/pricing/) — plan and usage rates.
# Remote sandbox provider catalogue

Evaluations of remote sandbox services considered for Thegn. Evidence is
labelled by source type and date; documentation review alone does not qualify a
provider for live use.

## boxes.dev

- **Follow-up documentation review:** 2026-12-12 (vendor documentation); the
  original THE-2307 baseline review was 2026-11-18.
- **Priority:** exploratory evaluation.
- **Verdict:** pursue a small interactive integration spike using a
  user-configured API automation; defer a native generic provider. Keep `dvb`
  as a user-operated attach path for developers who already own a boxes.dev
  account and project.
- **Supported use cases and setup:** There are three documented browserless
  execution paths after their initial human setup. An already signed-in
  workstation can run `dvb devboxes create` with a unique idempotency key; it
  creates a box without starting an agent thread. The workstation CLI can then
  list project devboxes, execute commands, transfer files, connect a shell,
  open an editor through `dvb ssh proxy`, and destroy a box. Initial setup is
  installing the CLI, signing in, and selecting a project; this is a
  developer-account path, not an unattended service credential. [CLI setup](https://boxes.dev/help/use-cli)
  · [Agent command reference](https://boxes.dev/help/agent-command-reference).
  A user can create and activate an API automation in the desktop app, then
  give its endpoint and bearer secret to a caller; alternatively, a user can
  authorize a project agent for three hours with `edit-automations` permission
  to create and activate it. Subsequent API calls need no browser, but each
  new-box run starts an agent thread, so this provisions a box only as part of
  starting agent work. [Automation setup](https://boxes.dev/help/create-automation)
  · [Automation API](https://boxes.dev/help/automation-api). A user can also
  connect an outside assistant to the vendor's project-scoped remote MCP
  service, sign in, authorize task control, and select projects. The assistant
  can then start tasks on fresh devboxes without a boxes.dev agent thread
  already being open, but it does not provision an unattached box: each task
  starts a coding-agent thread on the new box. This route requires initial
  user sign-in and project/permission authorization, and its authority follows
  the selected MCP permissions.
  [Outside-assistant connection](https://boxes.dev/help/remote-assistants).
- **Authentication and scope:** documented workstation commands operate on
  signed-in projects and explicitly selected boxes. `dvb-onbox` operates on
  the current machine/project and specifically authorized delegated work. A
  project API automation can be configured by a user in the desktop app and
  then triggered headlessly with its generated bearer secret, or set up by an
  authorized project agent. The secret grants callers the automation's
  project access and usage allowance. Fixed request mode accepts only the
  saved task. Configurable mode lets the caller replace the task and choose
  supported execution settings, so the agent can be directed to use its
  existing access on the box. The automation-created restriction applies to
  `existing_devbox` targets used to start a new thread. With an eligible
  `existing_thread` ID, the same configurable caller can send instructions to
  a user-owned thread in the same project that predates the automation, wake
  its sleeping box, and act with that agent's existing access. Treat the
  credential accordingly before giving it to an unattended service. The
  reviewed docs do not show a general service-account credential for arbitrary
  devbox lifecycle operations. [Automation API](https://boxes.dev/help/automation-api).
- **Stable identity, listing, and deletion:** `dvb devboxes list --project
  <fingerprint> --json` returns each project's `instanceId`; inventory is
  complete in one response. Project inventory does not establish which boxes
  Thegn created. The documented CLI create command requires an idempotency key
  and returns the generated machine name and ID. CLI destroy targets an ID
  within the project; plain destroy only works on a box without threads, and
  destroy-and-archive preserves thread history while deleting. Any Thegn
  provider would need to record ownership before creation and refuse to delete
  boxes absent from its ownership record, as required by [Thegn provider
  ownership rules](../extending/remote-provider.md). The automation API
  returns a `devboxId` after startup reaches `thread_ready`, and permits a new
  thread on an `existing_devbox` only when the automation created that box.
  The docs do not establish that API `devboxId` is interchangeable with CLI
  `instanceId`; verify that mapping before using CLI inventory or destroy for
  an automation-created box. For the recommended automation spike, the first
  run's cleanup setting governs retention; automatic cleanup keeps the box
  once another thread has started on it. The API status endpoint reports
  launch progress only. Listing is documented through the signed-in CLI, not
  the API automation credential. Keep user-owned attach targets outside
  Thegn's deletion scope. [Agent command reference](https://boxes.dev/help/agent-command-reference)
  · [Automation API](https://boxes.dev/help/automation-api).
- **SSH and transfer:** vendor CLI help documents `dvb connect`, `dvb cp`,
  `dvb ide`, and `dvb ssh proxy`; the SSH proxy handles the editor connection.
  The reviewed docs do not specify a stable raw SSH endpoint, proxy protocol,
  or machine-readable credential contract that Thegn could use directly.
- **Commercial terms:** the vendor pricing page lists a standard 4 vCPU / 8
  GiB / 100 GB box, a free trial with 20 box-hours, Starter at $19 per user
  per month with 50 box-hours, $0.40 per additional standard box-hour, and
  sleeping boxes as free. Prices and plan allowances can change; re-check
  before implementation or purchase.
- **Evidence and remaining limits:** vendor documentation reviewed on
  2026-12-12: [Agent command reference](https://boxes.dev/help/agent-command-reference)
  for identity, project scope, create/list/exec/destroy and idempotency;
  [Trigger an automation through the API](https://boxes.dev/help/automation-api)
  for bearer-secret scope, existing-thread access, headless trigger, returned
  `devboxId`, status, cleanup and automation-owned target restriction;
  [Create an automation](https://boxes.dev/help/create-automation) for user
  setup and temporary agent permission; [Outside-assistant connection](https://boxes.dev/help/remote-assistants)
  for MCP sign-in, selected projects and task control;
  [Install and use the CLI](https://boxes.dev/help/use-cli) for sign-in,
  connect, file transfer and SSH proxy; [Pricing](https://boxes.dev/#pricing)
  for resources and commercial terms. No service credential was tested, no
  account was provisioned, and the SSH proxy was not exercised. A spike still
  needs to establish whether the API-triggered box can be attached as a useful
  Thegn interactive worktree, and how ownership, cleanup, listing and SSH
  proxying behave end to end. Do not treat these documentation findings as
  verified live-provider behavior.
# Remote provider candidate catalogue

This catalogue records adoption decisions for remote compute candidates that
do not yet have a Thegn provider integration. Vendor statements are marked as
documentation evidence; no live account or service behavior is implied unless
the entry says it was exercised.

| Candidate | Candidate use | Decision | Evidence |
| --- | --- | --- | --- |
| [Tesser](#tesser) | Worktree build/test jobs; CLI and sync | Pursue headless build/test qualification; defer remote agent editing until safe round-trip behavior is demonstrated | Vendor docs reviewed 2026-11-18 per THE-2308 brief; current docs rechecked 2026-12-12; Thegn source reviewed |

## Tesser

### Candidate and decision

Tesser provides a Linux box per worktree, command execution, SSH, file sync,
box inventory and removal. Pursue a controlled qualification for headless
build/test jobs. Defer using it as a remote agent authoring environment until a
round-trip test proves that remote edits can be recovered without losing
concurrent local edits. Reopen the editing decision after the conflict case
below passes. This catalogue entry does not add a runtime provider.

### Supported use cases from vendor documentation

- **Headless worktree jobs:** a workbench runs tests, builds and one-off
  commands; `tesser exec` syncs first, streams command output and returns the
  remote exit code. A separate `tesser sync` uploads without running a
  command. To avoid the implicit upload in `exec`, Tesser documents
  `tesser ssh <box> -- <argv>` for a command in the existing box checkout
  without syncing first.
- **Result retrieval:** `tesser pull <box> <paths...>` copies selected paths
  from `~/workspace` back to the same paths in the local worktree. A locally
  newer file is kept and named; `--force` replaces it. Files outside the
  worktree can be copied with rsync over `tesser ssh`.
- **Box ownership and lifecycle:** each worktree has separate workbench and
  service boxes. A headless qualification should capture the explicit ID
  printed by `tesser make`, then cross-check that ID with `tesser status
  <box_id>` and `tesser ls --json`, including the listed worktree association.
  Carry that same ID through `sync`, `ssh`, artifact retrieval and `rm`.
  A bare `tesser status` describes the current worktree's box association;
  that association alone does not prove which job owns the box. Likewise,
  `ssh` with a service name can address the org's shared instance, so the
  qualification should use the captured ID. Cleanup must confirm that the
  second worktree's box remains present and unchanged. The documented timer
  removes a sleeping workbench after 16 hours asleep, so delayed retrieval can
  lose its disk without an explicit `rm`. Sleep is free, and usage is billed
  while awake.
- **Code path:** worktree files and Git history travel directly from laptop to
  box over SSH. The vendor also documents that the control plane receives
  committed service manifest text, values supplied with `tesser env set`, and
  limited dev-server output and status events. `tesser env push` is a separate
  route that sends ignored env files to a box over SSH. The control-plane data
  flow therefore includes service configuration and potentially secret values;
  it is broader than metadata-only. Gitignored paths are skipped by ordinary
  sync unless named through the manifest's environment file mechanisms.

### Local edit → remote edit → second sync → retrieval

The documented behavior supports separate upload, execution and retrieval
commands, but does not establish safe concurrent editing. In a disposable
worktree, make a local edit to one tracked file and upload it with `tesser sync
<box_id>`. Edit that file remotely through `tesser ssh <box_id>`, then run a
second `tesser sync <box_id>` while the local edit is still present. Tesser
says the next sync overwrites the box copy, so the second upload can destroy
the intervening remote edit. Retrieve with `tesser pull <box_id> <path>` and
record which version remains. These are documented outcomes; the live
qualification remains open.

For recovery, before uploading again, copy the remote version over SSH to a
separate local path, for example:

```sh
rsync -a -e 'tesser ssh' <box_id>:~/workspace/<path> <recovery-path>
```

Compare that copy with the local file, then reconcile both versions before the
next upload. An in-place `tesser pull` is not a safe substitute: it copies to
the same local path, keeps and names a file that is newer locally, and
`--force` replaces that newer local file with the box copy. Thus the remote
edit can be skipped when the local copy is newer, or the local edit can be
replaced when the remote copy is newer. The CLI also says pull deletes nothing
locally, so remote deletions do not propagate.

The qualification should use one tracked file and one generated artifact.
Record both copies after retrieval, the comparison and reconciliation, how
conflicts are reported, whether deleted paths are handled, and whether an
interrupted pull or sync leaves recoverable data. Until this is run, file
round-tripping remains **still unverified**. If it fails or cannot be made
deterministic, qualify Tesser only for headless builds/tests where Thegn
uploads the source and retrieves command results or explicit artifacts.

### Thegn fit and remaining limits

- Thegn's current `thegn env pull` retrieves commits from supported provider
  sandboxes; it is not a Tesser adapter and does not pull arbitrary changed
  paths. See `crates/thegn-host/src/cmd/env.rs` and
  `crates/thegn-host/src/provider_git.rs`.
- Thegn's remote OCI worktree sync is a different path. Its refresh records
  the prior remote tree and refuses to refresh when remote tracked or
  untracked changes differ, retaining the checkout for reconciliation. The
  regression case is `refresh_refuses_new_remote_edit_and_untracked_file_since_last_sync`
  in `crates/thegn-host/src/remote_sync.rs`. This protection is not evidence
  that Tesser's sync has the same guard.
- Tesser CLI features make upload separable from a later remote command
  (`sync`, then SSH command), and provide a path pull. Thegn has no Tesser
  provider kind or Tesser-specific worktree-to-box identity/ownership mapping
  in the current source. A provider would need to bind only boxes it created,
  resolve the matching worktree box reliably, and refuse destructive cleanup
  when ownership is uncertain.
- `tesser rm` deletes the box disk. Cleanup must follow successful result
  retrieval and apply only to a box Thegn can prove it owns. No cost cap or
  idle billing measurement was verified live.

### Commercial terms and evidence

The issue brief supplied a 2026-11-18 documentation review and quoted Hobby at
$0/month with $5 initial credit, managed small at $0.045/hour (1 vCPU, 4 GB),
and standard at $0.08/hour (2 vCPU, 8 GB), billed per second while awake.
On 2026-12-12 the public pricing page still listed $5 free credit and those
managed small and standard rates, with usage billed per second while awake and
free while asleep. The page now calls the $0/month tier **Free** and lists a
separate BYO compute rate of $0.01/vCPU/hour; confirm current plan names and
account-specific terms before any purchase decision.

Evidence reviewed:

- Vendor [Boxes](https://tesser.sh/docs/boxes) and
  [CLI reference](https://tesser.sh/docs/cli-reference), including `sync`,
  `pull`, `exec`, `ssh`, `status`, `ls` and `rm` behavior, checked 2026-12-12.
- Vendor [Security and data flow](https://tesser.sh/docs/where-your-code-goes),
  checked 2026-12-12.
- Vendor [Pricing](https://tesser.sh/pricing), checked 2026-12-12.
- Thegn source paths listed above and user-facing lifecycle notes in
  `docs/help/remote-offload.md`, reviewed 2026-12-12.
- No live Tesser account, box, transfer, build, remote edit, pull, inventory
  lookup or deletion was exercised for this decision.
