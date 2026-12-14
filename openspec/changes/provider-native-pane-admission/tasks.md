# Tasks

## 1. Launch admission

- [x] 1.1 Refuse native provider panes with active hostname rules before
      provider construction and credential forwarding.
- [x] 1.2 Cover allow-list and block-list refusals with core policy tests.
- [x] 1.3 Document the native pane limitation in sandbox network help.
- [ ] 1.4 Add provider capability attestations and immutable effective-policy
      identity, then test attested acceptance with a mock provider.
- [x] 1.5 Replace implicit passthrough credential forwarding with explicit
      per-provider-account trusted grants for the native pane purpose; resolve
      before setup execs/uploads and cover default denial, account mismatch,
      model-policy refusal, untrusted overlays and revocation.
- [x] 1.6 Show `provider-managed (unverified)` in the visible native pane label.
