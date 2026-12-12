# Beam provider fit and implementation plan

Status: documentation-only spike for THE-3285. No Beam account was configured,
and no provider API was called. Beam documentation and pricing were reviewed on
2026-12-12; rates and SDK behavior can change.

## Findings from Beam's public documentation

- **Product shape.** Beam distinguishes disposable Sandboxes from persistent
  VMs. Sandboxes are containers controlled through process, filesystem,
  networking, and snapshot APIs; use a VM when a durable root disk between
  sessions is required. [Sandbox overview](https://docs.beam.cloud/v2/sandbox/overview)
- **Pods and containers.** The TypeScript reference exposes `Pod.create()` and
  the sandbox guide describes a sandbox as a container. The public docs reviewed
  do not establish that a Pod provides the single interactive sandbox contract
  this integration needs; use Sandbox as the initial unit and treat Pod
  integration as unverified/out of scope. [TypeScript SDK reference](https://docs.beam.cloud/v2/reference/ts-sdk),
  [Sandbox overview](https://docs.beam.cloud/v2/sandbox/overview)
- **Images.** Sandbox configuration accepts an `Image`; the SDK reference
  includes registry, id, Dockerfile, and image-build helpers. Image snapshots
  and memory checkpoints are distinct artifacts and cannot be interchanged.
  [Sandbox configuration](https://docs.beam.cloud/v2/sandbox/configuration),
  [Python SDK reference](https://docs.beam.cloud/v2/reference/py-sdk),
  [Snapshots](https://docs.beam.cloud/v2/sandbox/snapshots)
- **Volumes and files.** The SDK has filesystem read/write and upload/download
  operations. Sandbox-local files disappear when the sandbox ends unless
  captured as an image or written to mounted persistent storage. Volume,
  CloudBucket, and DurableDisk mounts are documented; a durable disk is
  single-writer. [Filesystem operations](https://docs.beam.cloud/v2/sandbox/filesystem),
  [Sandbox configuration](https://docs.beam.cloud/v2/sandbox/configuration)
- **Exec and streams.** `process.exec()` runs literal commands and exposes
  stdout/stderr/log streams, process status, wait, and kill; async operations
  are available. Stdin is uploaded before execution and followed by EOF, so it
  is not an interactive input stream. The docs do not describe PTY allocation.
  [Process management](https://docs.beam.cloud/v2/sandbox/processes)
- **Networking.** Beam documents exposed ports with public HTTPS URLs and
  outbound restrictions by hostname, IP, or CIDR, including runtime updates.
  Exposed URLs are public and do not add application authentication. Whether
  the current Beam rules can exactly implement every thegn egress policy is
  unverified. [Sandbox networking](https://docs.beam.cloud/v2/sandbox/networking)
- **Snapshots and warm reuse.** Filesystem images and live-memory checkpoints
  can initialize later sandboxes. Sandboxes have a TTL (`keep_warm_seconds`);
  `-1` requires explicit termination. The docs do not establish that a stopped
  sandbox can be resumed as the same identity, or the retention/expiry policy
  and restore latency for snapshots. [Snapshots](https://docs.beam.cloud/v2/sandbox/snapshots),
  [Sandbox configuration](https://docs.beam.cloud/v2/sandbox/configuration)
- **Pricing and limits.** The current price page lists 1 vCPU + 1 GiB at
  $0.0063 + $0.00135 per hour for Spot, $0.011 + $0.0055 for Shared, and
  $0.05 + $0.01 for Performance: $0.00765, $0.0165, and $0.06 per hour,
  respectively, before GPU or other charges. Spot can be interrupted; Shared
  documents an 8 vCPU / 16 GiB ceiling; Performance is unshared. The docs say
  persistent storage is not currently billed and show planned $0.0001/GB-hour
  pricing. Account quotas, sandbox maximum runtime, snapshot retention charges,
  and volume limits are not confirmed here. [Beam pricing](https://www.beam.cloud/pricing),
  [Pricing and billing](https://docs.beam.cloud/v2/resources/pricing-and-billing),
  [Sandbox configuration](https://docs.beam.cloud/v2/sandbox/configuration)
- **Credentials.** Beam supports workspace/API tokens for SDK access. Sandboxes
  do not inherit the workspace token. Beam Secrets can bind a placeholder into
  a sandbox and substitute the real secret only in HTTPS requests to approved
  hosts; explicitly binding `BEAM_TOKEN` is documented as plaintext opt-in.
  Recommend `model_credentials = "none"` initially. [Installation](https://docs.beam.cloud/v2/getting-started/installation),
  [Sandbox configuration](https://docs.beam.cloud/v2/sandbox/configuration)
- **Transport.** Beam documents Python (`beam-client`) and TypeScript
  (`@beamcloud/beam-js`) SDKs. The reviewed sandbox docs do not specify a
  supported public raw HTTP or WebSocket control API for Rust. A separate Tasks
  REST API exists, but the docs describe task status/cancellation, not Sandbox
  lifecycle; do not assume it can control sandboxes. Direct Rust transport is
  therefore unverified. [Installation](https://docs.beam.cloud/v2/getting-started/installation),
  [Python SDK reference](https://docs.beam.cloud/v2/reference/py-sdk),
  [TypeScript SDK reference](https://docs.beam.cloud/v2/reference/ts-sdk),
  [Task API](https://docs.beam.cloud/v2/reference/api-docs/tasks/tasks-status)

## Fit against the thegn provider contract

Local reference points: `RemoteProvider` and the optional provider traits in
`crates/thegn-svc/src/provider.rs`; provider-specific behavior in
`crates/thegn-svc/src/sprites/` and `crates/thegn-svc/src/vercel/`; shared
cases in `crates/thegn-svc/src/provider_conformance.rs` and
`crates/thegn-svc/tests/provider_conformance.rs`. Sprites has direct REST plus
its `sprite exec` bridge; Vercel has HTTP API plus its hidden exec bridge. The
remote-provider recipe is `docs/extending/remote-provider.md`.

| Capability | Beam fit | thegn design consequence |
| --- | --- | --- |
| Create | Native via SDK `Sandbox.create()` ([configuration](https://docs.beam.cloud/v2/sandbox/configuration)) | Sandbox ID is the remote handle; persist ownership intent before the request, as the conformance suite requires. |
| Exec over a stream | Native SDK process streams ([process management](https://docs.beam.cloud/v2/sandbox/processes)) | Build a bridge mapping argv, environment, stdin-at-start, output chunks, and real exit status. Prove malformed/missing exit and cancellation behavior. |
| PTY | Not confirmed; documented `exec` stdin is non-interactive ([process management](https://docs.beam.cloud/v2/sandbox/processes)) | Block full parity until a live experiment proves a supported PTY. A resident agent/terminal relay is only a possible emulation and would need an authenticated transport. |
| File sync/seed | Native filesystem transfer ([filesystem operations](https://docs.beam.cloud/v2/sandbox/filesystem)); repo bundle/pack remains the thegn-side seed strategy | Upload/download through SDK filesystem calls; preserve the existing local sync boundary. |
| Snapshot/warm pool | Native filesystem and memory snapshots; same-instance resume not confirmed ([snapshots](https://docs.beam.cloud/v2/sandbox/snapshots)) | Start with immutable warm-image reuse if restore is verified. Do not present it as resumable same-id state; avoid a provider warm pool until billing and ownership semantics are tested. |
| Stop/destroy | Destroy/terminate is documented; stop and same-id resume for Sandbox are not confirmed ([Sandbox SDK reference](https://docs.beam.cloud/v2/reference/py-sdk)) | Implement idempotent destroy only after absence semantics are verified. Refuse `env down --stop` and resume until real provider operations are demonstrated. |
| Inventory and reaper | SDK reference lists connect/create/terminate; account-wide list and complete pagination are not established ([Python SDK reference](https://docs.beam.cloud/v2/reference/py-sdk)) | A fail-closed inventory and ledger-backed reaper are blockers to safe lifecycle parity. Never delete an unrecorded sandbox. |
| Budget and limits | Compute tiers and resource settings native; account quotas/usage inventory unverified ([pricing](https://www.beam.cloud/pricing), [configuration](https://docs.beam.cloud/v2/sandbox/configuration)) | Expose explicit CPU, memory, TTL and optional GPU; `max_instances` is a local ledger cap, not Beam account quota or dollar cap. Price estimates need explicit tier. |
| Credential model | API token for control plane; Beam Secrets are opt-in sandbox credentials ([installation](https://docs.beam.cloud/v2/getting-started/installation), [configuration](https://docs.beam.cloud/v2/sandbox/configuration)) | SecretRef only on host. Default no model credentials; evaluate Beam's host-scoped secret broker separately from credential upload. |

### Recommended design

Treat Beam Sandbox as the target, not VM, Pod, or an inference endpoint. Keep the
provider trait implementation inside the service boundary. Start with
`api_key_env` (SecretRef), `image`, `cpu`, `memory`, `keep_warm_seconds`, and
`cpu_tier`; reject unsupported provider options at admission. The SDK surface is
available for Python and TypeScript, but a stable sandbox REST contract usable
from Rust is not confirmed in public docs.

The thinnest initial bridge is a versioned, hidden `beam-exec` helper using the
Python SDK and JSON requests/responses over stdin/stdout for control operations,
with a separate streaming channel for exec output and PTY only if verified.
The helper must authenticate from thegn's resolved token without printing it,
never pass it into the sandbox, and return typed errors and exit status. This
adds a Python/`beam-client` runtime prerequisite; check packaging and offline
behavior before choosing it. If that prerequisite is unacceptable, first obtain
Beam confirmation of a supported stable REST/WebSocket sandbox API, then write
a native Rust client. Do not reverse engineer undocumented endpoints as the
provider contract.

Keep `exec_api()` false until the resident bridge and interactive terminal path
are proven. No SSH support is implied by Sandbox docs. Initial parity should
gate adoption on stream exec, files, inventory completeness, idempotent destroy,
ownership ledger, and explicit unsupported stop/resume behavior. Egress must
fail closed for rules Beam cannot express.

## Risks and unresolved checks

- **PTY is a blocker for Sprites-level terminal parity.** SDK docs describe
  streaming process logs and non-interactive stdin, not PTY allocation.
- **Stable control transport is unresolved.** SDKs exist in two languages, but
  the reviewed docs do not publish the raw sandbox endpoints/protocol. A Python
  bridge is a packaging and maintenance cost until Beam clarifies the API.
- **Inventory/reaper safety is unresolved.** Public SDK reference reviewed here
  does not show a complete account inventory listing with pagination and stable
  deletion proof semantics.
- **Lifecycle identity is unresolved.** TTL termination and snapshot restore do
  not establish that Beam can stop and later resume the same sandbox id.
- **Economics are tier and state dependent.** At the listed Performance rate,
  a 1 vCPU/1 GiB sandbox costs $0.06 per running hour; at 2 vCPU/2 GiB the
  listed unit rates imply $0.12/hour. This excludes GPUs, planned storage
  billing, and any account-specific credits. Verify actual account rates before
  a live proof.
- **Quota and limits need confirmation.** Region availability, max sandboxes,
  maximum TTL, snapshot retention, and API rate limits are unverified.

