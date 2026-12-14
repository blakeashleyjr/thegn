# Design: Codex app-server worker on ChatGPT plan usage

## Eligibility and registration (owner evidence outstanding)

The repository shows that thegn is open source under MIT OR Apache-2.0 and
runs as a local application. Those facts do not establish program approval or
complete registration. The published OSS flow uses first-time dynamic
registration with `client_id=dynamic_agent_client`, a stable
`ext_agent_host_id` for each runtime, and the app's consistent
`agent_name_hint`. The callback returns the issued `client_id`; the app must
persist that ID and reuse it for later authorization. The plan permission is
`chatgpt.tokens.use.direct`; the documented scope set also includes
`openid profile email offline_access resource.invoke
chatgpt.tokens.use.direct`. Authorization uses a loopback callback with PKCE
and the resource
`https://api.openai.com/v1`.

These are documented program requirements, not registration evidence for
thegn. No owner-issued `client_id`, accepted registration, or confirmed
eligibility is recorded in this repository. The route stays unavailable until
the owner completes registration and records that evidence. Sources:
[Registration and sign-in](https://developers.openai.com/siwc/token-sharing-open-source/sign-in),
[Sign in with ChatGPT terms](https://openai.com/policies/sign-in-with-chatgpt-terms/).

## Token custody and box control

The existing proposal's access-token-only injection is not the documented
self-hosted VM procedure. That procedure transfers the selected registration's
protected credential record over a secure channel, preserves the VM's own
stable host ID, and lets the VM manage later refreshes. The record includes
the issued `client_id`, access and refresh tokens, and retained metadata such
as the ID token. Persistent credentials must remain under the user's control.
The app-server child receives the current access token as `ACCESS_TOKEN`;
renewal requires refreshing the credential record, restarting app-server,
then resuming its saved threads.

Thegn has no SIWC registration, protected credential record, refresh flow,
box launcher, or user consent control yet. The provider must not be routed
until those pieces establish that the VM is controlled exclusively by the
authenticated user, that requests are only for the connected application,
and that the user expressly consents to background use. Do not treat a
bearer-token environment variable alone as supported custody. See the
[self-hosted VM guide](https://developers.openai.com/siwc/token-sharing-open-source/self-hosted-vms)
and [terms section 3.1](https://openai.com/policies/sign-in-with-chatgpt-terms/).

## App-server configuration

The plan token is sent as a bearer credential, so the endpoint is fixed to
`https://api.openai.com/v1`; HTTPS alone does not establish OpenAI ownership.
The documented provider settings are:

```toml
model_provider = "openai_chatgpt_plan"

[model_providers.openai_chatgpt_plan]
name = "ChatGPT plan"
base_url = "https://api.openai.com/v1"
env_key = "ACCESS_TOKEN"
wire_api = "responses"
requires_openai_auth = false
supports_websockets = false
```

App-server uses stdio with the local adapter and HTTP/SSE for Responses.
It sets `store: false` and `stream: true`. Thread history remains on the box
and `thread/resume` works with that setting. Codex restarts with the refreshed
`ACCESS_TOKEN` before resuming live threads.

## Worker adapter and limitations

One worker is one tagged app-server thread. The adapter supports start, steer,
interrupt, approvals, status, events, inventory, resume, collection, and
archive. Approval IDs include a connection generation while replies preserve
the original typed RPC ID. Reconnect publishes a new transport only after
its handshake succeeds, then attempts every tracked live thread independently.

Responses tools are limited as documented: hosted image generation, file
search, Code Interpreter, native computer use, hosted MCP/connectors, and
`tool_search` are unsupported. Web search depends on model and account or
workspace policy. Codex's local shell, MCP tools, and child agents are
separate from hosted Responses tools. The route is not enabled until the
eligibility and custody work above is complete. See
[Codex app-server](https://developers.openai.com/siwc/token-sharing-open-source/codex-app-server)
and [preview limitations](https://developers.openai.com/siwc/token-sharing-open-source/preview-limitations).

## Remaining delivery work

The adapter and its hermetic fake do not integrate with a configured
environment. `worker::provider_for` currently exposes only `fake-worker`.
Still outstanding are owner registration and eligibility evidence, a
user-controlled credential store with refresh, consent and exclusive-box
controls, the authorized box launcher and normal runtime routing, and the
owner's live Sprites proof. THE-2899 remains open until those are complete.
The locally recorded Linear project is `Thegn hosted execution — pools and
recovery`; this lane could not independently verify that ownership in Linear.
