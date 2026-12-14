# Tasks — Codex app-server worker (THE-2899)

- [ ] 1. Owner: confirm thegn's eligibility, complete dynamic registration,
  and record the issued `client_id`, the persisted runtime `ext_agent_host_id`,
  and granted `chatgpt.tokens.use.direct` scope. Repository and public docs do
  not prove owner registration or eligibility.
- [x] 2. Document the published registration flow, protected credential
  transfer and VM-owned refresh, endpoint settings, limits, and the conditions
  that keep routing disabled until user control and consent are implemented
  (`design.md`).
- [x] 3. `codex-app-server` `WorkerProvider` over the app-server JSON-RPC, with
  a fake app-server, the conformance suite and transport tests.
- [x] 4. Render the box `config.toml` for the `openai_chatgpt_plan` provider.
- [ ] 5. Implement SIWC OAuth, issued-client registration, per-runtime host
  IDs, protected credential storage, token refresh, and express background
  consent (after task 1).
- [ ] 6. Establish exclusive user control of the chosen provider box; transfer
  the protected refresh-capable credential record securely, then implement
  the authorized launcher and normal runtime integration. `provider_for`
  currently exposes only `fake-worker`, so configured environments cannot
  start or recover this adapter.
- [ ] 7. Live proof: one Sprites run on the owner's plan after tasks 1, 5, and
  6 are complete.
