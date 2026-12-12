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
