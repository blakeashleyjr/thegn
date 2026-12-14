# Add the Codex app-server worker on the ChatGPT plan

Linear: THE-2899 (follows THE-2877; overlaps THE-2790 and THE-2233)

## Why

The Codex cloud path only fires a task and collects its result. OpenAI
documents a Sign in with ChatGPT plan-usage flow for eligible open-source apps,
including a self-hosted VM procedure. This repository does not establish the
thegn's eligibility or owner registration. The adapter below is not routed:
OAuth, refresh-capable credential custody, box control, consent, normal runtime
integration and a live Sprites proof remain outstanding.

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
- Render the documented `openai_chatgpt_plan` config with the fixed OpenAI
  endpoint and required auth and WebSocket flags. The app-server process gets
  the access token through `ACCESS_TOKEN` after a protected credential record
  has been transferred to an exclusively user-controlled box.
- Renew a token by restarting the app-server and calling `thread/resume` on
  each live thread.
- Map the plan-limit 429 (`subscription_sharing_usage_limit_exceeded`) to a
  rate-limited provider error and fail a turn that hits it with a log note.

## Not in this change

- Owner registration and evidence of eligibility. The owner must complete the
  dynamic registration and record its issued `client_id`, runtime host ID, and
  granted plan scope before the provider is routed.
- The loopback OAuth (PKCE) client, protected credential record, token refresh,
  express background consent, exclusive-box controls, and normal
  `provider_for` routing. These are required before the provider is exposed.
- The Sprites and Vercel launchers that start the box-side app-server and
  hand its stdio to `JsonLineTransport::spawn_child`.
- A live proof on the owner's plan.

## Impact

Additive. Provider I/O is async on tokio and stays outside `thegn-core` and
the host event loop. No config key, CLI verb or help page is added until the
provider is routed.
