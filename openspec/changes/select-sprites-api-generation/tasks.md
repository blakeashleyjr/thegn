# Tasks

- [x] Add `api_version = 1 | 2`, retain the version 1 default, and route the
      selector through provider factories and the normal CLI provider path.
- [x] Send the Sprites 2 version header on supported provider, inspection, and
      retained session requests; preserve version 1 request behavior.
- [x] Implement version 2 create, paged listing, delete confirmation, one-shot
      HTTP exec, and raw file writes with bounded request/response handling.
- [x] Read binary files and list directories over bounded Sprites 2 exec output
      for seeding and sync.
- [x] Return typed unsupported errors before absent endpoint requests and reject
      unsupported memory policy before create.
- [x] Surface `Retry-After` as a typed rate-limit delay and avoid clearing an
      ambiguous creation intent.
- [x] Report configured generation and bounded token reachability in doctor.
- [x] Add fake API regressions for v2 lifecycle, exec stream, write, rate limits,
      unsupported routes, and host CLI/doctor selection.
- [x] Update the provider-seams contract and user help; retain existing config
      ratchets and reload coverage.
- [ ] Run the centralized Rust and fake API verification gates.

Config ratchet disposition: `provider.api_version` is included in the existing
new-config-key ratchet and the `env.*` reload rule. Env-overlay and Home Manager
tests intentionally exclude named environment provider tables, so they need no
fixture changes for this key.
