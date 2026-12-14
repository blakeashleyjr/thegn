# Add the Codex app-server worker on the ChatGPT plan

Linear: THE-2899 (follows THE-2877; overlaps THE-2790 and THE-2233)

## Why

The Codex cloud path only fires a task and collects its result. OpenAI's
"ChatGPT plan usage" programme for open-source, locally run apps lets an app
run `codex app-server` with a Sign in with ChatGPT access token that bills the
user's plan, including on a VM the user controls. thegn can run that on a
Sprites or Vercel box and expose it as an interactive worker: send, steer,
interrupt, approvals and a transcript. The plan pays for the model; the box is
metered compute.

This replaces forwarding the user's Codex login into the box (THE-2790,
THE-2233) with the sanctioned token flow.

## What changes

- Add the `codex-app-server` worker provider in
  `thegn-svc::worker::codex_app_server`. It drives one app-server connection
  over line-delimited JSON-RPC: `thread/start`, `thread/name/set` (the
  idempotency tag), `turn/start`, `turn/steer`, `turn/interrupt`, the
  app-server's approval requests, `thread/list`, `thread/items/list`,
  `thread/resume` and `thread/archive`.
- Claim every interactive capability (spawn, status, cancel, results, send,
  events, interrupt, approve, inventory, archive). Do not claim bundle input,
  branch output or egress control: those belong to the box substrate.
- Bill the model as `included`, and refuse a metered spec in preflight.
- Render the box's `config.toml` for the `openai_chatgpt_plan` model provider
  (`env_key = "ACCESS_TOKEN"`, `wire_api = "responses"`). The token reaches
  the box only through the app-server process environment.
- Renew a token by restarting the app-server and calling `thread/resume` on
  each live thread.
- Map the plan-limit 429 (`subscription_sharing_usage_limit_exceeded`) to a
  rate-limited provider error and fail a turn that hits it with a log note.

## Not in this change

- Registering thegn in the plan-usage programme and confirming that thegn is
  eligible. The programme docs were not reachable from the implementing
  environment. The owner must do both before the provider is routed.
- The loopback OAuth (PKCE) client, local token storage, and the
  `provider_for` routing entry. Without a registered app id there is nothing
  to wire.
- The Sprites and Vercel launchers that start the box-side app-server and
  hand its stdio to `JsonLineTransport::spawn_child`.
- A live proof on the owner's plan.

## Impact

Additive. Provider I/O is async on tokio and stays outside `thegn-core` and
the host event loop. No config key, CLI verb or help page is added until the
provider is routed.
