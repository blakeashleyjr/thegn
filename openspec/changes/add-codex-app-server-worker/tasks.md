# Tasks — Codex app-server worker (THE-2899)

- [ ] 1. Confirm eligibility for ChatGPT plan usage and register thegn
  (`ext_agent_host_id`, loopback OAuth with PKCE, plan-usage scope). Owner
  action. The programme docs were unreachable from the implementing
  environment.
- [x] 2. Design: token custody, box config, renewal by restart and
  `thread/resume`, and limits (`design.md`).
- [x] 3. `codex-app-server` `WorkerProvider` over the app-server JSON-RPC, with
  a fake app-server, the conformance suite and transport tests.
- [x] 4. Render the box `config.toml` for the `openai_chatgpt_plan` provider.
- [ ] 5. Local OAuth client and token storage (needs task 1).
- [ ] 6. Sprites and Vercel launchers that start `codex app-server` with
  `ACCESS_TOKEN` and connect `JsonLineTransport::spawn_child`. Then add the
  `provider_for` routing entry and its config and help.
- [ ] 7. Live proof: one Sprites run on the owner's plan.
