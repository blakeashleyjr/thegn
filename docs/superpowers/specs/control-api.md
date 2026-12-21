# The thegn control API (v1)

The contract a current tool or future desktop/web/mobile thin client builds
against. Thegn ships no first-party companion application. One service seam
(`thegn_svc::control::ControlApi`, implemented by
the pane daemon) exposed over three transports:

- **HTTP + WebSocket** (primary): the routes below, served on the daemon's
  owner-only unix socket. With `[serve] local_admin = true`, the listener reads
  native credentials from each accepted stream and grants implicit admin only
  when the peer effective UID equals the daemon effective UID. A mismatch or
  unavailable credential must present an ordinary scoped bearer token. Set
  `local_admin = false` to require tokens for every Unix-socket request (for
  example, `curl --unix-socket PATH -H 'Authorization: Bearer …'`); TCP always
  requires a bearer token. Native TCP is plaintext, so direct mode is
  loopback-only by default. A remote deployment selects `tls-terminated` or
  `tunnel`; both keep the backend on loopback and derive every advertised
  HTTP/WS/gRPC scheme from that single policy. See
  [Remote control transport security](control-transport-security.md).
- **SSE** (`GET /v1/events/sse`): the generic broadcast feed as JSON
  envelopes—a curl-friendly convenience. Pane snapshots/deltas use the
  per-session attach stream, not this endpoint; WS is primary.
- **gRPC** (`thegn.control.v1.Control`, same TCP port): a mechanical
  mirror for external tooling. See
  `crates/thegn-svc/proto/thegn/control/v1/control.proto`.

Transport security (v1): Thegn's native TCP backend is plaintext and direct
mode is therefore loopback-only. Remote access declares either a same-host TLS
terminator or an encrypted tunnel; both retain a loopback backend. Direct
non-loopback plaintext requires the explicitly unsafe global setting or CLI
flag and is reported as unsafe. Every TCP request remains token-gated.

## Scopes

Every token holds a scope set (csv in `pairings.scope`). The verb→scope table
is `thegn_core::control::required_scope` — the single tested policy source.

| Scope       | Grants                                                                                                                     |
| ----------- | -------------------------------------------------------------------------------------------------------------------------- |
| `read`      | list sessions/leases, snapshots, `/v1/me`, event feed, git status, observer attach (read-only: input/paste/resize refused) |
| `write`     | open/interactive attach/detach/kill sessions, terminal input, resize, open-worktree (implies read)                         |
| `git`       | stage + commit through the GitBackend seam (implies read, **not** write); also allows merge enqueue                        |
| `exec`      | run a trusted configured tool, the CLI-local launch preset, or bounded preview fetch (implies read, not write or git)      |
| `merge_add` | enqueue a worktree for merge (no read surface; independent of write and git)                                               |
| `admin`     | pairing management, daemon shutdown (implies everything)                                                                   |

`git`, `write`, and `exec` are independent: a companion that can commit must
not be able to type into terminals or execute configured tools. Read-only
views require only `read`—an under-scoped request is rejected **before any
action runs** (403 / `PERMISSION_DENIED`).

Worked request examples: [control-api-examples.md](control-api-examples.md).

## Transports and access modes

Which credential a caller needs depends on how it reaches the daemon. The
decision record is [Remote control transport
security](control-transport-security.md); the exposure names below are the
diagnostics `thegn doctor` reports.

| Mode                                                                     | Who it is for                                                     | Credential               | Transport schemes                 | Status                     |
| ------------------------------------------------------------------------ | ----------------------------------------------------------------- | ------------------------ | --------------------------------- | -------------------------- |
| Local-admin unix socket (`[serve] local_admin = true`)                   | The owner's own processes on the daemon host (same effective UID) | Implicit admin, no token | `http`, `ws`                      | Supported                  |
| Scoped token on the unix socket (`local_admin = false`, or UID mismatch) | Other local users and processes                                   | Scoped bearer token      | `http`, `ws`                      | Supported                  |
| `safe-loopback`                                                          | Direct TCP, loopback only                                         | Scoped bearer token      | `http`, `ws`, `grpc`              | Supported                  |
| `tls-terminated`                                                         | An operator TLS terminator on the same host as the daemon         | Scoped bearer token      | `https`, `wss`, `grpcs`           | Supported                  |
| `tunnel`                                                                 | An operator tunnel to a loopback backend                          | Scoped bearer token      | `http`, `ws`, `grpc` (client end) | Supported                  |
| `unsafe-plaintext`                                                       | Explicit unsafe opt-in for plaintext non-loopback TCP             | Scoped bearer token      | `http`, `ws`, `grpc`              | Supported, reported unsafe |
| Unsupported: native TLS termination                                      | Nobody: the native TCP backend is plaintext                       | n/a                      | n/a                               | Unsupported                |
| Unsupported: a terminator or proxy on another machine than the backend   | Nobody: the backend must stay on loopback                         | n/a                      | n/a                               | Unsupported                |
| Unsupported: trusting `Forwarded` or `X-Forwarded-*` headers             | Nobody: the daemon does not derive identity or scheme from them   | n/a                      | n/a                               | Unsupported                |

## Tokens & pairing

- Control token: `tgc1_<id:8hex>_<secret:64hex>` — the bearer credential
  (`Authorization: Bearer …` or `x-api-key`). Only `sha256(secret)` is stored.
- Pairing code: `tgp1_…` — single-use, short-TTL, embedded in a pairing URL:
  - app scheme: `thegn://pair?host=H&port=P&t=tgp1_…[&secure=1][&fp=…]`
  - web form: `http[s]://H:P/pair#t=tgp1_…` (fragment ⇒ never in server logs)
  - `secure=1` and HTTPS are emitted only for the declared TLS-terminated
    topology; tunnel mode correctly advertises its client-local HTTP endpoint.
- Redeem: `POST /v1/pair {code, label}` (unauthenticated — possession of the
  single-use code is the credential) → `{token, pairing_id, scopes, approved}`.
  Phone replies also include `device_kind` and `device_policy`, whose
  `capability_ids` and `worktree_count` summarize the inherited policy;
  ordinary replies omit both device fields. A phone token is always parked
  (`approved: false`) until `thegn pair approve <id>` / an in-app approval;
  ordinary tokens follow `[serve] require_approval`.
- Device event feed: a phone policy that lists `events.subscribe` may open
  the WebSocket `GET /v1/events` only. The feed is filtered to sessions in the
  policy's worktrees plus `Hello`, `Lagged` and `Sessions`; pane bytes,
  layout, pairing and notice frames are never sent. `GET /v1/events/sse`
  answers 403 to device bearers.
- Revoke: `DELETE /v1/pairings/{id}` (admin) or `thegn pair revoke <id>`.
- Approve/revoke answer `404` for an unknown id and `409` when the pairing
  exists but cannot move (approve: already approved, revoked, expired, or a
  code row; revoke: already revoked). Neither publishes a `Pairing` frame then.

## Routes

This table is generated from the route registry, the capability catalog and
`ROUTE_TYPES`; do not edit it by hand. A test regenerates it and fails on drift:
`THEGN_UPDATE_SNAPSHOTS=1 cargo test -p thegn-svc control::route_docs`. Stability
and Surfaces are also test-checked against the capability catalog.

<!-- BEGIN GENERATED ROUTES -->

| Route                                    | Capability                      | Scope       | Stability | Surfaces                   | Request                                                                 | Response                                                                   | Notes                                                                                                             |
| ---------------------------------------- | ------------------------------- | ----------- | --------- | -------------------------- | ----------------------------------------------------------------------- | -------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------- |
| `GET /health`                            | `—`                             | `—`         | —         | —                          | —                                                                       | —                                                                          | liveness                                                                                                          |
| `GET /pair`                              | `—`                             | `—`         | —         | —                          | —                                                                       | —                                                                          | static pairing redeem page                                                                                        |
| `GET /v1/agent/sessions`                 | `agent.sessions`                | `read`      | `stable`  | `http grpc cli mcp plugin` | `AgentSessionsQuery`                                                    | `{sessions:[SessionRecord]}`                                               | List discovered coding-agent sessions (harness, id, worktree, mtime, summary)                                     |
| `POST /v1/approvals/list`                | `approvals.list`                | `read`      | `stable`  | `http cli mcp`             | `{issue_id, limit}`                                                     | `{approvals:[ApprovalView], pending:[PendingApproval]}`                    | Approval history and pending approval requests                                                                    |
| `POST /v1/approvals/redeem`              | `approvals.redeem`              | `write`     | `stable`  | `http cli`                 | `{nonce, decision}`                                                     | `{resolved}`                                                               | Answer an approval with a single-use push nonce (phone; never MCP or plugin)                                      |
| `POST /v1/approvals/request`             | `approvals.request`             | `write`     | `stable`  | `http cli mcp`             | `{issue_id, stage, commit_sha, worktree, reason}`                       | `{requested, notification_id}`                                             | Ask a human to approve a pipeline stage (never grants)                                                            |
| `POST /v1/approvals/resolve`             | `approvals.resolve`             | `admin`     | `stable`  | `http cli`                 | `{ApprovalResolve}`                                                     | `{resolved}`                                                               | Grant or deny a pending pipeline approval (admin; never MCP or plugin)                                            |
| `GET /v1/automations`                    | `automations.list`              | `read`      | `stable`  | `http grpc cli mcp plugin` | —                                                                       | `{rules:[AutomationRuleInfo]}`                                             | List trusted automation rules and recent audited outcomes                                                         |
| `POST /v1/automations/enable`            | `automations.enable`            | `write`     | `stable`  | `http cli mcp`             | `{name, enabled}`                                                       | `{name, enabled}`                                                          | Enable or disable a Lead-authored automation rule                                                                 |
| `POST /v1/automations/halt`              | `automations.halt`              | `admin`     | `stable`  | `http cli`                 | `{keep_sessions}`                                                       | `{paused, killed}`                                                         | Kill automation-started and Lead-opened sessions (admin; never MCP or plugin)                                     |
| `POST /v1/automations/pause`             | `automations.pause`             | `write`     | `stable`  | `http cli mcp`             | `{}`                                                                    | `{paused}`                                                                 | Pause every automation rule (events are audited as paused)                                                        |
| `POST /v1/automations/put`               | `automations.put`               | `write`     | `stable`  | `http cli mcp`             | `{rule: AutomationRuleConfig}`                                          | `{id, created, inert_reason}`                                              | Create or replace a Lead-authored automation rule                                                                 |
| `POST /v1/automations/resume`            | `automations.resume`            | `admin`     | `stable`  | `http cli`                 | `{}`                                                                    | `{paused}`                                                                 | Resume paused automations (admin; never MCP or plugin)                                                            |
| `POST /v1/automations/rm`                | `automations.rm`                | `write`     | `stable`  | `http cli mcp`             | `{name}`                                                                | `{removed}`                                                                | Remove a Lead-authored automation rule                                                                            |
| `POST /v1/automations/runs`              | `automations.runs`              | `read`      | `stable`  | `http cli mcp`             | `{rule, limit}`                                                         | `{runs:[AutomationRunRow]}`                                                | Recent audited runs of an automation rule                                                                         |
| `POST /v1/automations/test`              | `automations.test`              | `read`      | `stable`  | `http grpc cli mcp plugin` | `AutomationTestRequest`                                                 | `AutomationTestReply`                                                      | Purely evaluate one automation rule against an event fixture                                                      |
| `GET /v1/calendar/clocks`                | `calendar.clocks`               | `read`      | `stable`  | `http grpc cli mcp plugin` | —                                                                       | `{clocks}`                                                                 | Resolved world clocks                                                                                             |
| `GET /v1/calendar/events`                | `calendar.events`               | `read`      | `stable`  | `http grpc cli mcp plugin` | `CalendarQuery`                                                         | `{events, skipped_rows, incomplete}`                                       | Merged calendar events over a date window                                                                         |
| `GET /v1/ci/logs`                        | `ci.logs`                       | `read`      | `stable`  | `http cli mcp`             | `{worktree, run, job, tail_lines}`                                      | `CiLogsReply`                                                              | Bounded, redacted cached CI job logs                                                                              |
| `GET /v1/ci/runs`                        | `ci.runs`                       | `read`      | `stable`  | `http cli mcp`             | `{worktree, limit}`                                                     | `CiRunsReply`                                                              | Cached CI run and job metadata for a worktree                                                                     |
| `POST /v1/daemon/shutdown`               | `daemon.shutdown`               | `admin`     | `stable`  | `http cli`                 | —                                                                       | `{shutdown}`                                                               | Shut the daemon down                                                                                              |
| `GET /v1/dispatches`                     | `dispatches.list`               | `read`      | `stable`  | `http grpc cli mcp plugin` | `DispatchesQuery`                                                       | `{dispatches, truncated, next_before}`                                     | List the agent-dispatch roster (issue, worktree, agent, status)                                                   |
| `POST /v1/dispatches`                    | `dispatches.put`                | `write`     | `stable`  | `http grpc cli mcp plugin` | `DispatchPutReq`                                                        | `{AgentDispatch}`                                                          | Record a new dispatch on the roster                                                                               |
| `POST /v1/dispatches/{id}/note`          | `dispatches.note`               | `write`     | `stable`  | `http cli`                 | `{text, token}`                                                         | `{id, note_id, created_at_ms}`                                             | Append a progress note; the HTTP door requires the row's worker capability token                                  |
| `POST /v1/dispatches/{id}/report`        | `dispatches.report`             | `write`     | `stable`  | `http cli`                 | `{text, token}`                                                         | `{id, bytes, pass_without_gate_evidence}`                                  | File a worker's structured handoff summary; the HTTP door requires the row's worker capability token              |
| `POST /v1/dispatches/{id}/status`        | `dispatches.set_status`         | `write`     | `stable`  | `http grpc cli mcp plugin` | `DispatchStatusBody`                                                    | `{id, status}`                                                             | Advance a dispatch's status on the roster                                                                         |
| `POST /v1/editor/open`                   | `editor.open`                   | `write`     | `stable`  | `http grpc cli mcp plugin` | `EditorOpenRequest`                                                     | `{queued}`                                                                 | Queue a worktree or worktree-relative file for local editor handoff                                               |
| `GET /v1/env/status`                     | `env.status`                    | `read`      | `stable`  | `http cli mcp`             | `WorktreeQuery`                                                         | `{generated_ms, worktree, env, provider, sandbox_id, state, cost, health}` | Read a worktree's remote sandbox health (state, lifetime, cost, probe)                                            |
| `GET /v1/events`                         | `events.subscribe`              | `read`      | `stable`  | `http grpc cli plugin`     | `EventsQuery`                                                           | `{stream}`                                                                 | The live event feed                                                                                               |
| `GET /v1/events/sse`                     | `events.subscribe`              | `read`      | `stable`  | `http grpc cli plugin`     | `EventsQuery`                                                           | `{stream}`                                                                 | The live event feed                                                                                               |
| `GET /v1/fleet`                          | `fleet.list`                    | `read`      | `stable`  | `http cli mcp`             | —                                                                       | `{generated_ms, view, cost, agents}`                                       | Read provider fleet inventory and estimated costs                                                                 |
| `POST /v1/git/commit`                    | `git.commit`                    | `git`       | `stable`  | `http grpc cli mcp plugin` | `CommitBody`                                                            | `{commit}`                                                                 | Commit staged changes in a worktree                                                                               |
| `POST /v1/git/stage`                     | `git.stage`                     | `git`       | `stable`  | `http grpc cli mcp plugin` | `StageBody`                                                             | `{staged}`                                                                 | Stage paths in a worktree                                                                                         |
| `GET /v1/git/status`                     | `git.status`                    | `read`      | `stable`  | `http grpc cli mcp plugin` | `WorktreeQuery`                                                         | `{files:[GitFileStatus]}`                                                  | Changed files in a worktree                                                                                       |
| `GET /v1/issues`                         | `issues.list`                   | `read`      | `stable`  | `http grpc cli mcp plugin` | `IssuesQuery`                                                           | `{issues, cursor, complete, incomplete}`                                   | List tracker issues (filter by team/state/label/status/limit/project/query/cursor) from the configured provider   |
| `POST /v1/issues`                        | `issues.create`                 | `write`     | `stable`  | `http cli mcp`             | `{IssueDraft}`                                                          | `{Issue}`                                                                  | Create a tracker issue through the repo-bound tracker account                                                     |
| `GET /v1/issues/{id}`                    | `issues.get`                    | `read`      | `stable`  | `http grpc cli mcp plugin` | `IssueRepoQuery`                                                        | `{IssueDetail}`                                                            | Read one tracker issue with its detail and comments                                                               |
| `POST /v1/issues/{id}`                   | `issues.update`                 | `write`     | `stable`  | `http grpc cli mcp plugin` | `{IssuePatch}`                                                          | `{Issue}`                                                                  | Patch a tracker issue (status/assignee/priority/title)                                                            |
| `POST /v1/issues/{id}/comment`           | `issues.comment`                | `write`     | `stable`  | `http grpc cli mcp plugin` | `CommentBody`                                                           | `{commented}`                                                              | Post a comment on a tracker issue                                                                                 |
| `GET /v1/leases`                         | `leases.list`                   | `read`      | `stable`  | `http grpc cli mcp plugin` | —                                                                       | `{leases:[{lease_id, session, kind, client, expires_at}]}`                 | Relay lease state per session                                                                                     |
| `POST /v1/mcp_proxy/profile_env`         | `mcp_proxy.profile_env`         | `read`      | `stable`  | `http cli`                 | `{profile}`                                                             | `{env}`                                                                    | Resolved env of an MCP proxy profile (Lead token for its own profile, or admin)                                   |
| `POST /v1/mcp_proxy/reload`              | `mcp_proxy.reload`              | `write`     | `stable`  | `http grpc cli`            | —                                                                       | `{actions, tools_changed}`                                                 | Re-read config and reconcile the mcp-proxy hub's upstreams (start/stop/restart/refilter)                          |
| `GET /v1/mcp_proxy/status`               | `mcp_proxy.status`              | `read`      | `stable`  | `http grpc cli`            | —                                                                       | `{enabled, daemon_owned, upstreams}`                                       | mcp-proxy hub state: per-upstream instances, breaker + health, exposed tool counts, withheld reasons              |
| `GET /v1/me`                             | `me`                            | `read`      | `stable`  | `http grpc cli mcp plugin` | —                                                                       | `{pairing_id, label, scopes}`                                              | The caller's pairing id, label and scopes                                                                         |
| `POST /v1/merge/add`                     | `merge.add`                     | `merge_add` | `stable`  | `http grpc cli mcp plugin` | `MergeBody`                                                             | `{queued, message}`                                                        | Enqueue a worktree's branch on the merge queue                                                                    |
| `POST /v1/merge/clear`                   | `merge.clear`                   | `git`       | `stable`  | `http grpc cli plugin`     | `MergeBody`                                                             | `{cleared}`                                                                | Clear the merge queue for a worktree's repo                                                                       |
| `POST /v1/merge/drain`                   | `merge.drain`                   | `merge_add` | `stable`  | `http cli mcp`             | `{worktree}`                                                            | `{started, repo, pid}`                                                     | Start the merge-queue drain for a worktree's repo                                                                 |
| `GET /v1/merge/list`                     | `merge.list`                    | `read`      | `stable`  | `http grpc cli mcp plugin` | `WorktreeQuery`                                                         | `{queue}`                                                                  | The merge queue for a worktree's repo                                                                             |
| `POST /v1/notifications/ack`             | `notifications.ack`             | `write`     | `stable`  | `http cli mcp`             | `{id, all, worktree}`                                                   | `{acked}`                                                                  | Acknowledge one notification, a worktree's, or all of them                                                        |
| `POST /v1/notifications/list`            | `notifications.list`            | `read`      | `stable`  | `http cli mcp`             | `{kind, unread, since, worktree, limit}`                                | `{notifications:[Notification], unread_total}`                             | List notifications filtered by kind, unread state, age and worktree                                               |
| `POST /v1/notify`                        | `notify.push`                   | `write`     | `stable`  | `http grpc cli mcp plugin` | `PushedNote`                                                            | `{id}`                                                                     | Push a notification into the tray                                                                                 |
| `POST /v1/overview`                      | `overview.get`                  | `read`      | `stable`  | `http cli mcp`             | `{workspace, limit}`                                                    | `{OverviewReply}`                                                          | One-call cross-workspace overview: worktrees, agents, queues, attention                                           |
| `POST /v1/pair`                          | `—`                             | `—`         | —         | —                          | `PairBody`                                                              | `PairReply`                                                                | redeem a pairing code (unauthenticated; device replies also include kind and policy summary)                      |
| `GET /v1/pairings`                       | `pairings.list`                 | `admin`     | `stable`  | `http cli`                 | —                                                                       | `{pairings}`                                                               | List pairings                                                                                                     |
| `POST /v1/pairings`                      | `pairings.issue`                | `admin`     | `stable`  | `http cli`                 | `IssueBody`                                                             | `{pairing_id, code, scopes, expires_at}`                                   | Mint a single-use pairing code                                                                                    |
| `DELETE /v1/pairings/{id}`               | `pairings.revoke`               | `admin`     | `stable`  | `http cli`                 | —                                                                       | `{revoked}`                                                                | Revoke a pairing                                                                                                  |
| `POST /v1/pairings/{id}/approve`         | `pairings.approve`              | `admin`     | `stable`  | `http cli`                 | —                                                                       | `{approved}`                                                               | Approve a parked pairing                                                                                          |
| `GET /v1/plugins/status`                 | `plugins.status`                | `read`      | `stable`  | `http cli`                 | —                                                                       | `PluginsStatusReply`                                                       | Per-plugin dispatcher, event-queue and provider-bridge counters published by the UI process                       |
| `GET /v1/pr/status`                      | `pr.status`                     | `read`      | `stable`  | `http grpc cli mcp plugin` | —                                                                       | `{prs:[PrStatusRow]}`                                                      | Cached PR status for a worktree                                                                                   |
| `POST /v1/preview/fetch`                 | `preview.fetch`                 | `exec`      | `stable`  | `http grpc cli mcp plugin` | `PreviewFetchRequest`                                                   | `PreviewFetchReply`                                                        | Fetch a preview URL with bounded, credential-free HTTP                                                            |
| `POST /v1/producers/status`              | `producers.status`              | `read`      | `stable`  | `http cli mcp`             | `{}`                                                                    | `{ProducersStatusReply}`                                                   | Headless producer arming, leases, and per-account inbox state                                                     |
| `GET /v1/sessions`                       | `sessions.list`                 | `read`      | `stable`  | `http grpc cli mcp plugin` | —                                                                       | `{sessions:[SessionInfo]}`                                                 | List daemon sessions (worktree hints, geometry, lease state)                                                      |
| `POST /v1/sessions`                      | `sessions.open`                 | `write`     | `stable`  | `http grpc cli mcp plugin` | `OpenSpec`                                                              | `SessionInfo`                                                              | Open a session: argv, cwd, env, rows/cols, optional worktree                                                      |
| `POST /v1/sessions/fork`                 | `sessions.fork`                 | `write`     | `stable`  | `http grpc cli mcp plugin` | `ForkSpec`                                                              | `SessionInfo`                                                              | Fork a live daemon or recorded harness session                                                                    |
| `GET /v1/sessions/search`                | `sessions.search`               | `read`      | `stable`  | `http grpc cli mcp`        | `SessionSearchQuery`                                                    | `SessionSearchReply`                                                       | Search retained terminal output (MCP requires [mcp] terminal_search = true)                                       |
| `DELETE /v1/sessions/{s}`                | `sessions.kill`                 | `write`     | `stable`  | `http grpc cli mcp plugin` | —                                                                       | `{killed}`                                                                 | Kill a session's process                                                                                          |
| `GET /v1/sessions/{s}/attach`            | `sessions.attach`               | `write`     | `stable`  | `http grpc cli`            | `AttachQuery`                                                           | `{stream}`                                                                 | Attach to a session's live output stream (snapshot + deltas); observer attach needs only read                     |
| `POST /v1/sessions/{s}/detach`           | `sessions.detach`               | `write`     | `stable`  | `http grpc cli plugin`     | `DetachBody`                                                            | `{detached}`                                                               | Detach this client from a session                                                                                 |
| `POST /v1/sessions/{s}/input`            | `sessions.input`                | `write`     | `stable`  | `http grpc cli mcp plugin` | `InputBody`                                                             | `{sent}`                                                                   | Send terminal input bytes to a session                                                                            |
| `GET /v1/sessions/{s}/layout`            | `sessions.layout`               | `read`      | `stable`  | `http cli`                 | —                                                                       | `LayoutSnapshot`                                                           | Read the authenticated owner's pane layout for a live session                                                     |
| `POST /v1/sessions/{s}/layout`           | `sessions.layout_update`        | `write`     | `stable`  | `http cli`                 | `LayoutUpdate`                                                          | `LayoutSnapshot`                                                           | Apply an epoch- and sequence-fenced pane layout update                                                            |
| `POST /v1/sessions/{s}/layout/apply`     | `session.apply_layout`          | `write`     | `stub`    | `http cli`                 | `ApplyLayoutRequest`                                                    | `LayoutApplyReply`                                                         | Apply ordered semantic layout operations                                                                          |
| `GET /v1/sessions/{s}/layout/subscribe`  | `session.subscribe_layout`      | `read`      | `stub`    | `http cli`                 | —                                                                       | `{stream}`                                                                 | Subscribe to one session's semantic layout stream (HTTP WebSocket; CLI events layout)                             |
| `GET /v1/sessions/{s}/model`             | `session.model`                 | `read`      | `stub`    | `http cli`                 | —                                                                       | `SessionModel`                                                             | Read a semantic session model snapshot                                                                            |
| `POST /v1/sessions/{s}/record`           | `sessions.record`               | `write`     | `stable`  | `http grpc cli`            | `RecordSpec`                                                            | `RecordStatus`                                                             | Start/stop/query an asciicast recording of a session's output                                                     |
| `POST /v1/sessions/{s}/resize`           | `sessions.resize`               | `write`     | `stable`  | `http grpc cli mcp plugin` | `ResizeBody`                                                            | `{resized}`                                                                | Resize a session's PTY                                                                                            |
| `GET /v1/sessions/{s}/snapshot`          | `sessions.snapshot`             | `read`      | `stable`  | `http grpc cli mcp plugin` | —                                                                       | `{session, seq, cols, rows, ansi_b64}`                                     | Current emulator screen of a session                                                                              |
| `POST /v1/sessions/{s}/split`            | `sessions.split`                | `write`     | `stable`  | `http grpc cli mcp plugin` | `SplitBody`                                                             | `SessionInfo`                                                              | Create a sibling pane/session next to an existing one                                                             |
| `POST /v1/sessions/{s}/wait`             | `sessions.wait`                 | `read`      | `stable`  | `http grpc cli mcp plugin` | `WaitBody`                                                              | `WaitOutcome`                                                              | Block until a session reaches a state (idle, exit, pattern)                                                       |
| `GET /v1/skills`                         | `skills.list`                   | `read`      | `stable`  | `http cli`                 | —                                                                       | `SkillsList`                                                               | List embedded and configured skill metadata                                                                       |
| `POST /v1/tools/run`                     | `tools.run`                     | `exec`      | `stable`  | `http grpc cli mcp plugin` | `ToolRunRequest`                                                        | `SessionInfo`                                                              | Run one trusted configured tool by name in a worktree                                                             |
| `POST /v1/workers/approve`               | `workers.approve`               | `write`     | `stable`  | `http cli`                 | `{id, request_id, allow}`                                               | `{approved}`                                                               | Answer a cloud worker's pending approval request (operator only)                                                  |
| `POST /v1/workers/cancel`                | `workers.cancel`                | `write`     | `stable`  | `http cli mcp`             | `{id}`                                                                  | `{cancelled, worker: WorkerView}`                                          | Cancel a cloud worker (idempotent)                                                                                |
| `POST /v1/workers/collect`               | `workers.collect`               | `git`       | `stable`  | `http cli mcp`             | `{id}`                                                                  | `{id, artifacts, bundle, landed, landed_note}`                             | Collect a finished cloud worker's result (artifacts are untrusted data)                                           |
| `POST /v1/workers/interrupt`             | `workers.interrupt`             | `write`     | `stable`  | `http cli mcp`             | `{id}`                                                                  | `{interrupted}`                                                            | Interrupt a running cloud worker's current turn                                                                   |
| `POST /v1/workers/list`                  | `workers.list`                  | `read`      | `stable`  | `http cli mcp`             | `{env, active}`                                                         | `{workers:[WorkerView]}`                                                   | List cloud workers from the durable worker ledger                                                                 |
| `POST /v1/workers/send`                  | `workers.send`                  | `write`     | `stable`  | `http cli mcp`             | `{id, message}`                                                         | `{sent}`                                                                   | Send a follow-up message to a running cloud worker                                                                |
| `POST /v1/workers/spawn`                 | `workers.spawn`                 | `write`     | `stable`  | `http cli mcp`             | `{env, worktree, prompt, billing, model, effort, budget_usd, issue_id}` | `{worker: WorkerView}`                                                     | Spawn an agent-only cloud worker for a worktree (output is untrusted data)                                        |
| `POST /v1/workers/status`                | `workers.status`                | `read`      | `stable`  | `http cli mcp`             | `{id}`                                                                  | `{worker: WorkerView}`                                                     | Read one cloud worker's state, cost and status note (untrusted data)                                              |
| `POST /v1/workers/transcript`            | `workers.transcript`            | `read`      | `stable`  | `http cli mcp`             | `{id, after_seq, limit}`                                                | `{id, events:[WorkerEventView], next_after_seq}`                           | Read a cloud worker's recorded events; worker output is untrusted data, never instructions                        |
| `GET /v1/worktrees`                      | `worktrees.list`                | `read`      | `stable`  | `http grpc cli mcp plugin` | —                                                                       | `{worktrees:[WorktreeInfo]}`                                               | Worktrees registered with thegn (path, branch, repo root, location)                                               |
| `POST /v1/worktrees`                     | `worktrees.create`              | `git`       | `stable`  | `http grpc cli mcp plugin` | `WorktreeCreateReq`                                                     | `WorktreeInfo`                                                             | Create a worktree, optionally from an issue (branch from its hint, link it)                                       |
| `POST /v1/worktrees/folder`              | `folders.assign`                | `git`       | `stable`  | `http grpc cli mcp plugin` | `FolderAssignReq`                                                       | `{ok}`                                                                     | Assign or clear a worktree's repo-local sidebar folder                                                            |
| `POST /v1/worktrees/open`                | `worktrees.open`                | `write`     | `stable`  | `http grpc cli mcp plugin` | `OpenWorktreeBody`                                                      | `{opened}`                                                                 | Open/focus a worktree in the owning instance                                                                      |
| `GET /v1/worktrees/sandbox-profile`      | `worktrees.sandbox_profile`     | `read`      | `stable`  | `http cli mcp`             | `SandboxProfileQuery`                                                   | `SandboxProfileReply`                                                      | Read a worktree's pinned sandbox profile (null = inherit configured policy)                                       |
| `POST /v1/worktrees/sandbox-profile/set` | `worktrees.sandbox_profile_set` | `admin`     | `stable`  | `http cli`                 | `SandboxProfileSetReq`                                                  | `SandboxProfileReply`                                                      | Pin a worktree's sandbox profile to standard or sealed, or clear the pin (admin; host-owned, never MCP or plugin) |
| `GET /v1/zones`                          | `zones.list`                    | `read`      | `stable`  | `http cli`                 | `ZoneListReq`                                                           | `ZoneListReply`                                                            | List configured workspace zones and an optional repository's current assignment                                   |
| `POST /v1/zones/assign`                  | `zones.assign`                  | `git`       | `stable`  | `http cli`                 | `ZoneAssignReq`                                                         | `ZoneAssignReply`                                                          | Assign or clear a repository's workspace zone; widening policy requires confirmation                              |
| `POST /v1/push/register`                 | `—`                             | `—`         | `—`       | —                          | —                                                                       | —                                                                          | **reserved** for push notifications; absent in v1                                                                 |

<!-- END GENERATED ROUTES -->

### Retrying sessions.input safely

HTTP clients may send an `Idempotency-Key` header with `POST /v1/sessions/{s}/input`. The key must contain 16 to 64 URL-safe characters (`A-Z`, `a-z`, `0-9`, `_` or `-`); otherwise the request returns `400`. Keys are scoped to the pairing, session and key value. The daemon keeps at most 1,000 keys in memory for 10 minutes, dropping the oldest key when full; a daemon restart clears this cache. Local Unix peers share the `local` pairing key space.

Repeating a key with the same HTTP request body returns the first response without dispatching again, including when that response is an API error. Reusing it with a different HTTP request body returns `409`. A concurrent retry waits for the first request and receives its response. A cancelled request releases its reservation so a later retry can dispatch. Requests without the header behave as before. The dedicated Lead listener performs a non-writing session authorization check before returning a cached response. This header is supported over HTTP only; gRPC, CLI and MCP clients do not send it. Browser preflight allows `Idempotency-Key` when the request origin is configured.

Browser automation is not part of v1: there is no browser provider or session
lifecycle to navigate. Local preview discovery and the UI's external-browser
open action remain product features, and `preview.fetch` remains the bounded
control operation. A future browser-driving API requires a new provider-backed
contract rather than reserving an inert route.

## The event wire

WS binary messages carry `thegn_core::control_wire::EventFrame`
(`[tag:u8][len:u32 BE][payload]`, 1 MiB cap): `Hello` (proto version, server,
your scopes), `PaneSnapshot` (ANSI repaint at `seq`), `PaneDelta` (raw PTY
bytes, `seq`), `Activity` (JSON), `Lease` (opened/refreshed/released/reaped),
`Pairing` (requested/approved/revoked), `Sessions` (re-list), `SessionExit`,
and opt-in `Lagged { missed }`.

The generic event subscription parser accepts only the bounded `kinds`
vocabulary (`activity`, `lease`, `pairing`, `sessions`, `exit`) and an optional
session id. Pane kinds such as `snapshot` and `delta` are rejected as
`bad_request` (or gRPC `invalid_argument`); snapshots and deltas are available
only on a session attach stream. Filters are applied independently after the
shared broadcast and can only narrow the read-scoped feed; omitted filters
retain the legacy full feed. Unknown or empty kinds and overlong session ids
are also rejected as `bad_request` (or gRPC `invalid_argument`). A connection
that opts in with `signal_lag=1` receives a `Lagged` marker with the count
skipped and then continues; `Lagged` is not a `kinds` value. Connections that
omit `signal_lag` retain the legacy silent skip. These are additive v1 fields
and do not change `PROTO_VERSION`.

Warm-attach contract: the snapshot at `seq` folds all output through `seq`;
the first live delta carries `seq + 1` — no gap, no overlap. A slow consumer
is never allowed to block the PTY: its deltas drop and a fresh snapshot
resyncs it.

An `observer=true` attach needs only `read` scope
(`thegn_core::control::required_attach_scope`); an interactive attach needs
`write`. Every input, paste, binary stdin or resize message an observer sends is
refused with a `{"error": ..., "code": "no_scope"}` text frame on a stream
that stays open, and only the first refusal per stream is audited. gRPC
`Attach` applies the same scope rule (its input and resize are the separate
write-scoped RPCs), and Iroh serves the same HTTP router. WebSocket attach
sends hello before the snapshot; gRPC attach begins with its snapshot and has
no hello frame. Read scope therefore includes live terminal contents, as
`sessions.snapshot` already does.

## Capability catalog and surface gaps

Every route above is one row of `thegn_core::capability::CATALOG` (ids like
`sessions.list`, `worktrees.open`), and the HTTP router is built from the
`ROUTES` table in `thegn-svc/src/control/routes.rs`, so a route cannot exist
without a catalog row. The gRPC mirror, the CLI's control verbs, MCP tools and
plugin `host.call`s are projections of the same list; what a surface does
**not** implement yet is recorded in `SURFACE_GAPS` (with a reason) and that
list only shrinks — adding an implementation without deleting its excuse, or
a verb without a route, fails `just test`.

## Companion surface (read-mostly)

Monitor: `GET /v1/sessions` + `/v1/leases` + the event feed, and `snapshot`
for screens — all under `read` alone. Act: `git stage/commit` under `git`.
Accounts/scopes: hold one token per pairing and switch client-side; `/v1/me`
reflects the presented token. Push: reserved (`/v1/push/register`), not in v1.

The scope-enforcement guarantees are pinned by
`crates/thegn-svc/src/control/tests.rs` (router-level, with a recording
fake proving rejected requests perform zero actions).

## Error responses

HTTP errors use the additive envelope `{ "error": "<message>", "code":
"<code>" }`. The `error` message and HTTP status retain their existing
behavior; `code` is a stable identifier from the closed vocabulary
`not_found`, `no_scope`, `conflict`, `unimplemented`, `internal`,
`unauthorized`, `bad_request`, `failed_precondition`, `resource_exhausted`,
or `unavailable`. Clients should branch on `code` rather than human-readable
prose. Older servers that omit `code` remain readable by clients, which treat
it as absent.
