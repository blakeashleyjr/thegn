# Plugin reference protocol decisions (source snapshot: 2026-12-12)

This record pins public source snapshots for the WS10 reference providers. Tags
describe evidence: **source read** means the pinned source states or implements
the fact; **vendor docs** means vendor documentation; **unverified** means the
source set did not settle it. Live account confirmation remains for P7-02..04.

## Decisions

- **OpenSandbox PTY: unavailable through `execd`; ship `pty=false`.** The
  `execd` contract documents command start and SSE output, but no interactive
  stdin write or terminal resize. `DELETE /command?id=…` interrupts the
  current execution context; it does not expose arbitrary signal delivery. Its
  isolated-session command request explicitly uses `/dev/null` stdin. It
  supports one-shot and stateful command execution with streaming output, not
  an interactive terminal.
  **source read** — OpenSandbox `specs/execd-api.yaml`, commit
  [`600a6f1`](https://github.com/opensandbox-group/OpenSandbox/commit/600a6f1bb21acab424b9796469cb7a120f2d11de),
  lines 411-510, 1944-1997, 3172.
- **SaaS reference provider: Runloop.** The pinned Runloop Python SDK contains
  `pty.connect` and `pty.control`; connect bootstraps a session and returns a
  `connect_url` for a WebSocket carrying raw binary terminal frames. Resize,
  signal, and close are exposed through control. This is reproducible from the
  SDK source, despite the CLI also implementing its own PTY tunnel setup.
  **source read** — Runloop Python SDK commit
  [`4dafee7`](https://github.com/runloopai/api-client-python/commit/4dafee7eadd5cd2ae1288e41c833fcd184aa5a92),
  `src/runloop_api_client/resources/pty.py`, lines 34-120, 140-220.
- **Modal PTY: supported by SDK.** `Sandbox.create(pty=True)` enables the
  sandbox shell PTY and `Sandbox.exec(..., pty=True)` enables a PTY for the
  command. This is not the selected SaaS reference, but confirms the fallback
  provider would not be forced to `pty=false`. **source read** — Modal SDK
  commit
  [`4b77ab0`](https://github.com/modal-labs/modal-client/commit/4b77ab0ef83a1e5b380141969668d7e2d7d06aa4),
  `py/modal/sandbox/_sandbox.py`, lines 197-232, 1154-1217.
- **Runloop egress fidelity:** the SDK exposes a source-level policy contract:
  `/v1/network-policies` supports IPv4 CIDR allow entries with optional ports
  and wildcard-hostname allows, and a Devbox attaches a policy through
  `launch_parameters.network_policy_id`. **source read** — Runloop SDK commit
  `4dafee7`, `resources/network_policies.py`, lines 48-126, and
  `types/shared_params/launch_parameters.py`, lines 72-76. Live enforcement
  remains **unverified**.
- All source snapshots below are pinned to the listed commits or documented
  vendor pages. No source code was run. Facts about live service behavior
  remain unverified until account-backed checks.

## E2B

**Pinned source.** `e2b-dev/runtime`, commit
[`08b89af`](https://github.com/e2b-dev/runtime/commit/08b89af151af03fd58f215de5f776412a35684e8).

- **Bases and credentials.** E2B Cloud management base is `https://api.e2b.app`
  with `X-API-Key`. Guest `envd` is a separate service on port `49983`, reached
  through the sandbox traffic route; it authenticates with the per-sandbox
  `envdAccessToken` in `X-Access-Token`. **source read** — `spec/openapi.yml`,
  lines 1-17; `docs/ARCHITECTURE.md`, commit `08b89af`, lines 406-410, 478-482,
  500-502. For a self-hosted deployment, E2B Python SDK 2.21.1 accepts a custom
  `domain` (`E2B_DOMAIN`) for sandbox traffic and a separate `api_url` for
  management. **source read** — E2B Python SDK 2.21.1 connection settings.
  CubeSandbox documents `E2B_API_URL` for its
  management endpoint and `E2B_API_KEY`; its E2B compatibility matrix is
  partial, so endpoint compatibility is operation-specific. **vendor docs** —
  [CubeSandbox compatibility](https://docs.cubesandbox.com/guide/e2b-compatibility).
  SPACE ECW uses the API host configured as `apiHost`, wildcard sandbox traffic
  on `*.{host}`, and the SDK `domain`/`E2B_DOMAIN` equal to `{host}`; API keys
  use `X-API-Key`. Its documented compatibility baseline is Python `e2b==2.21.1`
  and `e2b-code-interpreter==2.6.2`. **vendor docs** — [SPACE ECW guide](https://space.docs.perplexity.ai/guide/ecw.html).
  Deployed compatibility beyond those documented baselines is **unverified**.
- **Lifecycle and IDs.** The pinned API has `GET/POST /v2/sandboxes` for
  paginated listing/creation. Legacy `GET/POST /sandboxes` and
  `/sandboxes/{sandboxID}` routes remain; the legacy list specifically covers
  running sandboxes. Get/delete, pause/resume, connect, network and snapshot
  operations in this snapshot use the legacy `/sandboxes/{sandboxID}` routes.
  Responses identify the sandbox as `sandboxID`. Snapshot creation
  is `POST /sandboxes/{sandboxID}/snapshots`; the snapshot collection supports
  `GET /snapshots` only. No `DELETE /snapshots` operation is defined by this
  source. **source read** — `spec/openapi.yml`, commit `08b89af`, lines
  5284-5552, 6428-6474.
- **Metadata.** Metadata is supplied during sandbox creation and returned in
  sandbox responses. Both legacy `GET /sandboxes` and `GET /v2/sandboxes`
  accept the URL-encoded `metadata` query filter. The pinned source does not
  document a metadata update operation. **source read** — `spec/openapi.yml`,
  commit `08b89af`, lines 5284-5552.
- **Process and PTY.** The Connect procedures are
  `/process.Process/Start` (server stream), `/process.Process/SendInput` and
  `/process.Process/StreamInput` (stdin), `/process.Process/Update` (PTY resize),
  and `/process.Process/SendSignal` (SIGTERM/SIGKILL). `Start` carries command,
  env, cwd, and optional PTY dimensions; stream messages distinguish stdout,
  stderr, and PTY bytes. Connect binary streaming uses
  `application/connect+proto`: each message has a flags byte (bit 0 indicates
  compression), a four-byte big-endian payload length, then the payload. The
  terminal envelope uses flag `0x02` and a length-prefixed JSON end-stream
  message. Unary Connect protobuf requests use `application/proto` with the
  serialized protobuf request body (without the streaming envelope). **source
  read** — generated handler `packages/envd/internal/services/spec/process/processconnect/process.connect.go`,
  commit `08b89af`, lines 36-51; process proto; [Connect protocol](https://connectrpc.com/docs/protocol/).
  Live negotiation remains **unverified**.
- **Filesystem.** The RPC service prefix is `/filesystem.Filesystem/`; methods
  include `Stat`, `MakeDir`, `Move`, `ListDir`, `Remove`, `WatchDir`, and watcher
  CRUD. Guest HTTP file download is `GET /files`; upload is multipart
  `POST /files` (or raw octets with a `path` query); composition is
  `POST /files/compose`. **source read** — `packages/envd/spec/filesystem/filesystem.proto`
  and `packages/envd/spec/envd.yaml`, commit `08b89af`, lines 355-440.
- **Egress.** `allowOut` accepts CIDRs, IPs, and domains; `denyOut` accepts only
  CIDRs and IPs. Allow entries take precedence. **source read** —
  `spec/openapi.yml`, commit `08b89af`, lines 730-790. E2B vendor documentation
  says hostname filtering applies only to allow rules and only HTTP/80 and
  TLS/443 traffic is filtered; other ports are not covered by hostname rules.
  **vendor docs** — [Run AI-generated code safely](https://e2b.dev/resources/run-ai-generated-code-safely).
  Actual deployed enforcement remains **unverified**.

## OpenSandbox

**Pinned source.** `opensandbox-group/OpenSandbox`, commit
[`600a6f1`](https://github.com/opensandbox-group/OpenSandbox/commit/600a6f1bb21acab424b9796469cb7a120f2d11de).

- **Bases and auth.** Lifecycle API spec server is local `http://localhost:8080/v1`;
  its authentication header is `OPEN-SANDBOX-API-KEY`. The `execd` spec lists
  local `http://localhost:44772` and placeholder production
  `https://api.opensandbox.example.com`; its configured access-token header is
  `X-EXECD-ACCESS-TOKEN`. The spec does not define one universal production or
  self-hosted base. **source read** — `specs/sandbox-lifecycle.yml`, lines
  21-42, 1530-1544; `specs/execd-api.yaml`, lines 24-37, 2529-2535.
- **Lifecycle and IDs.** `GET/POST /sandboxes` list and create; `GET/DELETE
  /sandboxes/{sandboxId}` get and delete; `POST /sandboxes/{sandboxId}/pause`
  and `/resume`; `POST /sandboxes/{sandboxId}/snapshots` creates a snapshot.
  The response uses `id`, while the path name is `sandboxId`. **source read**
  — `specs/sandbox-lifecycle.yml`, lines 623-710, 996-1054, 1136-1175,
  1198-1252.
- **Metadata and filtering.** Create accepts arbitrary metadata; list accepts
  a URL-encoded `metadata` query filter with key/value pairs. A dedicated
  metadata patch route updates metadata. No separate label API was found.
  **source read** — `specs/sandbox-lifecycle.yml`, lines 623-667, 1055-1134.
- **Execution and streams.** Resolve guest services through lifecycle
  `GET /sandboxes/{sandboxId}/endpoints/{port}` (execd default port `44772`);
  the Python SDK accepts `OPEN_SANDBOX_DOMAIN` to override the lifecycle base
  domain. `POST /command`
  accepts JSON `command` or `argv` and returns `text/event-stream`. Each SSE
  `data:` payload is JSON with `type` and `text` fields for output/status;
  stdout and stderr events retain line endings. A successful foreground command
  ends with `execution_complete` and `exit_code: 0`; nonzero exits use an
  `error` event whose nested `error.exit_code` contains the exit status. The
  response may also include execution ID/status events. `DELETE /command?id=…`
  interrupts the currently running execution context; this is fixed
  interruption, not arbitrary signal delivery. **source read** —
  `specs/sandbox-lifecycle.yml` and `specs/execd-api.yaml`, commit `600a6f1`,
  lifecycle endpoint route; execd lines 411-510, 2690-2790.
- **PTY and input.** There is no interactive stdin-write, terminal resize, or
  WebSocket attach operation. `DELETE /command?id=…` does permit interruption,
  but not selecting an arbitrary signal. The execd SDK flow therefore remains
  `pty=false`. **source read** — `specs/execd-api.yaml`, commit `600a6f1`.
- **Filesystem.** The execd filesystem routes include `GET /files/info`,
  `DELETE /files`, `POST /files/permissions`, `POST /files/mv`,
  `POST /files/search`, `POST /files/replace`, multipart `POST /files/upload`,
  `GET /files/download`, and directory list/create/delete routes. The
  identity-scoped RPC prefix includes `/v1/filesystem/{uid}/{gid}/`, including
  `/files/upload`. **source read** — `specs/execd-api.yaml`, commit `600a6f1`,
  lines 609-895, 985-1098, 1441-1491.
- **Egress.** Lifecycle create has `networkPolicy`; runtime policy is
  `GET/PUT/PATCH/DELETE /sandboxes/{sandboxId}/networkpolicy`. The separate
  egress API exposes `/policy`; its `defaultAction` and egress rules express
  domain, wildcard-domain, IP, and CIDR targets. Optional port lists scope only
  TCP destination ports: IP/CIDR rules may be port-scoped, domain rules may
  not, and targetless port rules span all destinations. UDP port scoping is not
  supported. The policy sidecar is discovered through the lifecycle endpoint
  route. **source read** — `specs/sandbox-lifecycle.yml`, commit `600a6f1`,
  lines 1324-1355; `specs/egress-api.yaml`, lines 492-535.
- **Snapshot.** Snapshots are explicitly supported and can be restored via
  `snapshotId` at create. **source read** — `specs/sandbox-lifecycle.yml`,
  lines 683-801, 882-994, 1136-1175.

## Runloop

**Pinned sources.** Python SDK `runloopai/api-client-python`, commit
[`4dafee7`](https://github.com/runloopai/api-client-python/commit/4dafee7eadd5cd2ae1288e41c833fcd184aa5a92);
CLI `runloopai/rl-cli`, commit
[`8a62634`](https://github.com/runloopai/rl-cli/commit/8a62634474411ead48eced4c2590b5f6c2e43810).

- **Base and auth.** SDK defaults to `https://api.runloop.ai`, can override via
  `base_url` or `RUNLOOP_BASE_URL`, and sends `Authorization: Bearer <key>`;
  the key can come from `RUNLOOP_API_KEY`. **source read** — SDK
  `src/runloop_api_client/_client.py`, lines 71-120, 230-238.
- **Lifecycle and IDs.** Create/list/get use `POST/GET /v1/devboxes` and
  `GET /v1/devboxes/{id}`. Update is `POST /v1/devboxes/{id}`; shutdown is
  `POST /v1/devboxes/{id}/shutdown` and permanently stops the Devbox. Suspend
  and resume use `POST /suspend` and `/resume`; status waiting uses
  `/wait_for_status`. The inspected source does not document a Devbox DELETE
  route. The identifier field is `id`. **source read** — SDK
  `src/runloop_api_client/resources/devboxes/devboxes.py`, commit `4dafee7`,
  lines 160-280, 300-420, 540-610, 1400-1518, 1670-1700; lifecycle docs
  ([Devboxes lifecycle](https://docs.runloop.ai/docs/devboxes/lifecycle)).
- **Metadata and filtering.** `metadata` is set on create/update, but list
  filters on status and pagination only. Metadata-key filters in this resource
  apply to disk snapshots, not Devbox list. **source read** — SDK
  `resources/devboxes/devboxes.py`, lines 160-280, 330-375, 540-610,
  1235-1300.
- **Process and non-PTY execution.** `POST /v1/devboxes/{id}/execute` accepts
  JSON `command`; `POST /v1/devboxes/{id}/execute_async` accepts `command` and
  optional `attach_stdin`, returning an execution ID. Deprecated
  `POST /v1/devboxes/{id}/execute_sync` waits for completion. The resource
  supports `POST /v1/devboxes/{devbox_id}/executions/{execution_id}/send_std_in`
  with exactly one of JSON `text` or `signal` (`EOF` or `INTERRUPT`), and
  `/kill` with optional `kill_process_group`. Distinct
  `/stream_stdout_updates` and `/stream_stderr_updates` routes return SSE
  (`Accept: text/event-stream`) with JSON update chunks and resumable byte
  offsets; stdout and stderr are separate streams. Execution detail/status
  exposes `exit_code`. **source read** — SDK
  `resources/devboxes/executions.py`, commit `4dafee7`, methods
  `execute_async`, `send_std_in`, `kill`, `stream_stdout_updates`,
  `stream_stderr_updates`.
- **PTY.** The PTY resource provides `GET /pty/{session_name}` bootstrap with
  optional `cols`/`rows`, returning `connect_url`; the SDK documents the
  returned `auth_token` as a Bearer value in `X-Runloop-Tunnel-Authorization`.
  `POST /pty/{session_name}/control` carries JSON resize, signal, or close
  actions. The PTY stream is a WebSocket carrying raw binary terminal frames.
  Session names are client-chosen. **source read** — SDK `resources/pty.py`,
  lines 34-120, 140-220.
- **Tunnel details and authentication.** The platform API key authenticates
  tunnel creation at `POST /v1/devboxes/{id}/create_pty_tunnel`; the returned
  `auth_token` authenticates tunnel use. The SDK says to send it as a Bearer
  value in `X-Runloop-Tunnel-Authorization`. The CLI uses Bearer auth for HTTP
  bootstrap/control and passes the token as the WebSocket subprotocol for
  attach. **source read** — SDK `resources/devboxes/devboxes.py`, commit
  `4dafee7`, lines 734-777; CLI commit `8a62634`, `src/lib/pty-client.ts`, lines
  135-212, and `src/lib/pty-ws.ts`, lines 73-88. These SDK and CLI attach
  transports differ; the live service contract is **unverified**. The CLI
  constructs a public tunnel host from the returned key and configured domain;
  deployed hostname behavior is **unverified**.
- **Filesystem.** SDK routes are `POST /v1/devboxes/{id}/upload_file`
  (multipart file), `/download_file` (binary response), `/read_file_contents`
  (UTF-8 content), and `/write_file_contents` (JSON content). **source read** —
  SDK `resources/devboxes/devboxes.py`, commit `4dafee7`, lines 830-860,
  1320-1360, 1720-1760, 3650-3680.
- **Egress and snapshots.** Network policies are created/listed/retrieved/
  updated/deleted at `/v1/network-policies`; their source-level schema supports
  IPv4 CIDR allow entries with optional ports and wildcard hostname allows.
  Launch parameters attach one through `network_policy_id`. **source read** —
  SDK `resources/network_policies.py`, lines 48-126, and
  `types/shared_params/launch_parameters.py`, lines 72-76. Live enforcement is
  **unverified**. Disk snapshot create/list/delete methods exist; snapshot
  metadata can be filtered, but this does not establish Devbox metadata
  filtering. **source read** — SDK `resources/devboxes/devboxes.py`, lines
  1235-1300, 1530-1640, 2570-2600, 3330-3410.

## Modal

**Pinned source.** `modal-labs/modal-client`, commit
[`4b77ab0`](https://github.com/modal-labs/modal-client/commit/4b77ab0ef83a1e5b380141969668d7e2d7d06aa4).

- **Base and auth.** Config defaults to server origins
  `https://api.modal.com,https://api.modal2.com`; the environment variable
  `MODAL_SERVER_URL` overrides the profile's `server_url`. The SDK uses gRPC
  metadata headers `x-modal-token-id` and `x-modal-token-secret` for API token
  credentials (OAuth has a distinct metadata flow). **source read** —
  `py/modal/config.py`, commit `4b77ab0`, `DEFAULT_SERVER_URL` and `_SETTINGS`;
  `py/modal/client.py`, `_get_metadata` and `_open`. Actual deployed origins
  and authentication acceptance are **unverified**.
- **Lifecycle, identifiers and metadata.** The SDK exposes `Sandbox.create`,
  `Sandbox.from_id`, `Sandbox.list`, `status`, `terminate`, and tag setters.
  The corresponding control-plane RPCs include `SandboxCreate` /
  `SandboxCreateV2`, `SandboxGetStatus`, `SandboxListPage`,
  `SandboxTerminate`, and `SandboxTagsSet`; requests carry `sandbox_id`, and
  create returns `sandbox_id`. Tags are set at create or by tag RPC and list
  filters can use app ID and required tags. Pause/resume methods are marked
  experimental; snapshot methods exist but do not establish a portable
  standalone snapshot lifecycle. **source read** — `py/modal/sandbox/_sandbox.py`
  and `modal_proto/api.proto`, commit `4b77ab0`, RPC/message definitions
  `SandboxCreateRequest`, `SandboxCreateResponse`, `SandboxListPageRequest`,
  and `SandboxTerminateRequest`.
- **Process and PTY.** `Sandbox.exec` supports `pty=True`; `Sandbox.create(pty=True)`
  enables its initial shell PTY. The command-router RPC `TaskExecStart` carries
  `task_id`, `exec_id`, repeated `command_args`, workdir, env, timeout and
  optional `pty_info`. SDK output reads use `TaskExecStdioRead`, whose request
  carries task/exec IDs, byte offset and stdout-or-stderr descriptor; response
  data is raw `bytes`. Stdin uses `TaskExecStdinWrite` with task/exec IDs,
  offset, bytes and EOF, or streaming `TaskExecStdinWriteStream` with start,
  data-byte chunks and end messages. `TaskExecWait` returns exit status.
  **source read** — `modal_proto/task_command_router.proto`, commit `4b77ab0`,
  `TaskExecStart`, `TaskExecStdioRead`, `TaskExecStdinWrite` and `TaskExecWait`;
  `py/modal/sandbox/_sandbox.py`. Whether this SDK interface is stable or
  exposes arbitrary remote PTY resize/signal operations is **unverified**.
- **Filesystem.** `sandbox.filesystem` exposes `copy_from_local`,
  `copy_to_local`, `read_bytes`/`read_text`, `write_bytes`/`write_text`,
  `list_files`, `make_directory`, `remove`, `stat`, and `watch`. The SDK runs its
  filesystem helper inside the sandbox using the
  command-router `TaskExecStart` and `TaskExecStdioRead` RPCs; file bytes flow
  through stdout/stderr byte streams. The SDK does not define separate
  filesystem REST routes. **source read** — `py/modal/sandbox/_filesystem.py`
  and `modal_proto/task_command_router.proto`, commit `4b77ab0`. Deployed wire
  behavior is **unverified**.
- **Egress.** SDK `OutboundPolicy` supports CIDR rules, TLS-domain rules,
  HTTPS-domain/header transformations, and ordered outbound routes. The
  control-plane setter is `SandboxSetOutboundPolicy` with `sandbox_id` and an
  `outbound_policy` message. **source read** — `modal_proto/api.proto`, commit
  `4b77ab0`, `OutboundPolicy`, `SandboxSetOutboundPolicyRequest`, and
  `SandboxSetOutboundPolicy`; `py/modal/sandbox/_sandbox.py`. Actual enforcement
  is **unverified**.
- **Unsettled wire details.** The source establishes gRPC method names,
  identifiers, metadata and message fields; the SDK abstracts endpoint
  selection and stream transport. Deployed behavior, interface stability, and
  any REST equivalents remain **unverified**. Snapshot filesystem SDK methods
  are present, but a portable standalone sandbox snapshot lifecycle was not
  established.
