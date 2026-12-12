# Plugin reference protocol decisions (source snapshot: 2026-12-12)

This record pins public source snapshots for the WS10 reference providers. Tags
describe evidence: **source read** means the pinned source states or implements
the fact; **vendor docs** means vendor documentation; **unverified** means the
source set did not settle it. Live account confirmation remains for P7-02..04.

## Decisions

- **OpenSandbox PTY: unavailable through `execd`; ship `pty=false`.** The
  `execd` contract documents command start and SSE output, but no stdin write,
  terminal resize, signal, or WebSocket attach operation. Its isolated-session
  command request explicitly uses `/dev/null` stdin. It supports one-shot and
  stateful command execution with streaming output, not an interactive terminal.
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
- **Runloop egress fidelity:** no policy endpoint or full network policy schema
  was established from the inspected SDK methods; do not claim a policy shape
  based on this record. **unverified**.
- All source snapshots below are public `HEAD` at the listed commit. No code
  from the clones was run. Facts about live service behavior remain unverified
  until account-backed checks.

## E2B

**Pinned source.** `e2b-dev/runtime`, commit
[`08b89af`](https://github.com/e2b-dev/runtime/commit/08b89af151af03fd58f215de5f776412a35684e8).

- **Base and auth.** OpenAPI server is `https://api.e2b.app`; the documented
  API-key header is `X-API-Key`. **source read** — `spec/openapi.yml`, lines
  1-17. Override names/behavior for self-hosted runtime, CubeSandbox, and SPACE
  ECW were not established by this OpenAPI snapshot. **unverified**.
- **Lifecycle and IDs.** Create/list are `POST/GET /sandboxes`; metadata query
  filters list results. Get/delete use `/sandboxes/{sandboxID}`; pause/resume
  use `/sandboxes/{sandboxID}/pause` and `/resume`. Responses use `sandboxID`
  in the detail schema; the path parameter is `sandboxID`. Snapshot creation is
  `POST /sandboxes/{sandboxID}/snapshots`, with separate `GET/DELETE
  /snapshots` resources. **source read** — `spec/openapi.yml`, lines
  5284-5355, 5725-5783, 5866-5958, 6328-6428.
- **Metadata.** Set on sandbox create/update through `metadata`; list filtering
  uses URL-encoded `metadata` query values such as `user=abc&app=prod`.
  **source read** — `spec/openapi.yml`, lines 5300-5305, 1237, 1356, 1446.
- **Process and PTY.** `envd` Process `Start` is server-streaming and accepts an
  optional PTY with initial cols/rows. Output events distinguish stdout,
  stderr, and PTY bytes. Input is a client-streaming `StreamInput` or unary
  `SendInput`; PTY resize is `Update` with PTY dimensions; `SendSignal` accepts
  SIGTERM and SIGKILL. Output uses Connect protocol framing in the HTTP
  transport (envd uses `connectrpc.com/connect` v1.21.1). **source read** —
  `packages/envd/spec/process/process.proto`, lines 1-20, 23-28, 52-55,
  79-100, 107-154; `packages/envd/go.mod`, line 11. The protobuf source and
  Connect runtime establish the framing family; deployed content-type/version
  negotiation was not verified against a live runtime. **unverified**.
- **Filesystem.** `envd` Filesystem RPCs include `Stat`, `MakeDir`, `Move`,
  `ListDir`, `Remove`, plus streaming `WatchDir` and watcher CRUD. **source
  read** — `packages/envd/spec/filesystem/filesystem.proto`, lines 7-20 and
  22-50. The guest HTTP API also has `GET/PUT /files` for download/upload and
  `POST /files/compose`. **source read** — `packages/envd/spec/envd.yaml`, lines
  341-440. How these internal guest routes map to compatible runtime products
  is **unverified**.
- **Egress.** Create/update network policy carries `allowOut` and `denyOut`;
  runtime updates use `PUT /sandboxes/{sandboxID}/network`.
  The spec accepts CIDRs, IPs, and domain names; allow entries take precedence.
  The known domain/port limitations (ports 80/443 and allow-list-only domain
  rules) are not stated in this pinned OpenAPI description and remain
  **unverified** here. **source read** — `spec/openapi.yml`, lines 726-745,
  783-796, 6263-6297.
- **Compatible API bases.** The OpenAPI gives only the cloud base above; whether
  CubeSandbox, SPACE ECW, or self-hosted runtimes share these routes and headers
  is **unverified**.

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
- **Execution and streams.** `execd` supports `POST /command` with command or
  argv and streams output as Server-Sent Events (`text/event-stream`);
  background command status/log routes are separate. Stateful bash sessions
  use `/session` and `/session/{sessionId}/run`, also with SSE output.
  **source read** — `specs/execd-api.yaml`, lines 411-510, 293-374.
- **PTY and input.** The execd operation set has no stdin-send, PTY, resize,
  signal, or WebSocket attach method. Isolated-session run explicitly says stdin
  is `/dev/null`. OpenSandbox plugin capability is therefore `pty=false`.
  **source read** — `specs/execd-api.yaml`, lines 411-510, 1944-1997, 3172.
- **Filesystem.** `execd` exposes file info/delete/permissions/move/search/
  replace/upload/download and directory list/create/delete operations.
  **source read** — `specs/execd-api.yaml`, lines 609-895, 985-1098.
- **Egress.** Lifecycle create has `networkPolicy`; runtime policy is
  `GET/PUT/PATCH/DELETE /sandboxes/{sandboxId}/networkpolicy`. The separate
  egress API exposes `/policy`; its `defaultAction` and egress rules express
  target/action policy. **source read** — `specs/sandbox-lifecycle.yml`, lines
  54-250, 683-744; `specs/egress-api.yaml`, lines 1-210.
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
- **Lifecycle and IDs.** Create/list/get/update/delete use `/v1/devboxes` and
  `/v1/devboxes/{id}`; status waiting uses `/wait_for_status`; suspend/resume
  use `/suspend` and `/resume`; shutdown uses `/shutdown`. The object identifier
  is `id`. **source read** — SDK
  `src/runloop_api_client/resources/devboxes/devboxes.py`, lines 160-280,
  300-420, 540-610, 1400-1518, 1670-1700; returned shape in
  `src/runloop_api_client/types/devbox_view.py`.
- **Metadata and filtering.** `metadata` is set on create/update, but list
  filters on status and pagination only. Metadata-key filters in this resource
  apply to disk snapshots, not Devbox list. **source read** — SDK
  `resources/devboxes/devboxes.py`, lines 160-280, 330-375, 540-610,
  1235-1300.
- **Process and PTY.** Command operations include execute, execute_async, and
  execute_sync. The PTY resource provides `GET /pty/{session_name}` bootstrap
  with optional cols/rows, returning `connect_url`; its documentation specifies
  raw binary terminal frames on the WebSocket data plane. `POST
  /pty/{session_name}/control` supports resize, signal, and close. PTY session
  names are client-chosen. **source read** — SDK `resources/pty.py`, lines
  34-120, 140-220; CLI `src/lib/pty-client.ts`, lines 92-120, 135-220.
- **Tunnel details.** CLI creates a PTY tunnel with `POST
  /v1/devboxes/{id}/create_pty_tunnel`, bearer auth, and builds a public host of
  `https://13-{tunnel_key}.tunnel.<domain>`. The Python SDK exposes both
  `devboxes.create_pty_tunnel` and the PTY connect contract that returns the
  WebSocket data-plane path; the CLI shows how it combines them. **source read**
  — SDK `resources/devboxes/devboxes.py`, lines 734-777; SDK
  `resources/pty.py`, lines 34-75; CLI `src/lib/pty-client.ts`, lines 92-120;
  `src/utils/config.ts`, lines 122-125. The PTY tunnel hostname/API behavior
  has not been live-confirmed. **unverified** for deployed service behavior.
- **Filesystem.** SDK exposes upload/download/read/write file operations under
  `/v1/devboxes/{id}`. **source read** — SDK
  `resources/devboxes/devboxes.py`, lines 830-860, 1320-1360, 1720-1760,
  3650-3680.
- **Egress and snapshots.** The inspected SDK source pins the lifecycle and PTY
  shapes, but this audit did not settle a devbox egress policy endpoint or its
  expressiveness. Disk snapshot create/list/delete methods exist; snapshot
  metadata can be filtered, but this does not establish Devbox metadata
  filtering. **source read** — SDK `resources/devboxes/devboxes.py`, lines
  1235-1300, 1530-1640, 2570-2600, 3330-3410. Egress policy: **unverified**.

## Modal

**Pinned source.** `modal-labs/modal-client`, commit
[`4b77ab0`](https://github.com/modal-labs/modal-client/commit/4b77ab0ef83a1e5b380141969668d7e2d7d06aa4).

- **Base and auth.** The SDK is an authenticated Modal client using its RPC
  client and token/config flow; this source inspection did not establish a
  stable sandbox API base URL, a supported API-base override, or a single HTTP
  auth-header contract. **unverified** — `py/modal/client.py`, lines 120-170,
  220-270, 350-460.
- **Lifecycle, IDs, metadata.** SDK supports `Sandbox.create`, `Sandbox.from_id`,
  `Sandbox.list`, `status`, tags at create and through `set_tags`, and
  `terminate`.
  Listing can filter by app and tags; the public sandbox identifier is the
  Modal object ID. Snapshot/pause/resume behavior exposed by the inspected
  source is experimental or limited: filesystem snapshot methods exist,
  `_experimental_pause`/`_experimental_resume` are marked experimental, and
  memory snapshot enablement is `_experimental_enable_snapshot`. **source
  read** — `py/modal/sandbox/_sandbox.py`, lines 197-232, 571-585, 658-680,
  830-930, 1044-1095, 1398-1425.
- **Process and PTY.** `Sandbox.exec` accepts command args, streaming stdout and
  stderr, text or bytes, and `pty=True`; with PTY, stdout and stderr are
  multiplexed to stdout. `Sandbox.create(pty=True)` enables the initial shell
  PTY. **source read** — `py/modal/sandbox/_sandbox.py`, lines 197-232,
  1154-1217; `py/modal/container_process.py` for returned process streams.
  The SDK source inspected here does not specify a separate remote resize or
  signal endpoint for the sandbox exec PTY. **unverified**.
- **Egress.** Current SDK supports IP CIDR, TLS domain, HTTPS domain/header,
  and ordered outbound routes through `OutboundPolicy`; it is not CIDR-only.
  Legacy `outbound_cidr_allowlist` and `outbound_domain_allowlist` remain.
  **source read** — `py/modal/sandbox/_sandbox.py`, lines 210-230, 270-280,
  702-760; `py/modal/_outbound_policy.py`, lines 92-110, 154-240, 300-370.
- **Unsettled wire details.** Modal's Sandbox API is abstracted behind SDK RPC
  internals, so exact sandbox create/get/list/delete endpoints, raw stream
  encoding, filesystem wire methods, and auth headers are **unverified** by
  this source-level review. Snapshot filesystem SDK methods are present, but a
  portable standalone sandbox snapshot lifecycle was not established.
