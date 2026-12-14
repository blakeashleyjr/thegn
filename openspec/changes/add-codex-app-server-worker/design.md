# Design: Codex app-server worker on the ChatGPT plan

## Eligibility (open: owner action)

The issue asks to confirm that thegn qualifies as an open-source, locally run
app and to register it through the supported flow (`ext_agent_host_id`,
loopback OAuth with PKCE, the plan-usage scope). What the repository shows:

- thegn is open source (`MIT OR Apache-2.0`, `LICENSE-MIT`,
  `LICENSE-APACHE`).
- thegn runs locally on the user's machine. The remote box is a VM that the
  user provisions under their own Sprites or Vercel account.

What could not be checked: the programme pages
(`developers.openai.com/siwc/token-sharing-open-source`, `/codex-app-server`,
`/self-hosted-vms`, `/preview-limitations`) and the Sign in with ChatGPT
terms. Neither host resolves from the implementing environment. So the
registration steps, the scope name, the `base_url`, token lifetime, and the
exact wording of terms §3.1 are unverified. The owner registers the app and
records the issued `ext_agent_host_id` and endpoint. If the programme turns
out to exclude thegn, close THE-2899 with that evidence and delete the
provider.

## Token custody

- The user runs the loopback OAuth (PKCE) flow locally. The token is stored
  under the user's control with the same file-permission rules as other
  worker secrets (`thegn_core::worker_untrusted::WorkerSecretRef`). That
  client is not built yet; it needs the registered app id.
- The token is transferred to the box as described in the programme's
  "Self-hosted VMs" guide. In thegn's terms, it is set only as `ACCESS_TOKEN`
  in the environment of the app-server process, through the substrate's exec
  environment channel. It never goes into `config.toml`, argv, the worker
  ledger, an event or a log line.
- Background use requires the user's express consent (terms §3.1, as quoted
  in the issue). Requests must also come from a runtime that only that user
  controls. So the provider is opt-in per environment and never shared across
  owners.

## Box configuration

`launch::box_config_toml` renders:

```toml
model_provider = "openai_chatgpt_plan"

[model_providers.openai_chatgpt_plan]
name = "<display name>"
base_url = "<https endpoint from the registration>"
env_key = "ACCESS_TOKEN"
wire_api = "responses"
```

`base_url` has no default. It comes from the registration, and it must be
`https`. Values that could break out of a TOML string are refused. The
box-side command is `codex app-server`, which serves on stdio. The schema was
checked against codex-cli 0.177.4. That binary contains no built-in
`openai_chatgpt_plan` provider, so the provider must be defined in
`config.toml` as shown.

## Worker model

| Worker verb | App-server call |
| --- | --- |
| spawn | `thread/start` (plan provider, `on-request` approvals, `workspace-write` sandbox), `thread/name/set` to `thegn-worker:<ledger id>`, `turn/start` with the prompt |
| status / events | notifications `turn/started`, `item/completed`, `turn/completed`, `serverRequest/resolved`, `thread/status/changed`; after a restart `thread/resume` + `thread/items/list` |
| send | `turn/steer` with `expectedTurnId` while a turn runs; `turn/start` after an interrupt |
| interrupt | `turn/interrupt` (no-op when idle) |
| approve | reply to `item/commandExecution/requestApproval` / `item/fileChange/requestApproval` with `accept` / `decline` |
| cancel | decline open approvals, `turn/interrupt`, mark cancelled (idempotent) |
| collect | `codex-app-server://thread/<id>` transcript reference |
| inventory | `thread/list` filtered by the tag prefix; complete only when paging ends |
| archive | `thread/archive` |

States: a completed turn completes the worker and a failed turn fails it. An
interrupted turn leaves the worker running and waiting for the next message.
A finished worker refuses `send`, because the ledger state is terminal.
Follow-up work starts a new worker.

Event ids come from app-server ids (`item:<id>`, `turn:<id>:<phase>`,
`approval:<request id>`). A reconnect that replays history yields the same ids,
and the durable log dedupes them. An approval is resolved once, whether the
resolution comes from thegn's reply or from the server's
`serverRequest/resolved`. Server requests the worker does not handle are
answered with a JSON-RPC error, so a turn never waits on thegn forever. These
include user input, MCP elicitation, dynamic tool calls and
`account/chatgptAuthTokens/refresh`.

## Token renewal

A running app-server cannot take a new token. Renewal therefore works like
this: stop the app-server, start it again with the new `ACCESS_TOKEN`, then
call `CodexAppServerProvider::reconnect` with the new transport. That runs
`initialize` / `initialized` and `thread/resume` on every live thread.
Approval requests owned by the dead process are closed in the log. Thread
history lives in the box's Codex home, so it survives the restart.

## Limits (as stated in the issue; to re-check against the programme docs)

- The Responses wire API only (`wire_api = "responses"`).
- No hosted tools: web search and similar tools that OpenAI runs are not
  available on plan tokens.
- `store: false`: no server-side response storage. The transcript of record
  is the app-server's own thread history on the box.
- A spent allowance returns 429 `subscription_sharing_usage_limit_exceeded`.
  A JSON-RPC error with that code or with HTTP 429 maps to
  `ProviderError::RateLimited`, honouring `retryAfterSeconds` when present
  and otherwise backing off one hour. A turn that fails with
  `usageLimitExceeded` / `rateLimitExceeded` or that code fails the worker,
  and the log gets a note saying so.
- The user sets a weekly cap per app. thegn does not track it locally; the
  429 is the signal.
- Preview: per the docs, host-specific attribution and revocation for
  transferred sessions are "not yet available". A leaked box token cannot be
  revoked per host, so boxes must be single-tenant and short-lived.

## Testing

Hermetic tests use a fake app-server that speaks the v2 JSON-RPC with
schema-shaped payloads. It runs in two modes: in-process, where every message
round-trips through JSON text, and over a byte stream, which exercises the
real `JsonLineTransport`. The provider passes the worker conformance suite.
The live proof (one Sprites run on the owner's plan) waits for registration.
