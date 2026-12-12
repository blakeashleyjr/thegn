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
  the sandbox guide describes a sandbox as a container. The beta Gateway API
  lists containers, Pods, and Sandboxes, and its Pod create request accepts a
  stub ID or checkpoint ID. The reviewed docs do not establish that a Pod is
  the single interactive sandbox contract this integration needs; use Sandbox
  as the initial unit and treat Pod integration as unverified/out of scope.
  [TypeScript SDK reference](https://docs.beam.cloud/v2/reference/ts-sdk),
  [Sandbox overview](https://docs.beam.cloud/v2/sandbox/overview),
  [Gateway API overview](https://docs.beam.cloud/v2/reference/api),
  [List containers, Pods, and Sandboxes](https://docs.beam.cloud/v2/reference/api-docs/gatewayservice/get-containers),
  [Create a Pod](https://docs.beam.cloud/v2/reference/api-docs/podservice/post-pods)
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
- **Exec and streams.** `process.exec()` accepts argv, `cwd`, environment, and
  optional stdin, returns a process handle, and exposes stdout, stderr, and log
  streams, process status, wait, and kill. Stdin is supplied before execution
  and followed by EOF; it cannot accept later input. The documented process
  interface does not describe PTY allocation. [Process management](https://docs.beam.cloud/v2/sandbox/processes#standard-input)
- **Networking.** Beam documents exposed ports with public HTTPS URLs and
  outbound restrictions by hostname, IP, or CIDR, including runtime updates.
  Exposed URLs are public and do not add application authentication. Allowlists
  have a 64-entry limit; hostname matching covers TLS SNI on 443 and HTTP Host
  on 80, while other TCP ports/protocols need IP or CIDR entries. `block_network`
  still permits approved credential hosts when brokered secrets are used.
  [Sandbox networking](https://docs.beam.cloud/v2/sandbox/networking#network-security)
- **Snapshots and warm reuse.** Filesystem images and live-memory checkpoints
  can initialize later sandboxes. Sandboxes have a TTL (`keep_warm_seconds`);
  `-1` requires explicit termination. Gateway stop acts on a container ID, but
  whether stopping preserves state and permits same-ID restart is not confirmed.
  Snapshot retention/expiry and restore latency are also unverified.
  [Snapshots](https://docs.beam.cloud/v2/sandbox/snapshots),
  [Sandbox configuration](https://docs.beam.cloud/v2/sandbox/configuration),
  [Stop a container, Pod, or Sandbox](https://docs.beam.cloud/v2/reference/api-docs/gatewayservice/post-containers-stop)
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
  [Sandbox configuration](https://docs.beam.cloud/v2/sandbox/configuration),
  [Network security](https://docs.beam.cloud/v2/sandbox/networking#network-security)
- **Transport.** Beam documents a beta Gateway HTTP API at
  `https://app.beam.cloud/api/v1/gateway` for low-level gateway, sandbox, image,
  volume, and disk operations. The documented container listing covers
  containers, Pods, and Sandboxes; stop uses a container ID; Pod creation uses a
  stub or checkpoint ID. These operations are useful for inventory and some
  lifecycle paths, but the reviewed API does not establish an idempotency key or
  per-create correlation mechanism, nor the complete create/exec/filesystem
  path needed here. The Beam Go SDK is published and uses gRPC; its docs show
  sandbox create, generated sandbox IDs, process operations, and snapshots.
  The Python SDK also documents sandbox and process operations. Evaluate a thin
  Go SDK helper against a direct HTTP client for the documented Gateway subset
  before selecting a bridge; Python is not the default recommendation. Full
  native Rust transport and complete feature coverage in any bridge remain
  unverified. [API overview](https://docs.beam.cloud/v2/reference/api),
  [Workspace inventory](https://docs.beam.cloud/v2/reference/api-docs/gatewayservice/get-containers),
  [Stop API](https://docs.beam.cloud/v2/reference/api-docs/gatewayservice/post-containers-stop),
  [Create a Pod](https://docs.beam.cloud/v2/reference/api-docs/podservice/post-pods),
  [Beam Go SDK](https://github.com/beam-cloud/beam-client#go-sdk),
  [Go client source](https://github.com/beam-cloud/beam-client/blob/master/go/client.go),
  [Python SDK reference](https://docs.beam.cloud/v2/reference/py-sdk)

## Fit against the thegn provider contract

Local reference points: `RemoteProvider` and the optional provider traits in
`crates/thegn-svc/src/provider.rs`; provider-specific behavior in
`crates/thegn-svc/src/sprites/` and `crates/thegn-svc/src/vercel/`; shared
cases in `crates/thegn-svc/src/provider_conformance.rs` and
`crates/thegn-svc/tests/provider_conformance.rs`. Sprites has direct REST plus
its `sprite-exec` self-bridge; Vercel has HTTP API plus its hidden exec bridge.
The remote-provider recipe is `docs/extending/remote-provider.md`.

| Capability           | Beam fit                                                                                                                                                                                                                                                                                                                                                | thegn design consequence                                                                                                                                                                                                                                                                                                                                                                     |
| -------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Create               | Native through SDK; Gateway HTTP documents Pod creation from a stub or checkpoint, not a proven normal sandbox create with request idempotency. ([Gateway API](https://docs.beam.cloud/v2/reference/api), [Pod create](https://docs.beam.cloud/v2/reference/api-docs/podservice/post-pods), [Go SDK](https://github.com/beam-cloud/beam-client#go-sdk)) | Persist an ownership intent before sending create. A generated container ID cannot be correlated to that intent from the app grouping name; safe reconciliation is a lifecycle blocker until Beam documents a correlation token or idempotent create key.                                                                                                                                    |
| Exec over a stream   | Native SDK process output streams; stdin is preloaded and then EOF. ([Process management](https://docs.beam.cloud/v2/sandbox/processes#standard-input))                                                                                                                                                                                                 | Bridge can initially support callers that provide all stdin before launch and consume output/exit status. Map argv, environment, working directory, output, and exit status. Live input and byte-exact output are parity checks; test a command that emits a prompt and only then receives input, without requiring a PTY.                                                                   |
| PTY                  | Not confirmed; documented process stdin is non-interactive. ([Process management](https://docs.beam.cloud/v2/sandbox/processes#standard-input))                                                                                                                                                                                                         | Block full interactive terminal parity until a supported PTY is proven.                                                                                                                                                                                                                                                                                                                      |
| File sync/seed       | Native filesystem transfer; repo bundle/pack remains the thegn-side seed strategy. ([Filesystem operations](https://docs.beam.cloud/v2/sandbox/filesystem))                                                                                                                                                                                             | Upload/download through the selected SDK; preserve the existing local sync boundary and test working-directory behavior.                                                                                                                                                                                                                                                                     |
| Snapshot/warm pool   | Native filesystem and memory snapshots; stop preservation and same-instance resume are unverified. ([Snapshots](https://docs.beam.cloud/v2/sandbox/snapshots), [Stop API](https://docs.beam.cloud/v2/reference/api-docs/gatewayservice/post-containers-stop))                                                                                           | Treat immutable image/checkpoint reuse as a fresh sandbox until lifecycle semantics are proven; do not claim same-ID resumable state.                                                                                                                                                                                                                                                        |
| Stop/destroy         | Gateway HTTP documents stop by container ID; whether it preserves state is unverified. SDK terminate/destroy is documented. ([Stop API](https://docs.beam.cloud/v2/reference/api-docs/gatewayservice/post-containers-stop), [Go SDK](https://github.com/beam-cloud/beam-client#go-sdk))                                                                 | Stop is not an admitted lifecycle operation until state preservation is verified. Destroy only with ownership proof; refuse deletion for ambiguous intents.                                                                                                                                                                                                                                  |
| Inventory and reaper | Gateway HTTP lists containers, Pods, and Sandboxes; completeness, pagination, and safe create correlation are unverified. ([Workspace inventory](https://docs.beam.cloud/v2/reference/api-docs/gatewayservice/get-containers))                                                                                                                          | Inventory completeness and ownership matching block lifecycle/reaper support. A listing alone cannot prove which row came from a lost create response. Keep ambiguous intents pending and never delete without ownership proof.                                                                                                                                                              |
| Budget and limits    | Compute tiers and resource settings native; account quotas/usage inventory unverified. ([Pricing](https://www.beam.cloud/pricing), [configuration](https://docs.beam.cloud/v2/sandbox/configuration))                                                                                                                                                   | Expose explicit CPU, memory, TTL and optional GPU; `max_instances` is a local ledger cap, not Beam account quota or dollar cap. Price estimates need explicit tier.                                                                                                                                                                                                                          |
| Network admission    | Native `block_network` and allowlists, with 64 entries and protocol/port constraints; brokered-secret hosts are allowed under `block_network`. ([Network security](https://docs.beam.cloud/v2/sandbox/networking#network-security))                                                                                                                     | Admit deny-all as `block_network=true` only when secret broker exceptions are intended and understood. Admit custom allowlists only if every rule is exactly expressible, within 64 entries, and secret hosts fit the same policy. If blocks reduce a custom policy to empty, map to deny-all only when that preserves secret semantics; otherwise reject. Never drop rules or widen access. |
| Credential model     | API token for control plane; Beam Secrets are opt-in sandbox credentials. ([Installation](https://docs.beam.cloud/v2/getting-started/installation), [configuration](https://docs.beam.cloud/v2/sandbox/configuration))                                                                                                                                  | SecretRef only on host. Default no model credentials; evaluate Beam's host-scoped secret broker separately from credential upload.                                                                                                                                                                                                                                                           |

### Recommended design

Treat Beam Sandbox as the target, not VM, Pod, or an inference endpoint. Keep
the provider trait implementation inside the service boundary. Start with
`api_key_env` (SecretRef), `image`, `cpu`, `memory`, `keep_warm_seconds`, and
`cpu_tier`; reject unsupported provider options at admission. The Gateway API
is a documented beta HTTP surface with useful inventory, stop, and Pod
operations, but it does not yet prove the complete sandbox create/exec/filesystem
contract or safe intent reconciliation. The Go SDK is gRPC-backed and covers
more sandbox operations than the published Gateway examples; compare a thin Go
helper with direct HTTP for the supported subset before choosing. Python remains
an alternative SDK bridge. Full native Rust transport and feature parity are
unverified.

Whatever bridge is selected must authenticate with thegn's resolved token
without printing it or passing it into the sandbox, and return typed errors and
exit status. Keep `exec_api()` false until streaming, interactive input, output
bytes, and the terminal path satisfy parity. Initially admit only exec callers
that preload stdin before launch; live input is unsupported until proven. The
bridge must preserve command working directory and output bytes. Do not infer
PTY support from streaming logs. No SSH support is implied by Sandbox docs.

Before each create, persist a unique ownership intent. Beam's generated
container ID is returned by create and the SDK's configured name groups related
sandboxes; that name cannot match a particular intent. The documented workspace
listing alone cannot safely reconcile an accepted create whose response was
lost or a controller crash. Require Beam to document an idempotent create key
or a per-create correlation field surfaced by inventory before admitting
create/reaper lifecycle. Until then keep ambiguous intents pending and refuse
to stop or delete them without ownership proof.

For egress, translate only policies whose exact effective allow set fits Beam's
limits and hostname/port model. `block_network=true` blocks ordinary outbound
traffic but brokered credentials still allow their approved hosts. A custom
policy reduced to no ordinary destinations can use `block_network=true` only
when any brokered-secret exception is explicitly acceptable; otherwise reject
it. Reject over-64-entry policies, unrepresentable protocol/port rules, and
policies whose secret hosts would add access beyond the requested policy. Never
discard blocked entries to fit Beam's limit. Conformance tests must prove that
translation cannot widen access, including empty-after-block policies and
brokered-secret hosts.

## Risks and unresolved checks

- **Create ownership is a lifecycle blocker.** Beam generates a container ID;
  its configured name groups sandboxes rather than identifying a create intent.
  No documented idempotency key or per-create listing correlation was found.
  After a lost response or controller crash, keep the intent pending and refuse
  deletion until ownership is proven. ([Go SDK sandbox identity](https://github.com/beam-cloud/beam-client#sandboxes), [Workspace inventory](https://docs.beam.cloud/v2/reference/api-docs/gatewayservice/get-containers))
- **Inventory completeness is unresolved.** The Gateway API exposes workspace
  inventory, but whether its results are complete and paginated for safe reaping
  has not been verified. ([Workspace inventory](https://docs.beam.cloud/v2/reference/api-docs/gatewayservice/get-containers))
- **Transport choice is unresolved.** Gateway HTTP is documented as beta and
  covers useful control operations; the Go SDK uses gRPC and documents broader
  sandbox behavior. Evaluate both before selecting a helper. Whether Rust can
  support the full native transport remains unverified. ([API overview](https://docs.beam.cloud/v2/reference/api), [Go client source](https://github.com/beam-cloud/beam-client/blob/master/go/client.go))
- **Exec parity is unresolved.** SDK output is streamed, but stdin is preloaded
  and closed before execution. Live input and byte-exact stream behavior need
  conformance proof; PTY support is not documented. ([Process management](https://docs.beam.cloud/v2/sandbox/processes#standard-input))
- **Stop semantics are unresolved.** Gateway stop targets a container ID, but
  the docs do not establish whether it preserves state or permits same-ID
  restart. ([Stop API](https://docs.beam.cloud/v2/reference/api-docs/gatewayservice/post-containers-stop))
- **Egress translation can widen access.** Beam allowlists cap at 64 entries
  and hostname rules match only HTTP/80 and TLS/443. `block_network` permits
  approved secret hosts. Admission and conformance must reject any translation
  whose exact access cannot be preserved. ([Network security](https://docs.beam.cloud/v2/sandbox/networking#network-security))
- **Economics are tier and state dependent.** At the listed Performance rate,
  a 1 vCPU/1 GiB sandbox costs $0.06 per running hour; at 2 vCPU/2 GiB the
  listed unit rates imply $0.12/hour. This excludes GPUs, planned storage
  billing, and any account-specific credits. Verify actual account rates before
  a live proof. ([Beam pricing](https://www.beam.cloud/pricing))
- **Quota and limits need confirmation.** Region availability, max sandboxes,
  maximum TTL, snapshot retention, and API rate limits are unverified.
