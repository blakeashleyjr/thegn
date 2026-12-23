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
  Device tokens are HTTP-only; gRPC refuses them with `UNAUTHENTICATED`
  (`invalid or revoked token`, indistinguishable from an unknown bearer).

Transport security (v1): Thegn's native TCP backend is plaintext and defaults
to loopback-only on both client and daemon. Remote access should use a
same-host TLS terminator or an encrypted SSH tunnel. A native client can opt
into `allow_plaintext_non_loopback` for a trusted private network such as a
tailnet; this sends the bearer token without transport encryption. Every TCP
request remains token-gated.

## Scopes

Every token holds a scope set (csv in `pairings.scope`). The verb→scope table
is `thegn_core::control::required_scope` — the single tested policy source.

| Scope       | Grants                                                                                                                                     |
| ----------- | ------------------------------------------------------------------------------------------------------------------------------------------ |
| `read`      | list sessions/leases, snapshots, `/v1/me`, event feed, git status, observer attach (read-only: input/paste/resize refused)                 |
| `write`     | open/interactive attach/detach/kill sessions, terminal input, resize, open-worktree (implies read)                                         |
| `git`       | stage + commit through the GitBackend seam (implies read, **not** write); also allows merge enqueue                                        |
| `exec`      | run a trusted daemon-configured launch entry, tool, the CLI-local launch preset, or bounded preview fetch (implies read, not write or git) |
| `merge_add` | enqueue a worktree for merge and start the merge-queue drain for its repository (no read surface; git and admin also satisfy it; a narrow `merge_add` token must carry the route-to-host binding for that exact worktree) |
| `admin`     | pairing management, daemon shutdown (implies everything)                                                                                   |

**`read` includes the live contents of every terminal.** A snapshot and an
observer attach deliver each session's screen, scrollback and live output, which
can contain secrets typed or echoed there (tokens, `read -s` neighbours, editor
buffers). "Read-only" means it cannot act, not that it cannot see. The `thegn
serve` banner and `thegn pair new` say so when they mint a read pairing, and a
pairing link should be treated like a screen-share. A narrower scope that serves
lists and status without terminal contents is an open owner decision; until one
exists, `read` is the narrowest grant.

`git`, `write`, and `exec` are independent: a companion that can commit must
not be able to type into terminals or execute configured tools. Read-only
views require only `read`—an under-scoped request is rejected **before any
action runs** (403 / `PERMISSION_DENIED`).

`sessions.attach` is the one verb whose scope depends on the request
(`thegn_core::control::required_attach_scope`): an observer attach
(`observer=true`) needs `read`, an interactive attach needs `write`. The routes
table below shows the interactive ceiling. Every transport applies the same
rule — HTTP/WebSocket and the local socket (which shares the router; a
same-user local caller is still implicit admin) and gRPC `Attach`.

Worked request examples: [control-api-examples.md](control-api-examples.md).

`actions.list` is a read-scoped registry of the native command palette. It
joins the host's `ACTION_SPECS` metadata with the reviewed
`test/action-routes.tsv` audit, so clients can display the same action labels,
groups, routes, targets and default chords as the terminal host. Runtime
binding overrides remain available through `bindings.list`. Each row includes
`invokable` for the routes implemented by this daemon and optional
`params_schema` when a typed argument schema is published.

`actions.invoke` accepts an action id plus typed parameters. It invokes only
actions classified as `Catalog(capability)` or `Session`; catalog dispatches
call the same service method as the named capability route. The request
requires `write`, and a catalog action independently requires the mapped
capability's scope. These are separate grants: `git` does not imply `write`,
so the rule is "all of", never a maximum. There is exactly one rule
(`thegn_proto::action_authz::action_requirements`) and one authorise-and-audit
step (`thegn_svc::control::action_authz::authorize_invoke`); the HTTP route and
the in-process `ControlHandle::invoke_action` both call it, so a git-only
token, a write-only token and a read token are refused identically over HTTP
and in-process (`no_scope`, naming the first scope the caller lacks). Refusals
for a route use stable `action_local`, `action_host_only` and
`action_catalog_missing` error codes; unknown ids use `not_found` and invalid
typed parameters use `bad_request`. Every attempt is audited with the action
id as its resource target (`actions.invoke`), and an authorised Catalog action
also writes the audit record of the verb it maps to (`git.sync`,
`worktrees.remove`, ...) naming the worktree, repository path or session it
acts on, as the direct route would. `move-item-up` and `move-item-down` pin
`direction` in the `sidebar.reorder` request; the daemon refuses a placement
that does not move the row that way (`bad_request`), and refuses a pinned
direction that also changes the worktree's folder.

`launch.catalog` returns the daemon's current launch-menu rows: configured
presets, agents and tools, plus the interactive shell. `launch.open` accepts
only an opaque catalog `id`, a registered worktree, terminal dimensions and
optional terminal-identity environment keys from
`SESSION_PROGRAM_ENV_ALLOWLIST`; the daemon resolves commands and configured
environment from its admitted config and reuses the TUI launch resolver. It
requires `exec`, and a preset may return multiple sessions with its split/tab
shape. Unknown ids are `not_found`; stale or refused launch configuration is
`failed_precondition`. `Hello.features` includes `launch.v1` when these routes
are available. The catalog describes server-side launch facts only:
bundled font faces and theme presets belong to the client, so thin clients
implement font switching and the theme builder locally.

`launch.open` requires `exec` because it runs a command the daemon's config
names, chosen by id. A raw `sessions.open` takes a caller-supplied argv at
`write` scope, which is strictly more power, so a `write` token already is
arbitrary command execution; `exec` here keeps the configured-command verbs
(`launch.preset`, `tools.run`, `launch.open`) on one scope and is not a
weaker gate than `sessions.open`. Tightening raw `sessions.open` to `exec` is a
separate, breaking decision. The catalog reply carries only `id`, `label`,
`kind`, a redacted `description` and `launchable`: never a command line, an
environment value or a member command of a preset, so a `read` token learns the
names the TUI picker shows and nothing that runs.

`search.query` (`read`) and `search.replace` (`git`) reuse the TUI's text-search
worker for registered local worktrees, with every dimension bounded: at most two
searches run at once (a third is `unavailable`); one 20 s wall-clock budget per
request (a query that hits it returns what it found with `truncated`; a
replacement plan that hits it is refused); files over 2 MiB, binary and non-UTF-8
files are skipped; `.git` is never searched and symlinks are never followed;
the query is at most 4 KiB, at most 16 include and 16 exclude globs of at most
256 bytes, each relative, free of `..` and with at most three wildcard groups; a
regex may record at most 16 capture groups (the engine is the linear-time
`regex` crate: no backtracking blow-up); a hit's `preview` is clipped to 256
bytes (`column` is the byte column in the full line); a page is at most 500
rows and the whole search keeps at most 2000 hits. A dropped client cancels the
walk at the next file, and the search slot is held until the work really ends.

A replacement is **preview, then apply**. The preview returns every
replacement and a `plan_id`: SHA-256 over the canonical worktree, every option
(length-prefixed) and, for each file with a hit, its path and the digest of the
exact bytes the hits were computed from. An apply sends the same options with
that `plan_id`; the daemon recomputes the plan from the files as they are now and
answers `failed_precondition` (nothing written) unless the ids are equal, then
stages EVERY file (confinement, no symlink at any component, canonical
containment, current bytes read without following a link, every drift snapshot
still holding, the replacement written beside its target) before renaming any.
Any file that fails staging refuses the whole plan and removes every staged
temp: **a plan is applied whole or not at all**. Only a rename failing in the
instant after staging can leave a partial result, and `files[]` in the reply
reports each file's outcome (`error` set on a file that was not written; every
later file is listed with an error and left untouched). A plan is limited to
1000 matches, 4 KiB of capture text per match, 8 KiB of replacement template and
a 768 KiB preview, and is refused (`resource_exhausted`) rather than truncated.
An apply holds the worktree's git-mutation reservation. It pokes
`panel:<id>:git`.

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

**The native client (`thegn-client`, the desktop GUI) and plaintext.** The
native transport has no TLS stack. It always allows a unix socket and a
loopback `http://` daemon. A plaintext `http://` target that is **not**
loopback (a tailnet or WireGuard address, a LAN host) is refused by default,
because the bearer token and every keystroke would cross the network
unencrypted; the same policy applies to `Endpoint::Web` and `Endpoint::Tcp`,
and `https://` is refused (use an operator TLS terminator in front of a
browser, or an SSH forward). The refusal is an `Unsupported` error whose text
names the three ways to opt in, on a link the owner trusts:
`TransportOptions { allow_plaintext_remote: true }` (with
`thegn_client::default_transport_with` / `Client::connect_with`), the GUI's
`--allow-plaintext-remote` flag, or `THEGN_ALLOW_PLAINTEXT_REMOTE=1`
(`TransportOptions::from_env`). The recipe that needs no opt-in is an SSH
forward: `ssh -N -L 8484:127.0.0.1:8484 host`, then point the GUI at
`http://127.0.0.1:8484`. The browser build ignores the option; its origin
policy decides what a page may reach.

## Tokens & pairing

The hosted web client defaults pairing tokens to tab-scoped `sessionStorage`.
`#remember=local` is the explicit opt-in to persistent `localStorage`. Its
static CSP allows connections only to its own origin and loopback. A deployment
hosting the page separately from the daemon must pin the daemon's exact origin
in a deployment-specific CSP header or build; do not use a generic `https:` or
`wss:` source.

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
- Device callers' snapshot, wait and input requests are limited to the policy's
  worktrees; input is limited to agent panes, and wait requires `timeout_ms`
  clamped to 0–30 seconds (negative values become 0).
- Revoke: `DELETE /v1/pairings/{id}` (admin) or `thegn pair revoke <id>`.
- Approve/revoke answer `404` for an unknown id and `409` when the pairing
  exists but cannot move (approve: already approved, revoked, expired, or a
  code row; revoke: already revoked). Neither publishes a `Pairing` frame then.
  Revoking a pairing code also revokes tokens redeemed from that code. When a
  daemon is reachable, the CLI uses the control API so live streams receive
  the revocation event; otherwise it updates the shared database and the
  stream's periodic re-check is the backstop.
  Revocation ends every stream the token holds — event (WebSocket, SSE and
  gRPC), view and attach — with a policy-violation close (`1008`, reason
  `credential revoked`) or, on gRPC, `UNAUTHENTICATED`. The pumps react to the
  `Pairing{Revoked}` frame, re-check the pairing before every input, resize
  and paste on an attach, and re-verify it every 15 s while a remote token holds
  the stream — so an out-of-process database revocation or an expiry still ends
  the stream within that period, and a missed frame cannot leave a revoked write
  token typing. Tickets it minted die with it. A local unix-socket peer has no
  pairing to revoke and no timer.
- A genuine token still awaiting operator approval (`[serve] require_approval`)
  is answered `401` with code `pending_approval` (gRPC: `UNAUTHENTICATED`, the
  message starting `pending_approval`), distinct from `unauthorized`, so a
  client keeps the token and waits. The distinction is made only after the
  presented secret matched, so it is not an oracle for guessers.

## Daemon-chosen programs and session ancestry

`sessions.open` normally runs a caller-named `argv`, resolved on the daemon's
`PATH` — a bare name the caller picked. A program the _daemon_ must run is not
safely expressible that way, so `OpenSpec.program` names it instead:

- `"program": "tui"` runs the daemon's own executable (the thegn TUI) with no
  arguments, talking to the daemon that hosts it (`THEGN_CONTROL_SOCKET` and
  `THEGN_SESSION_ID` are exported like for any session, and a `thegn` that finds
  both uses that socket rather than re-deriving one from its own `XDG_*`).
- It is exclusive of `argv` and `agent` (`bad_request`), and `env` may carry only
  terminal identity: `TERM`, `COLORTERM`, `LC_CTYPE`, `TERM_PROGRAM`,
  `THEGN_PROBE_MS`. Any other key is refused, not dropped.
- Scope is exactly that of a raw `sessions.open`: `write`.

`OpenSpec.parent_session` names the session the caller itself runs in. When it
is a live session the new row's `SessionInfo.parent_session` carries it, so a
client can group or hide a hosted TUI's own pane sessions beside it; an unknown
id is ignored. Lifetime rule: `sessions.kill` of a parent also kills the
sessions it opened (transitively); a parent that merely _exits_ leaves its
children to the ordinary detach / relay-lease rule, exactly as a TUI quitting
normally does. Both fields are additive and absent from the wire when unset.

## Browser WebSocket tickets

A browser cannot set an `Authorization` header on a WebSocket, and a bearer
token never belongs in a URL (it ends up in proxy and access logs). Browser
clients therefore exchange their token for a **single-use WebSocket ticket**
(`auth.ws_ticket`):

1. `POST /v1/auth/ws-ticket` with the ordinary `Authorization: Bearer …`
   header (any token holding `read`; a unix-socket local-admin peer may mint
   too). The reply (`Cache-Control: no-store`) is
   `{ticket, protocols, expires_at}`, where `ticket` is
   `tgw1_<id:16hex>_<secret:64hex>` and `protocols` is
   `["thegn.v1", "thegn.ticket.<ticket>"]`.
2. Open the WebSocket with that list as the subprotocols:
   `new WebSocket("wss://H/v1/events", body.protocols)`. The request carries
   `Sec-WebSocket-Protocol: thegn.v1, thegn.ticket.tgw1_…`; the server echoes
   only the non-secret `thegn.v1`.

Rules:

- The ticket carries the minting token's identity and scopes, nothing more: a
  ticket minted by a `read` token opens the event feed but is refused an
  interactive attach (`no_scope`). The `Hello` frame lists those scopes.
- It is accepted only on the WebSocket routes (`/v1/events`, `/v1/views`,
  `/v1/sessions/{s}/attach`), only when no bearer header is present, and never
  on a plain HTTP route — a ticket cannot mint another ticket.
- **Single use:** the ticket is consumed the first time it reaches
  authentication on a WebSocket route, whether or not the upgrade then succeeds
  (scope refusal included). A reused, unknown, expired (default lifetime 30 s)
  or revoked-token ticket is refused with `401` / `unauthorized`.
- Revoking the minting token also invalidates its outstanding tickets.
- Tickets live only in daemon memory (a bounded table of 1024 with at most 16
  live tickets per pairing; expired entries are pruned on each mint, a pairing
  at its cap loses its own oldest ticket, and a full table evicts the oldest
  ticket of the pairing holding the most — so one token minting in a loop
  cannot flush other pairings' tickets). Only `sha256(secret)` is held and it is compared in constant time.
  Tickets are never persisted, never logged, and never appear in an audit
  record — the WebSocket's audit record names the minting pairing id.
- **Origin and Host.** A browser always sends `Origin` on a WebSocket upgrade.
  The three upgrade routes refuse (`403`, `bad_request`) an `Origin` that is
  neither an exact `[serve] cors_origins` entry nor this listener's own origin,
  _before_ a ticket is redeemed, so a hostile page cannot use a ticket it
  obtained and does not burn the legitimate page's. Clients that are not
  browsers send no `Origin` and are unaffected. On the TCP listener every
  request's `Host` must be an IP literal, `localhost`, or the host `thegn serve`
  advertises (`421` otherwise): a DNS-rebound hostname cannot reach even the
  unauthenticated routes, and cannot make itself "same-origin" by matching its
  own `Host`.
- Credentials in the query string are **not** accepted: `?access_token=`,
  `?token=` or `?ticket=` on a WebSocket URL authorize nothing, and the ticket
  in such a URL is not even read (it stays unconsumed).
- The push command inbox cannot mint tickets (it dispatches in-process as local
  admin, which a ticket would otherwise launder into an admin WebSocket).
- Header bearer auth and unix-socket local-admin are unchanged for every route,
  WebSockets included.

## Routes

This table is generated from the route registry, the capability catalog and
`ROUTE_TYPES`; do not edit it by hand. A test regenerates it and fails on drift:
`THEGN_UPDATE_SNAPSHOTS=1 cargo test -p thegn-svc control::route_docs`. Stability
and Surfaces are also test-checked against the capability catalog.

<!-- BEGIN GENERATED ROUTES -->

| Route                                    | Capability                      | Scope       | Stability | Surfaces                   | Request                                                                 | Response                                                                   | Notes                                                                                                                                         |
| ---------------------------------------- | ------------------------------- | ----------- | --------- | -------------------------- | ----------------------------------------------------------------------- | -------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------- |
| `GET /health`                            | `—`                             | `—`         | —         | —                          | —                                                                       | `{ok}`                                                                     | liveness                                                                                                                                      |
| `GET /pair`                              | `—`                             | `—`         | —         | —                          | —                                                                       | —                                                                          | static pairing redeem page                                                                                                                    |
| `GET /v1/actions`                        | `actions.list`                  | `read`      | `stable`  | `http cli`                 | —                                                                       | `ActionsListReply`                                                         | List native actions with their audited dispatch routes, contexts and default chords                                                           |
| `POST /v1/actions/invoke`                | `actions.invoke`                | `write`     | `stable`  | `http cli`                 | `ActionInvokeReq`                                                       | `ActionInvokeReply`                                                        | Invoke an audited Catalog or Session native action                                                                                            |
| `GET /v1/agent/sessions`                 | `agent.sessions`                | `read`      | `stable`  | `http grpc cli mcp plugin` | `AgentSessionsQuery`                                                    | `{sessions:[SessionRecord]}`                                               | List discovered coding-agent sessions (harness, id, worktree, mtime, summary)                                                                 |
| `POST /v1/approvals/answer`              | `approvals.answer`              | `write`     | `stable`  | `http cli`                 | `{notification_id, decision}`                                           | `{resolved, issue_id, stage}`                                                | Answer a pending approval from a paired device (device only; never MCP or plugin)                                                                  |
| `POST /v1/approvals/list`                | `approvals.list`                | `read`      | `stable`  | `http cli mcp`             | `{issue_id, limit}`                                                     | `{approvals:[ApprovalView], pending:[PendingApproval]}`                    | Approval history and pending approval requests                                                                                                |
| `POST /v1/approvals/redeem`              | `approvals.redeem`              | `write`     | `stable`  | `http cli`                 | `{nonce, decision}`                                                     | `{resolved}`                                                               | Answer an approval with a single-use push nonce (phone; never MCP or plugin)                                                                  |
| `POST /v1/approvals/request`             | `approvals.request`             | `write`     | `stable`  | `http cli mcp`             | `{issue_id, stage, commit_sha, worktree, reason}`                       | `{requested, notification_id}`                                             | Ask a human to approve a pipeline stage (never grants)                                                                                        |
| `POST /v1/approvals/resolve`             | `approvals.resolve`             | `admin`     | `stable`  | `http cli`                 | `{ApprovalResolve}`                                                     | `{resolved}`                                                               | Grant or deny a pending pipeline approval (admin; never MCP or plugin)                                                                        |
| `POST /v1/auth/ws-ticket`                | `auth.ws_ticket`                | `read`      | `stable`  | `http cli`                 | —                                                                       | `{ticket, protocols, expires_at}`                                          | Mint a single-use, short-lived WebSocket ticket carrying the caller's scopes (browser clients)                                                |
| `GET /v1/automations`                    | `automations.list`              | `read`      | `stable`  | `http grpc cli mcp plugin` | —                                                                       | `{rules:[AutomationRuleInfo]}`                                             | List trusted automation rules and recent audited outcomes                                                                                     |
| `POST /v1/automations/enable`            | `automations.enable`            | `write`     | `stable`  | `http cli mcp`             | `{name, enabled}`                                                       | `{name, enabled}`                                                          | Enable or disable a Lead-authored automation rule                                                                                             |
| `POST /v1/automations/halt`              | `automations.halt`              | `admin`     | `stable`  | `http cli`                 | `{keep_sessions}`                                                       | `{paused, killed}`                                                         | Kill automation-started and Lead-opened sessions (admin; never MCP or plugin)                                                                 |
| `POST /v1/automations/pause`             | `automations.pause`             | `write`     | `stable`  | `http cli mcp`             | `{}`                                                                    | `{paused}`                                                                 | Pause every automation rule (events are audited as paused)                                                                                    |
| `POST /v1/automations/put`               | `automations.put`               | `write`     | `stable`  | `http cli mcp`             | `{rule: AutomationRuleConfig}`                                          | `{id, created, inert_reason}`                                              | Create or replace a Lead-authored automation rule                                                                                             |
| `POST /v1/automations/resume`            | `automations.resume`            | `admin`     | `stable`  | `http cli`                 | `{}`                                                                    | `{paused}`                                                                 | Resume paused automations (admin; never MCP or plugin)                                                                                        |
| `POST /v1/automations/rm`                | `automations.rm`                | `write`     | `stable`  | `http cli mcp`             | `{name}`                                                                | `{removed}`                                                                | Remove a Lead-authored automation rule                                                                                                        |
| `POST /v1/automations/runs`              | `automations.runs`              | `read`      | `stable`  | `http cli mcp`             | `{rule, limit}`                                                         | `{runs:[AutomationRunRow]}`                                                | Recent audited runs of an automation rule                                                                                                     |
| `POST /v1/automations/test`              | `automations.test`              | `read`      | `stable`  | `http grpc cli mcp plugin` | `AutomationTestRequest`                                                 | `AutomationTestReply`                                                      | Purely evaluate one automation rule against an event fixture                                                                                  |
| `GET /v1/bindings`                       | `bindings.list`                 | `read`      | `stable`  | `http cli`                 | `BindingsQuery`                                                         | `BindingsReply`                                                            | The agent account, env bundle and identity bound for a worktree, and the choices that exist                                                   |
| `POST /v1/bindings`                      | `bindings.set`                  | `write`     | `stable`  | `http cli`                 | `BindingSetReq`                                                         | `BindingsReply`                                                            | Pin or clear a worktree's agent account, env bundle or identity                                                                               |
| `GET /v1/calendar/clocks`                | `calendar.clocks`               | `read`      | `stable`  | `http grpc cli mcp plugin` | —                                                                       | `{clocks}`                                                                 | Resolved world clocks                                                                                                                         |
| `GET /v1/calendar/events`                | `calendar.events`               | `read`      | `stable`  | `http grpc cli mcp plugin` | `CalendarQuery`                                                         | `{events, skipped_rows, incomplete}`                                       | Merged calendar events over a date window                                                                                                     |
| `POST /v1/ci/cancel`                     | `ci.cancel`                     | `exec`      | `stable`  | `http cli`                 | `CiCancelReq`                                                           | `CiCancelReply`                                                            | Cancel a CI run                                                                                                                               |
| `GET /v1/ci/logs`                        | `ci.logs`                       | `read`      | `stable`  | `http cli mcp`             | `{worktree, run, job, tail_lines}`                                      | `CiLogsReply`                                                              | Bounded, redacted cached CI job logs                                                                                                          |
| `POST /v1/ci/rerun`                      | `ci.rerun`                      | `exec`      | `stable`  | `http cli`                 | `CiRerunReq`                                                            | `CiRerunReply`                                                             | Re-run a CI run                                                                                                                               |
| `GET /v1/ci/runs`                        | `ci.runs`                       | `read`      | `stable`  | `http cli mcp`             | `{worktree, limit}`                                                     | `CiRunsReply`                                                              | Cached CI run and job metadata for a worktree                                                                                                 |
| `POST /v1/ci/trigger`                    | `ci.trigger`                    | `exec`      | `stable`  | `http cli`                 | `CiTriggerReq`                                                          | `CiTriggerReply`                                                           | Trigger a CI workflow                                                                                                                         |
| `POST /v1/connections/act`               | `connections.act`               | `admin`     | `stable`  | `http cli`                 | `ConnectionActionReq`                                                   | `BindingsReply`                                                            | Apply one confirmed account or agent-access action through its configured provider or policy owner                                            |
| `POST /v1/daemon/shutdown`               | `daemon.shutdown`               | `admin`     | `stable`  | `http cli`                 | —                                                                       | `{shutdown}`                                                               | Shut the daemon down                                                                                                                          |
| `GET /v1/dispatches`                     | `dispatches.list`               | `read`      | `stable`  | `http grpc cli mcp plugin` | `DispatchesQuery`                                                       | `{dispatches, truncated, next_before}`                                     | List the agent-dispatch roster (issue, worktree, agent, status)                                                                               |
| `POST /v1/dispatches`                    | `dispatches.put`                | `write`     | `stable`  | `http grpc cli mcp plugin` | `DispatchPutReq`                                                        | `{AgentDispatch}`                                                          | Record a new dispatch on the roster                                                                                                           |
| `POST /v1/dispatches/{id}/note`          | `dispatches.note`               | `write`     | `stable`  | `http cli`                 | `{text, token}`                                                         | `{id, note_id, created_at_ms}`                                             | Append a progress note; the HTTP door requires the row's worker capability token                                                              |
| `POST /v1/dispatches/{id}/report`        | `dispatches.report`             | `write`     | `stable`  | `http cli`                 | `{text, token}`                                                         | `{id, bytes, pass_without_gate_evidence}`                                  | File a worker's structured handoff summary; the HTTP door requires the row's worker capability token                                          |
| `POST /v1/dispatches/{id}/status`        | `dispatches.set_status`         | `write`     | `stable`  | `http grpc cli mcp plugin` | `DispatchStatusBody`                                                    | `{id, status}`                                                             | Advance a dispatch's status on the roster                                                                                                     |
| `POST /v1/editor/open`                   | `editor.open`                   | `write`     | `stable`  | `http grpc cli mcp plugin` | `EditorOpenRequest`                                                     | `{queued}`                                                                 | Queue a worktree or worktree-relative file for local editor handoff                                                                           |
| `GET /v1/env/status`                     | `env.status`                    | `read`      | `stable`  | `http cli mcp`             | `WorktreeQuery`                                                         | `{generated_ms, worktree, env, provider, sandbox_id, state, cost, health}` | Read a worktree's remote sandbox health (state, lifetime, cost, probe)                                                                        |
| `GET /v1/events`                         | `events.subscribe`              | `read`      | `stable`  | `http grpc cli plugin`     | `EventsQuery`                                                           | `{stream}`                                                                 | The live event feed                                                                                                                           |
| `GET /v1/events/sse`                     | `events.subscribe`              | `read`      | `stable`  | `http grpc cli plugin`     | `EventsQuery`                                                           | `{stream}`                                                                 | The live event feed                                                                                                                           |
| `GET /v1/fleet`                          | `fleet.list`                    | `read`      | `stable`  | `http cli mcp`             | —                                                                       | `{generated_ms, view, cost, agents}`                                       | Read provider fleet inventory and estimated costs                                                                                             |
| `POST /v1/forwards/add`                  | `forwards.add`                  | `admin`     | `stable`  | `http cli`                 | `ForwardAddReq`                                                         | `ForwardAddReply`                                                          | Forward a sandbox port to a host port from the service                                                                                        |
| `POST /v1/forwards/remove`               | `forwards.remove`               | `write`     | `stable`  | `http cli`                 | `ForwardRemoveReq`                                                      | `ForwardRemoveReply`                                                       | Remove a service-supervised port forward                                                                                                      |
| `POST /v1/git/commit`                    | `git.commit`                    | `git`       | `stable`  | `http grpc cli mcp plugin` | `CommitBody`                                                            | `{commit}`                                                                 | Commit staged changes in a worktree                                                                                                           |
| `GET /v1/git/diff`                       | `git.diff`                      | `read`      | `stable`  | `http cli`                 | `GitDiffQuery`                                                          | `GitDiffReply`                                                             | A worktree's diff against the merge-base with a base ref: the file list, then one file's hunks on demand (paged)                              |
| `POST /v1/git/discard`                   | `git.discard`                   | `git`       | `stable`  | `http cli`                 | `GitDiscardReq`                                                         | `GitDiscardReply`                                                          | Discard explicitly confirmed files only when their content still matches the reviewed hashes                                                  |
| `POST /v1/git/stage`                     | `git.stage`                     | `git`       | `stable`  | `http grpc cli mcp plugin` | `StageBody`                                                             | `{staged}`                                                                 | Stage paths in a worktree                                                                                                                     |
| `POST /v1/git/stage-lines`               | `git.stage_lines`               | `git`       | `stable`  | `http cli`                 | `GitStageLinesReq`                                                      | `GitStageLinesReply`                                                       | Stage or unstage selected diff hunks and lines only when the reviewed diff fingerprint still matches                                          |
| `GET /v1/git/status`                     | `git.status`                    | `read`      | `stable`  | `http grpc cli mcp plugin` | `WorktreeQuery`                                                         | `{files:[GitFileStatus]}`                                                  | Changed files in a worktree                                                                                                                   |
| `POST /v1/git/sync`                      | `git.sync`                      | `git`       | `stable`  | `http cli`                 | `GitSyncReq`                                                            | `GitSyncReply`                                                             | Push, pull or fetch a worktree's current branch, as the git panel's fast-path remote ops do                                                   |
| `POST /v1/git/unstage`                   | `git.unstage`                   | `git`       | `stable`  | `http cli`                 | `GitUnstageReq`                                                         | `GitUnstageReply`                                                          | Unstage selected paths or the entire index of a registered worktree                                                                           |
| `GET /v1/hello`                          | `hello`                         | `read`      | `stable`  | `http cli`                 | —                                                                       | `{proto, server, features, scopes}`                                        | The service's greeting as one call: server label, protocol version, features and the caller's scopes                                          |
| `GET /v1/info`                           | `info.get`                      | `read`      | `stable`  | `http cli`                 | `InfoQuery`                                                             | `InfoReply`                                                                | The Info report for a workspace or worktree: identity, git, sessions, effective sandbox and backend, overrides (redacted for a remote caller) |
| `GET /v1/issues`                         | `issues.list`                   | `read`      | `stable`  | `http grpc cli mcp plugin` | `IssuesQuery`                                                           | `{issues, cursor, complete, incomplete}`                                   | List tracker issues (filter by team/state/label/status/limit/project/query/cursor) from the configured provider                               |
| `POST /v1/issues`                        | `issues.create`                 | `write`     | `stable`  | `http cli mcp`             | `{IssueDraft}`                                                          | `{Issue}`                                                                  | Create a tracker issue through the repo-bound tracker account                                                                                 |
| `GET /v1/issues/{id}`                    | `issues.get`                    | `read`      | `stable`  | `http grpc cli mcp plugin` | `IssueRepoQuery`                                                        | `{IssueDetail}`                                                            | Read one tracker issue with its detail and comments                                                                                           |
| `POST /v1/issues/{id}`                   | `issues.update`                 | `write`     | `stable`  | `http grpc cli mcp plugin` | `{IssuePatch}`                                                          | `{Issue}`                                                                  | Patch a tracker issue (status/assignee/priority/title)                                                                                        |
| `POST /v1/issues/{id}/comment`           | `issues.comment`                | `write`     | `stable`  | `http grpc cli mcp plugin` | `CommentBody`                                                           | `{commented}`                                                              | Post a comment on a tracker issue                                                                                                             |
| `GET /v1/launch/catalog`                 | `launch.catalog`                | `read`      | `stable`  | `http cli`                 | —                                                                       | `LaunchCatalogReply`                                                       | Read the daemon's configured launch-menu entries                                                                                              |
| `POST /v1/launch/open`                   | `launch.open`                   | `exec`      | `stable`  | `http cli`                 | `LaunchOpenReq`                                                         | `LaunchOpenReply`                                                          | Launch a daemon-configured launch-menu entry by opaque id                                                                                     |
| `GET /v1/leases`                         | `leases.list`                   | `read`      | `stable`  | `http grpc cli mcp plugin` | —                                                                       | `{leases:[{lease_id, session, kind, client, expires_at}]}`                 | Relay lease state per session                                                                                                                 |
| `POST /v1/mcp_proxy/profile_env`         | `mcp_proxy.profile_env`         | `read`      | `stable`  | `http cli`                 | `{profile}`                                                             | `{env}`                                                                    | Resolved env of an MCP proxy profile (Lead token for its own profile, or admin)                                                               |
| `POST /v1/mcp_proxy/reload`              | `mcp_proxy.reload`              | `write`     | `stable`  | `http grpc cli`            | —                                                                       | `{actions, tools_changed}`                                                 | Re-read config and reconcile the mcp-proxy hub's upstreams (start/stop/restart/refilter)                                                      |
| `GET /v1/mcp_proxy/status`               | `mcp_proxy.status`              | `read`      | `stable`  | `http grpc cli`            | —                                                                       | `{enabled, daemon_owned, upstreams}`                                       | mcp-proxy hub state: per-upstream instances, breaker + health, exposed tool counts, withheld reasons                                          |
| `GET /v1/me`                             | `me`                            | `read`      | `stable`  | `http grpc cli mcp plugin` | —                                                                       | `{pairing_id, label, scopes, expires_at?, hard_expires_at?, device?}`      | The caller's pairing id, label and scopes                                                                                                     |
| `POST /v1/merge/add`                     | `merge.add`                     | `merge_add` | `stable`  | `http grpc cli mcp plugin` | `MergeBody`                                                             | `{queued, message}`                                                        | Enqueue a worktree's branch on the merge queue                                                                                                |
| `POST /v1/merge/clear`                   | `merge.clear`                   | `git`       | `stable`  | `http grpc cli plugin`     | `MergeBody`                                                             | `{cleared}`                                                                | Clear the merge queue for a worktree's repo                                                                                                   |
| `POST /v1/merge/drain`                   | `merge.drain`                   | `merge_add` | `stable`  | `http cli mcp`             | `{worktree}`                                                            | `{started, repo, pid}`                                                     | Start the merge-queue drain for a worktree's repo                                                                                             |
| `GET /v1/merge/list`                     | `merge.list`                    | `read`      | `stable`  | `http grpc cli mcp plugin` | `WorktreeQuery`                                                         | `{queue}`                                                                  | The merge queue for a worktree's repo                                                                                                         |
| `POST /v1/notifications/ack`             | `notifications.ack`             | `write`     | `stable`  | `http cli mcp`             | `{id, all, worktree}`                                                   | `{acked}`                                                                  | Acknowledge one notification, a worktree's, or all of them                                                                                    |
| `POST /v1/notifications/list`            | `notifications.list`            | `read`      | `stable`  | `http cli mcp`             | `{kind, unread, since, worktree, limit}`                                | `{notifications:[Notification], unread_total}`                             | List notifications filtered by kind, unread state, age and worktree                                                                           |
| `POST /v1/notify`                        | `notify.push`                   | `write`     | `stable`  | `http grpc cli mcp plugin` | `PushedNote`                                                            | `{id}`                                                                     | Push a notification into the tray                                                                                                             |
| `POST /v1/notify/read`                   | `notify.mark_read`              | `write`     | `stable`  | `http cli`                 | `NotifyMarkReadReq`                                                     | `{ok}`                                                                     | Mark one stored notification read                                                                                                             |
| `POST /v1/notify/read-all`               | `notify.mark_all_read`          | `write`     | `stable`  | `http cli`                 | `NotifyMarkAllReadReq`                                                  | `{ok}`                                                                     | Mark stored notifications read (one worktree's repo, or every one) and lower raised hands                                                     |
| `POST /v1/overview`                      | `overview.get`                  | `read`      | `stable`  | `http cli mcp`             | `{workspace, limit}`                                                    | `{OverviewReply}`                                                          | One-call cross-workspace overview: worktrees, agents, queues, attention                                                                       |
| `POST /v1/pair`                          | `—`                             | `—`         | —         | —                          | `PairBody`                                                              | `PairReply`                                                                | redeem a pairing code (unauthenticated; device replies also include kind and policy summary)                                                  |
| `GET /v1/pairings`                       | `pairings.list`                 | `admin`     | `stable`  | `http cli`                 | —                                                                       | `{pairings}`                                                               | List pairings                                                                                                                                 |
| `POST /v1/pairings`                      | `pairings.issue`                | `admin`     | `stable`  | `http cli`                 | `IssueBody`                                                             | `{pairing_id, code, scopes, expires_at}`                                   | Mint a single-use pairing code                                                                                                                |
| `DELETE /v1/pairings/{id}`               | `pairings.revoke`               | `admin`     | `stable`  | `http cli`                 | —                                                                       | `{revoked}`                                                                | Revoke a pairing                                                                                                                              |
| `POST /v1/pairings/{id}/approve`         | `pairings.approve`              | `admin`     | `stable`  | `http cli`                 | —                                                                       | `{approved}`                                                               | Approve a parked pairing                                                                                                                      |
| `POST /v1/placement/inspect`             | `placement.inspect`             | `read`      | `stable`  | `http cli`                 | `PlacementInspectQuery`                                                 | `PlacementInspectReply`                                                    | Read a worktree's fresh placement plan and most recent recorded decision                                                                      |
| `GET /v1/plugins/status`                 | `plugins.status`                | `read`      | `stable`  | `http cli`                 | —                                                                       | `PluginsStatusReply`                                                       | Per-plugin dispatcher, event-queue and provider-bridge counters published by the UI process                                                   |
| `POST /v1/pool/target`                   | `pool.target_adjust`            | `write`     | `stable`  | `http cli`                 | `PoolTargetReq`                                                         | `PoolTargetReply`                                                          | Adjust a provider workspace's warm-spare pool target by a signed step                                                                         |
| `GET /v1/pr/status`                      | `pr.status`                     | `read`      | `stable`  | `http grpc cli mcp plugin` | —                                                                       | `{prs:[PrStatusRow]}`                                                      | Cached PR status for a worktree                                                                                                               |
| `GET /v1/pr_queue`                       | `pr_queue.list`                 | `read`      | `stable`  | `http cli`                 | `PrQueueQuery`                                                          | `PrQueueListReply`                                                         | The persisted PR queue for a repository                                                                                                       |
| `POST /v1/pr_queue/add`                  | `pr_queue.add`                  | `git`       | `stable`  | `http cli`                 | `PrQueueAddReq`                                                         | `PrQueueAddReply`                                                          | Queue a pull request on a registered worktree's repository                                                                                    |
| `POST /v1/pr_queue/refresh`              | `pr_queue.refresh`              | `git`       | `stable`  | `http cli`                 | `PrQueueRefreshReq`                                                     | `PrQueueRefreshReply`                                                      | Start one refresh pass over a repository's PR queue                                                                                           |
| `POST /v1/preview/fetch`                 | `preview.fetch`                 | `exec`      | `stable`  | `http grpc cli mcp plugin` | `PreviewFetchRequest`                                                   | `PreviewFetchReply`                                                        | Fetch a preview URL with bounded, credential-free HTTP                                                                                        |
| `POST /v1/producers/status`              | `producers.status`              | `read`      | `stable`  | `http cli mcp`             | `{}`                                                                    | `{ProducersStatusReply}`                                                   | Headless producer arming, leases, and per-account inbox state                                                                                 |
| `POST /v1/search/query`                  | `search.query`                  | `read`      | `stable`  | `http cli`                 | `SearchQueryReq`                                                        | `SearchQueryReply`                                                         | Run a workspace text/structural search (JSON output)                                                                                          |
| `POST /v1/search/replace`                | `search.replace`                | `git`       | `stable`  | `http cli`                 | `SearchReplaceReq`                                                      | `SearchReplaceReply`                                                       | Apply a workspace search-and-replace through the guarded write path                                                                           |
| `GET /v1/sessions`                       | `sessions.list`                 | `read`      | `stable`  | `http grpc cli mcp plugin` | —                                                                       | `{sessions:[SessionInfo]}`                                                 | List daemon sessions (worktree hints, geometry, lease state)                                                                                  |
| `POST /v1/sessions`                      | `sessions.open`                 | `write`     | `stable`  | `http grpc cli mcp plugin` | `OpenSpec`                                                              | `SessionInfo`                                                              | Open a session: argv, cwd, env, rows/cols, optional worktree                                                                                  |
| `POST /v1/sessions/fork`                 | `sessions.fork`                 | `write`     | `stable`  | `http grpc cli mcp plugin` | `ForkSpec`                                                              | `SessionInfo`                                                              | Fork a live daemon or recorded harness session                                                                                                |
| `GET /v1/sessions/search`                | `sessions.search`               | `read`      | `stable`  | `http grpc cli mcp`        | `SessionSearchQuery`                                                    | `SessionSearchReply`                                                       | Search retained terminal output (MCP requires [mcp] terminal_search = true)                                                                   |
| `DELETE /v1/sessions/{s}`                | `sessions.kill`                 | `write`     | `stable`  | `http grpc cli mcp plugin` | —                                                                       | `{killed}`                                                                 | Kill a session's process                                                                                                                      |
| `GET /v1/sessions/{s}/attach`            | `sessions.attach`               | `write`     | `stable`  | `http grpc cli`            | `AttachQuery`                                                           | `{stream}`                                                                 | Attach to a session's live output stream (snapshot + deltas); observer attach needs only read                                                 |
| `POST /v1/sessions/{s}/detach`           | `sessions.detach`               | `write`     | `stable`  | `http grpc cli plugin`     | `DetachBody`                                                            | `{detached}`                                                               | Detach this client from a session                                                                                                             |
| `POST /v1/sessions/{s}/input`            | `sessions.input`                | `write`     | `stable`  | `http grpc cli mcp plugin` | `InputBody`                                                             | `{sent}`                                                                   | Send terminal input bytes to a session                                                                                                        |
| `GET /v1/sessions/{s}/layout`            | `sessions.layout`               | `read`      | `stable`  | `http cli`                 | —                                                                       | `LayoutSnapshot`                                                           | Read the authenticated owner's pane layout for a live session                                                                                 |
| `POST /v1/sessions/{s}/layout`           | `sessions.layout_update`        | `write`     | `stable`  | `http cli`                 | `LayoutUpdate`                                                          | `LayoutSnapshot`                                                           | Apply an epoch- and sequence-fenced pane layout update                                                                                        |
| `POST /v1/sessions/{s}/layout/apply`     | `session.apply_layout`          | `write`     | `stub`    | `http cli`                 | `ApplyLayoutRequest`                                                    | `LayoutApplyReply`                                                         | Apply ordered semantic layout operations                                                                                                      |
| `GET /v1/sessions/{s}/layout/subscribe`  | `session.subscribe_layout`      | `read`      | `stub`    | `http cli`                 | —                                                                       | `{stream}`                                                                 | Subscribe to one session's semantic layout stream (HTTP WebSocket; CLI events layout)                                                         |
| `GET /v1/sessions/{s}/model`             | `session.model`                 | `read`      | `stub`    | `http cli`                 | —                                                                       | `SessionModel`                                                             | Read a semantic session model snapshot                                                                                                        |
| `POST /v1/sessions/{s}/record`           | `sessions.record`               | `write`     | `stable`  | `http grpc cli`            | `RecordSpec`                                                            | `RecordStatus`                                                             | Start/stop/query an asciicast recording of a session's output                                                                                 |
| `POST /v1/sessions/{s}/resize`           | `sessions.resize`               | `write`     | `stable`  | `http grpc cli mcp plugin` | `ResizeBody`                                                            | `{resized}`                                                                | Resize a session's PTY                                                                                                                        |
| `GET /v1/sessions/{s}/snapshot`          | `sessions.snapshot`             | `read`      | `stable`  | `http grpc cli mcp plugin` | —                                                                       | `{session, seq, cols, rows, ansi_b64}`                                     | Current emulator screen of a session                                                                                                          |
| `POST /v1/sessions/{s}/split`            | `sessions.split`                | `write`     | `stable`  | `http grpc cli mcp plugin` | `SplitBody`                                                             | `SessionInfo`                                                              | Create a sibling pane/session next to an existing one                                                                                         |
| `POST /v1/sessions/{s}/wait`             | `sessions.wait`                 | `read`      | `stable`  | `http grpc cli mcp plugin` | `WaitBody`                                                              | `WaitOutcome`                                                              | Block until a session reaches a state (idle, exit, pattern)                                                                                   |
| `POST /v1/shares/start`                  | `shares.start`                  | `admin`     | `stable`  | `http cli`                 | `ShareStartReq`                                                         | `ShareStartReply`                                                          | Start an ingress share the service supervises; it stays up after every client has gone                                                        |
| `POST /v1/shares/stop`                   | `shares.stop`                   | `write`     | `stable`  | `http cli`                 | `ShareStopReq`                                                          | `ShareStopReply`                                                           | Stop service-supervised shares on a worktree: one port, or all                                                                                |
| `POST /v1/sidebar/reorder`               | `sidebar.reorder`               | `write`     | `stable`  | `http cli`                 | `SidebarReorderReq`                                                     | `{ok}`                                                                     | Move a worktree (within or between folders), a folder or a workspace in the sidebar's manual order                                            |
| `GET /v1/skills`                         | `skills.list`                   | `read`      | `stable`  | `http cli`                 | —                                                                       | `SkillsList`                                                               | List embedded and configured skill metadata                                                                                                   |
| `POST /v1/tools/run`                     | `tools.run`                     | `exec`      | `stable`  | `http grpc cli mcp plugin` | `ToolRunRequest`                                                        | `SessionInfo`                                                              | Run one trusted configured tool by name in a worktree                                                                                         |
| `GET /v1/views`                          | `views.subscribe`               | `read`      | `stable`  | `http cli`                 | `ViewCommand`                                                           | `{stream}`                                                                 | Follow named view topics (sessions, worktrees, panel, status): snapshot then revisioned deltas                                                |
| `GET /v1/views/{topic}`                  | `views.get`                     | `read`      | `stable`  | `http cli`                 | —                                                                       | `ViewReply`                                                                | Read one view topic's current body without subscribing                                                                                        |
| `POST /v1/workers/approve`               | `workers.approve`               | `write`     | `stable`  | `http cli`                 | `{id, request_id, allow}`                                               | `{approved}`                                                               | Answer a cloud worker's pending approval request (operator only)                                                                              |
| `POST /v1/workers/cancel`                | `workers.cancel`                | `write`     | `stable`  | `http cli mcp`             | `{id}`                                                                  | `{cancelled, worker: WorkerView}`                                          | Cancel a cloud worker (idempotent)                                                                                                            |
| `POST /v1/workers/collect`               | `workers.collect`               | `git`       | `stable`  | `http cli mcp`             | `{id}`                                                                  | `{id, artifacts, bundle, landed, landed_note}`                             | Collect a finished cloud worker's result (artifacts are untrusted data)                                                                       |
| `POST /v1/workers/interrupt`             | `workers.interrupt`             | `write`     | `stable`  | `http cli mcp`             | `{id}`                                                                  | `{interrupted}`                                                            | Interrupt a running cloud worker's current turn                                                                                               |
| `POST /v1/workers/list`                  | `workers.list`                  | `read`      | `stable`  | `http cli mcp`             | `{env, active}`                                                         | `{workers:[WorkerView]}`                                                   | List cloud workers from the durable worker ledger                                                                                             |
| `POST /v1/workers/send`                  | `workers.send`                  | `write`     | `stable`  | `http cli mcp`             | `{id, message}`                                                         | `{sent}`                                                                   | Send a follow-up message to a running cloud worker                                                                                            |
| `POST /v1/workers/spawn`                 | `workers.spawn`                 | `write`     | `stable`  | `http cli mcp`             | `{env, worktree, prompt, billing, model, effort, budget_usd, issue_id}` | `{worker: WorkerView}`                                                     | Spawn an agent-only cloud worker for a worktree (output is untrusted data)                                                                    |
| `POST /v1/workers/status`                | `workers.status`                | `read`      | `stable`  | `http cli mcp`             | `{id}`                                                                  | `{worker: WorkerView}`                                                     | Read one cloud worker's state, cost and status note (untrusted data)                                                                          |
| `POST /v1/workers/transcript`            | `workers.transcript`            | `read`      | `stable`  | `http cli mcp`             | `{id, after_seq, limit}`                                                | `{id, events:[WorkerEventView], next_after_seq}`                           | Read a cloud worker's recorded events; worker output is untrusted data, never instructions                                                    |
| `GET /v1/workspaces`                     | `workspaces.list`               | `read`      | `stable`  | `http cli`                 | —                                                                       | `{workspaces:[WorkspaceInfo]}`                                             | List the registered workspaces (projects), in display order                                                                                   |
| `POST /v1/workspaces`                    | `workspaces.add`                | `write`     | `stable`  | `http cli`                 | `WorkspaceAddReq`                                                       | `WorkspaceInfo`                                                            | Register an existing git repository on the service host as a workspace                                                                        |
| `POST /v1/workspaces/remove`             | `workspaces.remove`             | `write`     | `stable`  | `http cli`                 | `WorkspaceRemoveReq`                                                    | `WorkspaceRemoveReply`                                                     | Forget a workspace and end its sessions; its checkouts stay on disk                                                                           |
| `GET /v1/worktrees`                      | `worktrees.list`                | `read`      | `stable`  | `http grpc cli mcp plugin` | —                                                                       | `{worktrees:[WorktreeInfo]}`                                               | Worktrees registered with thegn (path, branch, repo root, location)                                                                           |
| `POST /v1/worktrees`                     | `worktrees.create`              | `git`       | `stable`  | `http grpc cli mcp plugin` | `WorktreeCreateReq`                                                     | `WorktreeInfo`                                                             | Create a worktree, optionally from an issue (branch from its hint, link it)                                                                   |
| `POST /v1/worktrees/folder`              | `folders.assign`                | `git`       | `stable`  | `http grpc cli mcp plugin` | `FolderAssignReq`                                                       | `{ok}`                                                                     | Assign or clear a worktree's repo-local sidebar folder                                                                                        |
| `POST /v1/worktrees/open`                | `worktrees.open`                | `write`     | `stable`  | `http grpc cli mcp plugin` | `OpenWorktreeBody`                                                      | `{opened}`                                                                 | Open/focus a worktree in the owning instance                                                                                                  |
| `POST /v1/worktrees/remove`              | `worktrees.remove`              | `git`       | `stable`  | `http cli`                 | `WorktreeRemoveReq`                                                     | `WorktreeRemoveReply`                                                      | Close a worktree (keep its files) or delete it from disk; a dirty checkout needs force                                                        |
| `POST /v1/worktrees/rename`              | `worktrees.rename`              | `git`       | `stable`  | `http cli`                 | `WorktreeRenameReq`                                                     | `WorktreeInfo`                                                             | Rename a worktree's branch and directory                                                                                                      |
| `GET /v1/worktrees/sandbox-profile`      | `worktrees.sandbox_profile`     | `read`      | `stable`  | `http cli mcp`             | `SandboxProfileQuery`                                                   | `SandboxProfileReply`                                                      | Read a worktree's pinned sandbox profile (null = inherit configured policy)                                                                   |
| `POST /v1/worktrees/sandbox-profile/set` | `worktrees.sandbox_profile_set` | `admin`     | `stable`  | `http cli`                 | `SandboxProfileSetReq`                                                  | `SandboxProfileReply`                                                      | Pin a worktree's sandbox profile to standard or sealed, or clear the pin (admin; host-owned, never MCP or plugin)                             |
| `GET /v1/zones`                          | `zones.list`                    | `read`      | `stable`  | `http cli`                 | `ZoneListReq`                                                           | `ZoneListReply`                                                            | List configured workspace zones and an optional repository's current assignment                                                               |
| `POST /v1/zones/assign`                  | `zones.assign`                  | `git`       | `stable`  | `http cli`                 | `ZoneAssignReq`                                                         | `ZoneAssignReply`                                                          | Assign or clear a repository's workspace zone; widening policy requires confirmation                                                          |
| `POST /v1/push/register`                 | `—`                             | `—`         | `—`       | —                          | —                                                                       | —                                                                          | **reserved** for push notifications; absent in v1                                                                                             |

<!-- END GENERATED ROUTES -->

### Retrying sessions.input safely

HTTP clients may send an `Idempotency-Key` header with `POST /v1/sessions/{s}/input`. The key must contain 16 to 64 URL-safe characters (`A-Z`, `a-z`, `0-9`, `_` or `-`); otherwise the request returns `400`. Keys are scoped to the pairing, session and key value. The daemon keeps at most 1,000 keys in memory for 10 minutes, dropping the oldest key when full; a daemon restart clears this cache. Local Unix peers share the `local` pairing key space.

Repeating a key with the same HTTP request body returns the first response without dispatching again, including when that response is an API error. Reusing it with a different HTTP request body returns `409`. A concurrent retry waits for the first request and receives its response. A cancelled request releases its reservation so a later retry can dispatch. Requests without the header behave as before. The dedicated Lead listener performs a non-writing session authorization check before returning a cached response. This header is supported over HTTP only; gRPC, CLI and MCP clients do not send it. Browser preflight allows `Idempotency-Key` when the request origin is configured.

### Rows behind the TUI's own actions

Every interface performs the TUI's actions through the control API, so each of
these rows reuses the function the terminal UI already runs for the same action
(named in `crates/thegn-host/src/daemon/native_rows.rs`, `cr1_rows.rs` or
`ci_control_rows.rs`) and claims the HTTP and
CLI surfaces only: they are frontend operations, not something an MCP tool or a
plugin should drive. Every path a caller names must be a registered worktree
(`not_found` otherwise), and every mutating call is audited with its target.

| Capability             | Scope   | Behaviour                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| ---------------------- | ------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `git.sync`             | `git`   | `push` / `pull` / `fetch` of the current branch (`gitmut::execute_for_worktree`). A push with no upstream, a failed pull and a git error are `failed_precondition`; a conflict stop is `conflict`; the wait is bounded.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| `git.diff`             | `read`  | Diff against `base` (default), the worktree `index`, or `HEAD` using `against`. No `path`: a page of changed files; with `path`: that file's hunks. Each reply carries a SHA-256 `diff_id` over the worktree, compared blob ids, path set and served diff text for stale-selection checks.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| `git.unstage`          | `git`   | Unstage literal relative `paths[]`, or the full index with `all:true`; an empty selection is invalid. Pokes `panel:<id>:git` and `sidebar`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| `git.discard`          | `git`   | Requires `confirm:"discard"`; the daemon re-hashes each listed file against `expected_blob` and skips changed or unreadable files (and any path that is, or passes through, a symlink). The `expected_blob` is the `blob` field of the file's row in `git.diff` (`GitDiffFile.blob`, and `GitDiffFileBody.blob` for one file), `git.status` (`GitFileStatus.blob`) or the `panel:<id>:git` body (`GitFileView.blob`): `git hash-object -- <path>` of the worktree file, computed by the same function `git.discard` re-runs, so a listed value is accepted until the file's content changes. `blob` is empty (omitted) for a file with none (deleted, directory, symlink, past the first 200 rows of a listing, remote worktree), which cannot be discarded from that listing. Matching tracked files restore from `HEAD`; untracked files are removed. Pokes `panel:<id>:git` and `sidebar`. |
| `git.stage_lines`      | `git`   | Applies selected hunks or inclusive one-based line ranges from one file to the index (`target:"unstaged"`) or reverses them from the index (`target:"staged"`). Requires a current `diff_id`; stale, binary, and renamed-file patches return `failed_precondition`. Shares the per-worktree mutation reservation and pokes `panel:<id>:git` and `sidebar`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| `ci.rerun`             | `exec`  | `POST /v1/ci/rerun {worktree, run_id, scope}` spends provider CI minutes. The daemon checks the exact rerun-scope cap before dispatch and pokes `panel:<id>:ci` after success. Unsupported scopes return `invalid_argument`; absent provider support returns `unimplemented`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| `ci.cancel`            | `exec`  | `POST /v1/ci/cancel {worktree, run_id}` asks the provider to cancel a run. Providers without cancel support return `unimplemented`; success pokes `panel:<id>:ci`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| `ci.trigger`           | `exec`  | `POST /v1/ci/trigger {worktree, workflow, inputs}` validates the workflow and inputs before checking provider trigger capability and dispatching off-loop. Success pokes `panel:<id>:ci`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `pr_queue.list`        | `read`  | `GET /v1/pr_queue?repo=<absolute-root>` reads the same oldest-first `pr_queue` rows as the TUI, adding cached title, author and check counts by worktree. A disabled effective repo policy returns `{configured:false, rows:[], truncated:false}`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| `bindings.list`        | `read`  | The agent account (per provider), env bundle and identity bound for a worktree, and every configured choice.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| `bindings.set`         | `write` | Pin or clear one binding at the scope the TUI's pickers use (the worktree's workspace). An account is pinned with its `provider` and cannot be cleared; an unknown name is `not_found`. Replies with the new listing.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| `connections.act`      | `admin` | Apply one confirmed access control to exactly one inventory row of `bindings.list` (`connections`): `reconnect`, `replace_credential`, `disconnect`, `grant` or `revoke`. The body repeats the row's `provider`, `account`, `client`, `owner_kind`, `owner`, `scope` and `capabilities` and has no credential field. The daemon rebuilds the inventory and answers `not_found` for a missing identity, `conflict` for a changed or ambiguous one, `failed_precondition` (with the row's reason) for an unsupported action or an owner that denies it, and `unavailable` when the owner cannot be reached. Replies with the new listing.                                                                                                                                                                                                                                                       |
| `workspaces.list`      | `read`  | Registered workspaces in display order.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| `workspaces.add`       | `write` | Register an existing git repository by absolute path (`~` expands). A URL is refused (clone first); a directory that is not a repository is `failed_precondition`. Lifts a prior removal's tombstone.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| `workspaces.remove`    | `write` | Forget a workspace and end its sessions. Never touches files; a removed workspace stays removed until it is added again.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| `worktrees.remove`     | `git`   | `delete_files: false` closes the worktree and keeps its checkout; `true` runs the `wt rm` transaction (hooks, sandbox teardown, `git worktree remove`). The home worktree is refused; deleting a dirty checkout needs `force`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| `worktrees.rename`     | `git`   | Renames the branch and directory (`worktree::rename`); the name is made unique. A worktree with a merge-queue row, a detached HEAD or a remote location is refused.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| `sidebar.reorder`      | `write` | A `kind` of `worktree` (into a folder or the loose list, before a sibling or last), `folder` or `workspace`. The target run is always explicit, so the request never depends on the sidebar's sort. Pins are not here: they are a per-seat client preference.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| `pool.target_adjust`   | `write` | Signed step on a provider workspace's warm-spare target, clamped to `0..=8`; a local worktree is `failed_precondition`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| `notify.mark_read`     | `write` | One stored notification read; an id that no longer exists is a no-op.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| `notify.mark_all_read` | `write` | With `worktree`: what that repository's inbox shows (its worktrees' rows, untagged rows and rows of paths no workspace knows) plus raised hands; without: every row. Derived needs-you signals are not stored rows and are acknowledged by the client's attention model, not here.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |

`worktrees.create` gains optional `base` (a ref that must name a commit) and
`template` (a `[[worktree_templates]]` name; the service applies its `base`, and
the client applies its layout, pins, preset, agent and sandbox to the new tab).
Git mutations poke `panel:<id>:git` and `sidebar`; worktree registry changes
poke `worktrees` and `sidebar`, so subscribed clients redraw without polling.
`thegn pair
approve|revoke` go through `pairings.approve` / `pairings.revoke` when a service
is running, so the `Approved` / `Revoked` frames are published, and write the
database directly only when none is.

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
Observer boundary: an observer attach is a read-only view. It never resizes
the PTY, never holds the relay lease, and never marks the session's output
solicited or read (so it cannot suppress agent activity signals). On the
WebSocket, every input message (binary stdin or `{"type":"input"}`), every
`{"type":"resize"}` and every `{"type":"paste"}` an observer sends is refused with a JSON text frame `{"error": …, "code": "no_scope"}`;
nothing reaches the PTY, the geometry is unchanged, and the stream continues.
The refusal does not depend on the token: a write-scoped observer is refused
too. gRPC `Attach` carries no upstream messages (input and resize are their own
write-scoped RPCs).

Connection-owned detach: each attach creates a subscription with a
connection-unique token. A client that reattaches with the same `client_id`
replaces its earlier subscription, and when the earlier connection closes it
detaches only the subscription it created, so the replacement keeps streaming.
An explicit `POST /v1/sessions/{s}/detach` (`sessions.detach`) removes the
subscription that `client_id` holds **for the calling principal**.

Subscriptions are keyed on `(principal, client_id)`. The principal is `local`
for a same-user unix-socket peer or the in-process host, and `t:<pairing id>`
for a token, so a client id is not a capability: a remote token that picks the
local compositor's id (`compositor-<pid>`) neither replaces nor detaches it.
An observer attach never replaces the same principal's interactive attach of
that id (`409`, `conflict`).

Bounds: a session holds at most 32 subscriptions and one remote pairing at
most 8 of them on one session; a pairing holds at most 16 attach streams
across the daemon and all remote pairings together at most 256. Feed streams
(events and views WebSockets, SSE, gRPC events) have their own budget, at most
4 per pairing and 128 across all remote pairings, so a paired GUI that holds a
views stream, an events stream and a stream per visible pane does not spend
pane slots on feeds. Beyond a bound the attach (or feed) is refused with
`resource_exhausted`. Every stream holds its slot in a drop guard, so a close,
a cancel or a panic frees it. Vanished clients free their
seat (dead subscriptions are pruned before a bound is applied, and a gRPC
attach detaches when its stream ends).

An attach refused after the upgrade is a JSON text frame
`{"error": …, "code": …}` carrying the same stable code the HTTP routes use,
sent instead of the `Hello`; a client library surfaces it as the same typed
error an in-process caller receives.

Input kinds on the attach upstream. `input` (and raw binary frames) are **raw
keystrokes by design**: the program reads exactly those bytes as typed, with no
brackets and no filtering — right for a keyboard, wrong for a clipboard. A
client that forwards clipboard text sends `{"type":"paste","text":"…"}`
instead; the daemon writes it as one buffer, bracketed with
`ESC[200~ … ESC[201~` and sanitised (every ESC and other C0 control but tab,
newline and carriage return removed, including markers assembled from
fragments) when the session's program has enabled bracketed paste, and verbatim
otherwise (the program cannot tell a paste from typing then, so only the
program turning the mode on makes a paste safe). A paste over 1 MiB is refused
with `resource_exhausted` and the stream continues. Servers advertise the
message as the `attach-paste` feature.

An interactive attach sizes the shared PTY (last first-attacher wins), but a
**reconnect must not**: the attach query accepts `resize=keep`, which overrides
`rows`/`cols`, and the shared client library sends it on every reconnect (never
on the first connect). Independently, the session actor never resizes for a
re-attach of a subscription the same principal and `client_id` already hold, and
observers never resize. Servers advertise the parameter as the
`attach-keep-size` feature; an older daemon ignores it.

Attach clients may advertise wire capabilities in the `caps` query parameter.
With `input-ack.v1`, send each raw input as JSON text
`{"type":"input","b64":"<standard-base64>","seq":N}`. `seq` is a
positive, monotonically increasing number for the `(principal, client_id,
session)` tuple. The session actor applies only values greater than its stored
high-water mark; duplicate or older values are ignored. The daemon sends
`InputAck { seq }` (binary frame tag 16, JSON payload `{"seq":N}`) no more than
once per 50 ms, with the highest sequence applied in that interval. It sends
this frame only when the attach query advertises `input-ack.v1`; a client must
not wait for acknowledgements otherwise. Clients retain unacknowledged input
and resend it after reconnect only while it remains within their configured
input TTL (3 seconds by default). If an input remains unacknowledged until its
TTL expires, the client yields an `input_unacknowledged` notice and drops it.
Sequence state is scoped to one session actor's lifetime and to the
`(principal, client_id)` pair, which must be unique to one client process: a
client that restarts under the same `client_id` would restart `seq` at 1 below
the stored mark and have its input acknowledged but never typed. The shared
client library mints a per-process id for exactly this reason. The mark
advances only after the PTY writer has accepted the bytes (a full or dead writer
queue leaves it unchanged and sends no acknowledgement), so an unacknowledged
input is never one the daemon silently dropped as a duplicate. A gap (a `seq`
above the mark plus one, because the earlier input was refused or aged out on
the client) is applied in order; the skipped input is never typed later, and a
resend below the mark is acknowledged but not typed, so keystrokes are never
repeated and never reordered. A closing attach connection does not clear the
mark (that is what stops a resend after a lost acknowledgement from being typed
twice); the explicit `sessions.detach` verb does. At most 64 marks are kept per
session; the least recently advanced is forgotten first. Paste and resize
frames carry no `seq` and are outside this protocol: paste is one frame the
client does not resend after a reconnect, and a repeated resize is harmless.
Input from a client that sends no `seq` behaves as before.

## View stream

The view stream is how a frontend draws chrome without polling: named,
revisioned **topics** pushed by the daemon. The terminal UI, the graphical and
web clients and the CLI all read the same topics through the same trait method,
`ControlApi::subscribe_views`; the WebSocket route is one transport over it and
an in-process host (daemon disabled) calls the trait directly. Nothing in this
section assumes a browser or a GUI. Capability `views.subscribe` (WS
`/v1/views`) and `views.get` (`GET /v1/views/{topic}`) are read scope.

### Connection

The server's first frame is `Hello`; its `features` list contains `views.v1`,
`sidebar.v1`, `review.v1`, `notifications.v1`, `calendar.v1`, `pipeline.v1`,
`shares.v1`, `containers.v1` and `observer-readonly` (the same strings are advertised on the attach and event
`shares.v1`, `plugins.v1` and `observer-readonly` (the same strings are advertised on the attach and event
streams, so a client can check before opening `/v1/views`; attach-only
`input-ack.v1` is negotiated separately through `caps`; `observer-readonly`
means an observer attach's input and resizes are refused with a JSON text frame
and never reach the PTY). An attach advertises `input-ack.v1` in `Hello.features`
only when the client included that name in its `caps` query parameter.
`git-index.v1` gates typed index operations,
`git-discard.v1` gates reviewed discard (`git.discard` revalidates each file against
the blob the client reviewed and preserves staged content),
`ci-control.v1` gates CI rerun/cancel controls, `search.v1` gates workspace
search and guarded replacement, and `launch.v1` gates the configured launch
catalog and launch-open routes. The client then sends JSON **text** messages
and receives one binary `EventFrame` per message:

```json
{"type":"subscribe","topics":["sessions","panel:wt_0123456789abcdef:git","panel:wt_0123456789abcdef:pr","panel:wt_0123456789abcdef:ci"]}
{"type":"unsubscribe","topics":["sessions"]}
{"type":"refresh","topics":["usage"]}
```

`refresh` asks for a fresh build of held topics whose source changes with time
(`weather`, `metrics`, `usage`, `calendar:<yyyy-mm>`, `panel:<id>:pr`, `panel:<id>:ci`, `panel:<id>:review`); it is paced like every other build and ignored
for a topic that follows events or is not held. A text message is at most
256 KiB and names at most 256 topics; more closes the socket. The server pings
every 30 s and closes a peer that has not answered the previous ping.

Authentication is the event feed's: a bearer header, or the single-use ticket
subprotocol for browsers. A malformed command or a binary message closes the
socket with a policy-violation close frame. One connection holds at most 64
topics; the 65th is answered with `ViewGone`. A connection may hold at most 12
distinct calendar-month topics within that shared limit. The connection counts against the
same per-listener stream cap as the event feed.

### Topics

| Topic                | Body type                | Carries                                                                                                                                                                                                                                                                                              |
| -------------------- | ------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `sessions`           | `SessionsView`           | the session registry, finished-but-retained sessions included                                                                                                                                                                                                                                        |
| `worktrees`          | `WorktreesView`          | worktrees registered with the daemon                                                                                                                                                                                                                                                                 |
| `panel:<id>:git`     | `Section<GitStatusView>` | changed files for one registered worktree                                                                                                                                                                                                                                                            |
| `panel:<id>:pr`      | `Section<PrView>`        | cached pull request for one registered worktree                                                                                                                                                                                                                                                      |
| `panel:<id>:ci`      | `Section<CiView>`        | CI history with provider run/job ids and per-run/per-job `can_rerun`/`can_cancel` flags plus supported scopes                                                                                                                                                                                        |
| `panel:<id>:review`  | `ReviewView`             | PR base/head, mergeability, labels, description, reviews, comments and resolved review threads; provider fetch is paced at 60 s and only runs while subscribed; a worktree with no PR in the PR cache (the rows `panel:<id>:pr` projects) ends the topic with `view_gone` and makes no provider call |
| `sidebar`            | `SidebarView`            | worktrees in manual order with workspace identity, branch, placement, environment, git/PR/CI facts, folders and templates                                                                                                                                                                            |
| `status`             | `StatusView`             | daemon version and id, live session count, features, proto                                                                                                                                                                                                                                           |
| `config`             | `ConfigView`             | full flat action-to-chord projection of the daemon's effective normal key overrides; each body replaces the previous projection                                                                                                                                                                      |
| `weather`            | `WeatherView`            | the reading for the service's configured location (or none)                                                                                                                                                                                                                                          |
| `metrics`            | `MetricsView`            | the latest scrape of the service's `[metrics]` targets                                                                                                                                                                                                                                               |
| `usage`              | `UsageView`              | AI-account rate-limit windows, their history, the transcript token rollup and the model-proxy spend                                                                                                                                                                                                  |
| `notifications`      | `NotificationsView`      | newest 100 stored notifications and total unread count; user-level data                                                                                                                                                                                                                              |
| `calendar:<yyyy-mm>` | `CalendarView`           | month grid settings, expanded events and their reminder offsets for visible grid dates, plus configured clock zones; user-level data                                                                                                                                                                 |
| `pipeline`           | `PipelineView`           | bounded dispatch roster folded in the TUI pipeline board's configured stage order, with status, issue, worktree, agent and elapsed timing                                                                                                                                                            |
| `containers`         | `ContainersView`         | containers running on the service host (name, image, status, engine, thegn-owned), owned first, at most 500 rows; workspace data                                                                                                                                                                     |
| `shares`             | `SharesView`             | ingress shares and port forwards (stored rows plus what the service supervises), including their URLs, state and owning worktree; user-level data                                                                                                                                                    |
| `plugins`            | `PluginsView`            | the plugin runtime's published per-plugin counters and status-bar segments, read from the snapshot a running terminal UI publishes; user-level data                                                                                                                                                  |

`notifications.items` are ordered newest first and each item carries
`{id, kind, title, body, worktree?, repo?, url?, created_at, read}`. The
topic reads the daemon notification store and refreshes after `notify.push`,
`notify.mark_read` or `notify.mark_all_read`; remote pairings need an explicit
`--allow-topic notifications` grant. Clients validate outbound URLs before
opening them.

`calendar:<yyyy-mm>` accepts only a canonical four-digit year and two-digit
month (for example, `calendar:2026-03`); invalid months and alternate spellings
are refused as unknown topics. `CalendarView.days` covers the requested month
plus adjacent grid dates. The body carries week start, grid and agenda settings,
home zone, reminder defaults, and configured clock-zone names and formats. It
contains no clock reading: clients evaluate each zone against their own current
time. Provider reads and month expansion reuse the TUI host's existing calendar
router and cache path. Building or refreshing the view does not fire a reminder;
at-most-once reminder delivery stays on the existing host reminder path until
the TUI hydration migration transfers its single owner. Calendar topics refresh
at most once per minute while subscribed. A remote token needs an explicit
`--allow-topic calendar:2026-03` grant for each month topic it reads.

`pipeline.rows` use the same bounded dispatch roster and configured stage order
as the TUI pipeline board; each row includes its status, issue, worktree, agent,
session and dispatch timestamp. There is no age on the wire (`age` is
deprecated and always empty): a client derives elapsed time from
`dispatched_at_ms` and its own clock. `shares.items` includes persisted ingress
shares and port forwards as `{kind, target, url, expires_at_ms, worktree, state,
provider, service_owned, error}`. Its URL-bearing body is user-level. The current
share and forward stores do not record expiry, so `expires_at_ms` is null.
`state` is the share's lifecycle (`starting`, `up`, `stopping`, `failed`) and
`provider` its tunnel provider; both are empty for a forward. `service_owned`
is true for a share the service supervises (`shares.start`): it stays up after
every client has gone, and a daemon holding one does not idle-exit. A service
share is listed from the moment it starts, before it has a URL or a stored
row, and `error` carries the reason when it fails. A share a client process
owns (the terminal UI, `thegn share start`) is listed from its stored row with
`service_owned: false`.

`shares.start` and `forwards.add` are admin scope because they change what is
reachable from outside the host; `shares.stop` and `forwards.remove` are write
scope. All four act only on what the service supervises. `shares.start`
answers once the tunnel client is launching (the URL arrives on the topic) and
refuses, with `conflict`, a port that already has a record the service does not
supervise. A service does not restore its shares when it starts: the rows that
were `up` stay recorded when it stops, and the next terminal UI restores them
as its own.

`plugins` (`plugins.v1`) is the service-owned plugin runtime's published state:
`{published, live, rows, segments, truncated}`. `rows` are the per-plugin
counters `plugins.status` answers; `segments` are the status-bar segments the
plugins contribute, as `{plugin, label, text}` in drawing order (at most 32,
each text at most 160 bytes). The service starts the runtime from its plugin
configuration and owns it until service shutdown, independent of UI clients.
`live` is false, and `segments` is empty, once that runtime has stopped; the
last counters are kept. While the topic has subscribers, the service watches
the snapshot directory and re-reads it on a 30 s timer so a runtime that died
without clearing its snapshot is noticed. Segment text is whatever a plugin
chose to show, so the topic is user-level.

`containers` is time-driven: each build runs the cheap container listing (no
per-container stats) on the blocking pool and re-arms a 5 s refresh, only while
the topic is held. A terminal UI subscribes to it only when attached to a
remote service, and then draws the System tab's Sandbox section from it instead
of from its own container ticker; its stop, restart and logs keys are refused
until container control is served remotely. Every System-tab section declares
whether a remote TUI draws it from a topic (`Section::system_locality`); the
ones that still read the seat's own machine are labelled `seat`.

`pipeline.rows` and `shares.items` are **event-driven; neither has a timer**. Their bodies are pure
functions of database rows, so the only thing that makes one stale is a write.
Writers inside the daemon poke the topic directly (`dispatches.put`,
`dispatches.set_status`, session binding, the retry and reaper passes). Writers
in another process (the TUI, `thegn share`, `thegn forward`, `thegn dispatch`;
every such source file is pinned by `test/view-invalidation-ratchet.txt`) are
seen by `view_db_watch`: while at least one of the two topics is held, the
daemon watches the state directory and, when its files settle, reads
SQLite's `data_version` pragma, which moves only when another connection committed; a
moved version pokes both topics. With no subscriber there is no thread, no
watch and no read; with an idle subscriber nothing wakes. A client `refresh`
rebuilds either topic on demand.

`<id>` is `wt_` plus the first 16 lowercase hex digits of
`digest_parts("thegn-view-worktree", [registered_path])`. The path stays in
the `worktrees` row, with this stable id alongside it. Subscribe refuses an
unknown id with `ViewGone`; it never reads the DB to validate a subscription.
The panel-id registry does not depend on anyone following `worktrees`: it is
seeded when the hub binds, refreshed by every roster read (`worktrees`,
`sidebar`, `worktrees.list`), and re-read by every verb that changes the
roster (`workspaces.add`/`remove`, `worktrees.create`/`remove`/`rename`). A
subscribe for a well-formed id the registry does not know yet is held for one
paced roster refresh and refused only if the id is still unknown afterwards,
so `[worktrees, panel:<id>:git]` sent in one command, or a panel subscription
replayed after a daemon restart, resolves.
The former `panel:<percent-encoded path>` spelling remains accepted and is
resolved against the most recently rebuilt worktree roster. A
topic string this build does not know decodes as an unknown topic and is
answered with `ViewGone`; it is never a decode error, so a newer client's topic
cannot break an older daemon's stream.

Every body is JSON, defaults every field and tolerates unknown fields and enum
variants. A panel section body is `Section<T>`:
`{"state":"ready","value":…}`, `{"state":"not_configured"}` or
`{"state":"unavailable","value":{"detail":…}}`, so a client never reads an HTTP
status. A decoder reads any other `state` as unknown, whatever it carries, so a
newer daemon's section state never makes the whole body unreadable. An
unavailable `detail` is at most 2 KiB.
`not_configured` means there is nothing to show and nothing to set up here (no
pull request is known for the worktree, no CI provider resolves for it).

### Frames and the revision rule

Tags 13 to 15 exist only on this stream (tag 9 is the opt-in Lead-feed
`Notice` frame on the event stream, tags 10 to 12 are the layout frames, tag 16
is `InputAck`), so attach and event
clients never see an unknown tag and `PROTO_VERSION` stays 1:

| tag | frame          | payload                                                                                              |
| --- | -------------- | ---------------------------------------------------------------------------------------------------- |
| 13  | `ViewSnapshot` | `[hlen:u16][{"topic","epoch","incarnation","rev","schema"[,"stale"[,"stale_since_ms"]]}][JSON body]` |
| 14  | `ViewDelta`    | `[hlen:u16][{"topic","epoch","incarnation","base_rev","rev"}][JSON body]`                            |
| 15  | `ViewGone`     | JSON `{"topic","epoch","incarnation"}`                                                               |

A topic's revision starts at 1 and rises by one whenever its body changes. A
snapshot carries the current revision and replaces what the client holds,
whatever the client held. A delta carries `base_rev`, the revision it was
computed against, and `rev`; the client applies it only when `base_rev` equals
the revision it holds, and otherwise resubscribes (a `subscribe` for a topic
already held always answers with a fresh snapshot). In v1 a delta carries the
whole new body, so applying one is a replace; the `base_rev` check is what lets
row-level patches arrive later without a protocol change. `ViewGone` ends the
topic: nothing further arrives for it until the client subscribes again.
`thegn_core::view::ViewCache` implements these rules once for every client;
`thegn-client`'s `ViewStream` drives it, resubscribes on a gap and on every
reconnect, and yields only what changed.

**Identity.** Revisions restart when a topic is created again and when the
daemon restarts, so every frame (and every `views.get` reply) also carries
`epoch`, one value per daemon instance, and `incarnation`, one per life of the
topic inside it. A client that sees either differ from what it holds drops the
body and takes the snapshot that follows (`ViewCache` does: a delta from another
epoch or incarnation answers `NeedsResubscribe` and discards the held body).
`views.get` of a topic nobody streams answers `incarnation` 0 and `rev` 0. A
snapshot may be `stale`: a persisted copy served before the live build; the
first live frame for the topic replaces it, and a delta is never stale. A
`views.get` reply carries the same `stale` boolean for a persisted body.
`stale_since_ms` (additive; Unix milliseconds, absent when the writer recorded
no time) says when that persisted copy was written, on the `ViewSnapshot`
header and on `ViewReply`, so a client can draw "as of ..." and decide how long
to distrust it; `ViewCache::stale_since_ms(topic)` reads it. It is present only
while `stale` is true.
`ViewCache::mark_stale` is what a client does to everything it holds when the
connection drops.

**Latest value.** The daemon never queues frames per subscriber. Each
subscription has one slot per held topic holding the newest body; the publisher
overwrites it, and a pump hands slots to the connection at the pace the
consumer reads. A slow subscriber sees revisions jump (its `base_rev` is the
revision _it_ last received) and always converges on the newest body without
another change; it blocks neither the publisher nor other subscribers. One body
is shared (`Arc`) by every subscriber of a topic.

**Truncation.** A body that cannot be cut to fit one frame becomes
`{"state":"truncated"}`, which clients read as an explicit `Truncated` state
(`ViewData::Truncated`), never as an empty body.

### Subscriber gating, pacing and latency

With no subscriber the daemon runs nothing for a topic: no task, no timer, no
file watcher, no git and no forge call. A topic's work starts with its first
subscriber and ends with its last (a dropped connection counts).

Topics are rebuilt because something poked them, never on a clock:

- `sessions` and `status` follow the daemon's own feed hints (`Sessions`,
  `SessionExit`). The daemon emits `Sessions` on session open, exit, recording
  change, resize and attach or detach, so an attached-client count or a new
  geometry republishes. Bursts coalesce (40 ms quiet, at most one build per
  100 ms).
- `worktrees` rebuilds after `worktrees.create` through the daemon and on
  subscribe. A change made by another process directly in the state database is
  not observed until the next such trigger or resubscribe.
- **Time-driven topics** (`weather`, `metrics`, `usage`, `calendar:<yyyy-mm>`, `containers`, `pipeline`, `shares`, `panel:<id>:review`: the registry's `time_driven`
- **Time-driven topics** (`weather`, `metrics`, `usage`, `calendar:<yyyy-mm>`, `pipeline`, `shares`, `plugins`, `panel:<id>:review`: the registry's `time_driven`
  flag) change with time or with writes outside the daemon's event feed, so they have no feed
  trigger. After each build the builder may name a refresh delay
  (`TopicBuilder::next_refresh`: `[weather] refresh_interval_secs`, floored at
  600 s; `[metrics] interval_secs`, floored at 1 s; `None`, hence no timer at
  all, when the feature is not configured). That is **one** armed deadline per
  topic, re-armed after each build, living in the topic's task: with no
  subscriber there is no task and no timer, and the last unsubscribe ends it
  (`views_refresh_tests`). `weather` answers from its cache first and starts a
  single-flight background fetch when the cache is stale; `metrics` runs one
  blocking scrape pass per build and remembers each target's last good samples
  to report `stale`; `usage` runs one gather per build (`[usage]
poll_interval_secs`, floored at 60 s) on the blocking pool, records and reads
  back the window history, rolls up the model-proxy spend and projects its
  budget breaches into the notification inbox, and carries the hourly
  transcript token rollup from its own single-flight background scan (the topic
  is poked when a scan lands). A poll that finds nothing new still publishes
  (`gathered_at` moves): the client's alert state machine is driven by elapsed
  time, not only by changed numbers.
  `pipeline` and `shares` are not on this list: they have no timer (see their
  paragraph above).
- **Asking for a refresh.** The `refresh` command (`ViewControl::refresh`)
  asks the service to rebuild held time-driven topics, spaced by the registry
  row's `min_interval` (60 s for `panel:<id>:review` and calendar months, 10 s for `usage` and
  `weather`, 1 s for `metrics`; `pipeline` and `shares` also answer a refresh, spaced 1 s). Review provider failures back off exponentially,
  capped at five minutes. A
  re-subscribe only resends the current snapshot. The `r` key in the usage panel
  section and opening the usage overlay use `refresh`, over a socket or
  in-process alike.
- **Pacing belongs to the key.** The spacing between builds, and the single
  flight, are kept per canonical topic key and survive the topic ending: a
  subscription that subscribes and unsubscribes in a loop, `views.get` in a
  loop, and `refresh` in a loop all meet the same `min_interval` floor (a build
  inside it is answered from the cached body), and at most four builds run at
  once across every topic. `views.get` of a topic nobody streams serves a body
  built within `min_interval` or builds once under the key's single flight;
  inside the floor with nothing cached it fails with `unavailable` rather than
  building. New panel topics use one registered id regardless of how a caller
  spells the worktree path. The legacy path spelling is lexically normalized
  and resolved against the registered roster; a path containing `..` is no
  topic.
- **User-level topics** (`config`, `weather`, `usage`, `notifications`, `shares`, `plugins`, `calendar:<yyyy-mm>`: the registry's `user_level` flag)
  carry the token's _user's_ personal data (a configured location; account
  emails, organizations, credential homes and calendar events) rather than workspace state.
  Remote tokens are denied by default; `thegn pair new --allow-topic weather`
  and repeatable `--allow-topic usage` / `--allow-topic notifications` / `--allow-topic shares` / `--allow-topic plugins` / `--allow-topic calendar:2026-03` grants are stored with the pairing code
  and inherited by its token. Local callers may read every user-level topic.
  A denied `views.get` returns the typed `forbidden_topic` refusal naming the
  topic; a denied stream subscription closes with the same refusal name.
- Each live published topic body is atomically saved under the private state
  directory, with a schema header and an 8 MiB total cap. Writes are coalesced
  per topic with a trailing edge (the first change writes at once; changes in
  the next 3 s keep only the newest, written when the window closes; pending
  writes are flushed when the daemon stops) and run on the blocking pool. Each
  file records `written_at_ms` and the writing daemon's `origin_epoch` next to
  the body (`schema=2`; a body-only `schema=1` file still loads, with no
  time). A cold subscribe is answered with the persisted body marked `stale`
  while the live build runs; the first live publication replaces it. A
  `views.get` never prefers the persisted copy: it serves a body built inside
  the pacing floor, else runs one build bounded to 2 s, and falls back to the
  persisted body (`stale: true`) only when the build cannot finish in time or
  fails, starting at most one detached warm-up per topic however many gets
  arrive. Zero subscribers still means no timers or watchers.
- UI-process writes that still bypass the control verbs and invalidate view
  inputs are tracked in `test/view-invalidation-ratchet.txt`; each entry is
  removed when its writer moves to a verb that pokes the topic.
- `panel:<id>:git` builds on subscribe and after worktree output goes quiet
  (500 ms, at most once per 2 s and no later than 5 s into a steady stream),
  and after mutating git verbs. It watches only that worktree. Remote status
  reads use a live bridge only and never wake a suspended sandbox.
- `panel:<id>:git` carries `index_tree` (additive, optional): the tree id of
  the staged index (`git write-tree`) when the file list was read. `POST
/v1/git/commit` takes `expected_index_tree` (additive, optional); when set,
  the daemon refuses with `failed_precondition`, committing nothing, unless the
  staged index is exactly that tree, so a client that showed a staged list
  cannot commit something an agent staged or unstaged afterwards. Two git
  mutations on one worktree never run together: `git.sync` and `git.commit`
  share one in-flight reservation per worktree, and an overlapping call is
  refused with `failed_precondition`. HTTP and the CLI carry the guard; the
  gRPC `GitCommit` request does not yet.
- `panel:<id>:pr` and `panel:<id>:ci` have independent rebuild tasks and
  base refresh intervals (15 s and 30 s). An unavailable or failed provider
  read is retained as an unavailable section and doubles that topic's retry
  delay, capped at five minutes; a successful read resets the delay. CI work is
  awaited by its topic task and is cancelled when its last subscriber leaves.
- `sidebar` reuses each worktree's git glyph facts (dirty, ahead, behind) for
  up to 10 s and re-reads git only for worktrees whose facts are missing,
  expired, or whose git panel was poked or rebuilt, so a rebuild costs git work
  for the worktrees that changed rather than the whole roster.
- `sidebar` rebuilds after worktree mutations and when a panel section
  publishes changed git, PR or CI data. It reads manual order, folders and
  templates plus bridged-only git badge facts. Worktree entries carry their
  workspace slug/name/kind, branch, position, creation time, location,
  environment and observed sandbox backend/profile. `tier` and `pinned` are
  optional and omitted until the daemon has authoritative values; pins remain
  a per-client preference. CI badges preserve `cancelled`, `skipped` and
  `unknown` instead of presenting those outcomes as a pass.

A build runs off the daemon's hot paths (`spawn_blocking` for git; cache-first
PR and CI reads, with provider work limited to their own topics) and is
published only when the serialized body changed (a byte compare); an unchanged
rebuild sends nothing and keeps the revision.

**First paint.** A subscribe returns immediately. If the topic already has a
published snapshot (another subscriber started it) the snapshot is handed to the
subscription's pump before `subscribe` returns; the very first subscriber of a topic receives its snapshot
when the first build finishes, in the background, never blocking the caller.
Cold-path cost is that first build: `sessions` and `status` are a registry read
(and one lease query), `worktrees` is a database read plus one git observation,
`panel` is a `git status` plus cached reads, and CI history is given 1.5 s —
if the provider is slower the panel is published with that section
`unavailable` ("still loading") and re-published when the fetch lands.

### Backpressure and size

Each subscription holds the latest body of every held topic (see "Latest
value"); its frame queue is 16 frames and only bounds what is in flight to the
connection. Every body fits one
frame: a producer cuts a too-large body down (git files, CI runs, sessions,
worktrees) and sets `"truncated": true`, and the frame encoder replaces a body
that would still exceed the 1 MiB payload cap with `{"state":"truncated"}`
rather than emit an oversize frame. Content larger than a frame is paged through a
fetch capability, never inlined.

### Seat versus workspace: which masthead and statusbar data is a topic

The deciding rule is the inventory's (`api-bypass-inventory.md` section 6): if
the result belongs to the user's **seat** (display, keyboard, clipboard, local
clock, battery) it stays in the client and works when the client is remote; if
it belongs to the **workspace** (credentials, configured locations and
accounts, repositories, the service host's resources) it is a service topic, and
a second client attached to the same workspace sees the same value.

| Widget (bar)                                               | Side           | Topic / source                      | Why                                                                                                                                                                                                                                |
| ---------------------------------------------------------- | -------------- | ----------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| weather                                                    | workspace      | `weather` (this slice)              | location and provider are in the service's config; the reading is cached in its database                                                                                                                                           |
| calendar events, reminders                                 | workspace      | `calendar:<yyyy-mm>` (this slice)   | account credentials and event cache live in the service; reminder offsets are data, while at-most-once delivery remains the existing host reminder path                                                                            |
| calendar world clocks                                      | both           | zone list from `calendar:<yyyy-mm>` | configured zones are workspace data; the client evaluates them against its own clock                                                                                                                                               |
| AI usage, proxy spend                                      | workspace      | `usage` (this slice)                | OAuth credentials and the model proxy are the service's; the gather, history and spend rollup run there                                                                                                                            |
| usage alert toast, inbox row                               | seat           | fed from the `usage` topic's data   | the alert state machine lives in the client (`handlers/usage_alert.rs`) and observes every poll; delivery of a notification is the seat's act (inventory section 6). The proxy's _budget_ alerts are the service's own inbox write |
| fleet burn badge                                           | workspace      | `fleet` (planned)                   | provider tokens and the worktree join are the service's                                                                                                                                                                            |
| LOC, per-worktree size, disk                               | workspace      | `measure` (planned)                 | describes worktrees on the service host; `target/` pruning is a service policy job                                                                                                                                                 |
| metrics scrape chips                                       | workspace      | `metrics` (this slice)              | the scraped endpoints are workspace services, reachable from the service host                                                                                                                                                      |
| masthead state-DB banner                                   | workspace      | `status.state_db` (planned)         | the database is the service's                                                                                                                                                                                                      |
| CPU, memory, swap, load, GPU, disk free, process list      | workspace host | `monitor:<tab>` (planned)           | they answer "can this workspace take more work?": the service host. Local mode: same machine                                                                                                                                       |
| battery, local clock and zone, link latency and reconnects | seat           | client probes, never topics         | they describe the user's device and the path to the service; a browser shows what it can                                                                                                                                           |

A chip that mixes the two says so (the host name appears when the service host
is not the seat). Today's stats chips sample the machine the TUI runs on; they
are workspace-host data and move behind `monitor:<tab>` in a later slice, so
until then a remote TUI would show its own machine's numbers.

### How the TUI consumes topics

The terminal UI is a view-stream client like any other. The plumbing, written
once in `crates/thegn-host/src/view_feed.rs`, is what every later slice reuses:

1. **Obtain the handle.** `control_handle::open_for_tui` runs the pure
   `select_transport` and opens the handle: the local daemon's socket when
   `[daemon] enabled` (found or started by `ensure_daemon`, as for panes), the
   in-process service (`daemon::tui_seed`, its own database connection) when
   it is `false`. It runs on a runtime task, never on the UI thread and never
   before the first frame, and only once some topic is wanted (a configuration
   that draws none of these widgets opens no connection and starts no daemon).
   `--connect` (8b.7) will fill the two remaining `SelectInputs` fields.
2. **Pump into the loop.** The handle's stream pump pulses the loop's `Waker`
   (`ui_waker::TermWaker`) when a frame was queued, at most once until the loop
   drains. On a wake the loop calls `ViewFeed::drain`, which empties the stream
   into a `ViewCache` and returns the topics that changed. No polling task and
   no timer exist on the client; the loop still blocks with no timeout. A
   dropped connection reconnects with a capped backoff (five tries, then it
   reports once and the widgets keep what they show).
3. **Map to damage.** `view_feed::channel(topic)` names the narrowest damage
   channel: the masthead and statusbar widgets are `bars`, so a view delta never
   recomposes chrome (`render_plan`: bars-only is `Incremental`, an empty drain
   is `Skip`). A topic nobody has mapped is `Chrome`.
4. **Where the cache lives.** In the loop, owned by `ViewFeed`; the model keeps
   its own copy of what a widget draws, so a reconnect that clears the wire
   cache never blanks a bar. An `apply_*` function folds a topic into the model
   and returns whether anything changed; an identical redelivery repaints
   nothing.
5. **Subscribe by need.** `wanted_topics(cfg)` lists the topics the
   configuration draws; a reload calls `set_wanted`, which subscribes,
   unsubscribes, connects or releases. The service builds nothing for a topic
   nobody wants.

**Config reload.** What a client _draws_ from a section (staleness thresholds,
which widgets exist) reloads in the client, which re-subscribes when the set of
wanted topics changes. What the service _produces_ (a weather location or
provider, a metrics target, the usage accounts and cadence, and normal key
overrides) reloads in the service. There is no `config.reload` verb; the service watches its own
configuration directory (`daemon/view_config.rs`), re-admits the file through
`config_startup::reload` after a 200 ms trailing debounce, stores the result as
the configuration its producers read (`view_config::current`, not the boot
snapshot), and pokes exactly the topics whose inputs changed. The watcher
starts at the first subscription of a config-driven topic and not before; with
no subscriber there is no thread, no watcher and no read. The same mechanism
serves a daemon and the in-process host, so a second client attached to the
same service sees the same re-pointing. A poked topic rebuilds through its
normal pacing (`min_interval`) and re-arms its refresh timer from the new
values, so a reload takes effect within one `min_interval` (10 s for weather).
What it re-reads is the _service process's_ capture (`--config`, `--set`,
profile), not a client's private overrides.

### Planned topics

The registry of topics is open: adding one is a row in the daemon's `REGISTRY`
(kind, pacing, feed trigger) and one builder arm. The terminal UI builds its
`FrameModel` (`chrome.rs`) from these topics, zone by zone; the planned topics
carry these field groups:

| Planned topic            | `FrameModel` field groups                                                                                                                                                            |
| ------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `sidebar`                | `sidebar_rows`, `sidebar_workspaces`, `sidebar_status`, `sidebar_window_titles`, `sidebar_db_worktrees` / `_folders` / `_terminals`, `workspace_envs`, `zone_catalog`                |
| `bars`                   | `stats`, `fleet`, `connectivity`, `state_db`, `plugin_segments`, `drawer_bar`, `loc`, `accent` (`metrics`, `usage*`, `model_proxy_spend` and `weather*` are their own topics, above) |
| `pins`                   | `pins`, `shares`, `forwards`, `preview`                                                                                                                                              |
| `notifications`          | `notify_*`, `notification_delivery*`, `dispatches`, `timeline`                                                                                                                       |
| `panel:<worktree>:<sec>` | `panel` sections beyond git, pull request and CI (issues, containers, `containers*`, `container_*`, `procs`, disk), one topic per section                                            |
| `session`                | daemon-owned layout: `tabs`, `active_tab`, `app_tabs`, `daemon_panes`, `pane_count`, `pane_owners`, `sync_panes`                                                                     |
| `config`                 | resolved presentation config: `sidebar_display`, `keyhints`, `chord_hints`, `mode_chip`, theme and glyph choices                                                                     |

Per-client view state stays in the client and is never a topic: selection,
scroll, focus flags, filters, open menus and drags, zoom and maximise, overlay
state and window geometry.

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
reflects the presented token. For a device token it also returns `device` — the
bound policy's kind, capabilities, worktree paths (verbatim, matchable against
`overview.get`), `max_input_bytes` and `input_agent_panes_only`. Push: reserved
(`/v1/push/register`), not in v1.

The scope-enforcement guarantees are pinned by
`crates/thegn-svc/src/control/tests.rs` (router-level, with a recording
fake proving rejected requests perform zero actions).

## Scope and lifetime decisions currently in effect

These are current contracts; changing them needs an explicit owner decision:

- There is no separate `observe` scope. `read` includes live plaintext,
  scrollback and snapshots for every terminal, and is the default pairing
  scope.
- User-level view topics such as `usage` and `weather` are marked in the view
  catalog and are denied to remote tokens by default: a pairing's topic
  allowlist starts empty and is widened only by `thegn pair new --allow-topic`.
  Local (unix-socket) callers read every user-level topic. This does not add a
  separate `user` scope; a `read` token alone never reaches them.
- `write` effectively implies admin access through the local unix socket when
  a daemon-spawned process connects as the same uid. TCP still requires the
  explicit token scope.
- The hosted TUI's shutdown refusal is a UX guard only. A same-uid local peer
  can still stop the service by killing its sessions or process.
- Redeemed control tokens have no expiry by default (`expires_at = NULL`);
  operators can revoke them.
- The most recent interactive writer sets the PTY size. A remote write token
  can therefore resize a shared session.
- Revocation published by the daemon closes streams promptly. A database
  change made outside the daemon and token expiry are detected by the periodic
  re-check, currently bounded at 15 seconds.

## Idempotency keys

A mutating request marked `by-key` in `test/mutating-verbs.tsv` honours an
`Idempotency-Key` header (22 to 32 characters from `A-Za-z0-9_-`; a malformed or
repeated header is `400 bad_request`, never ignored). The daemon advertises the
`idempotency.v1` feature in the HTTP `Hello`; without the header behaviour is
unchanged, and gRPC refuses the key on a keyed verb with `unimplemented`
(`idempotency_unsupported`) and does not advertise the feature.

The key is looked up only after authentication and is scoped to the caller's
principal (`t:<pairing id>`, or `local` for a same-uid unix peer), so one
pairing can neither replay nor detect another pairing's key; it grants no
privilege. The request fingerprint covers the capability, the canonical JSON
body, the method, the route, the concrete path and the query string: the same
key with anything different is `400 bad_request` ("reused for a different
request"). `actions.invoke` is recorded under its target capability when the
target is keyed; the same key sent directly to the target route is a different
request and is refused as a reuse, never applied twice.

The claim is written before the handler runs (and before any git reservation),
and the handler runs to completion and records its reply even if the caller
disconnects. A duplicate while it runs is `409 in_progress` (`Retry-After: 2`).
A duplicate after completion returns the stored status and body with
`Idempotent-Replay: true` and runs nothing; the audit log records one
`replayed` entry and no second `ok`. Only deterministic answers are stored: a
`429`, a `401`/`403` or any reply with `retryable: true` frees the key (the
retry runs), while a timeout or a 5xx without `retryable` leaves the key
answering `503 outcome_unknown` (inspect the state, then use a new key). A claim
left by an earlier daemon process also answers `outcome_unknown` after a
restart; it is never re-run. Replies of secret-bearing verbs (`pairings.issue`,
`auth.ws_ticket`, `doctor.bundle`, `secret.*`) are never stored: their replay is
`409 already_applied`. Stored rows live 24 hours; each principal keeps at most
2000 rows and 1 MiB of reply bodies (the oldest completed bodies are dropped
first, leaving the row so a duplicate still answers `already_applied`).

## Error responses

HTTP errors use the additive envelope `{ error: string, code: string,
retryable: bool, retry_after_ms?: u64 }`. The retry fields
are additive; older clients can ignore them, and older servers may omit them.
`retryable` tells clients whether an unchanged retry is expected to make
progress. `retry_after_ms` is optional and is also reflected by the HTTP
`Retry-After` header in whole seconds, rounded up. The `error` message remains
human-readable; `code` is a stable identifier from the closed vocabulary
`not_found`, `no_scope`, `conflict`, `unimplemented`, `internal`,
`unauthorized`, `bad_request`, `failed_precondition`, `resource_exhausted`,
`unavailable`, `pending_approval`, `action_local`, `action_host_only`,
`action_catalog_missing`, `forbidden_topic`, `in_progress`, `rate_limited`,
`outcome_unknown`, `gone`, or `already_applied`. Clients should branch on `code` rather than
prose. `in_progress` and `already_applied` are HTTP 409, `rate_limited` is 429, `gone` is 410, and
`outcome_unknown` is 503 (it is never `retryable`: the request may have taken
effect, so inspect before acting again). `resource_exhausted` remains 413 for
payloads that exceed fixed limits. Admission and search-permit exhaustion use
`rate_limited` with `retryable: true` and a retry delay: a refused SSE stream is
a real 429 with `Retry-After`, while a WebSocket (events, views, attach) has
already upgraded, so the refusal is one text frame carrying the same envelope
followed by a close (code 1008, reason `rate_limited`). Ordinary `unavailable`
errors are not automatically retryable. A no-op commit (`nothing to commit`) is
`failed_precondition` (412). Older servers that omit `code` or the retry fields
remain readable by clients, which treat omitted fields as absent/default.
