- [x] Add a pre-provision refusal for implicit Sprites credential withholding
      on Claude and Codex `agent run` launches.
- [x] Include a typed `--json` error and clear credential/security choices.
- [x] Add tests for unset credentials and explicit policy behavior.
- [x] Lift the refusal when the project remembered "forward" for the provider
      (THE-3396).
- [x] Check the selected backend's harness, and re-check before a quota retry
      onto another backend (THE-3396).
- [x] Drive the refusal from each provider's effective model grant and the
      harness's login need, and accept keys from active bundles (THE-4639).
