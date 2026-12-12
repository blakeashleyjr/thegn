# THE-2291 handoff

## Evidence

- Implementation commit: `098bcb4fe6290c588e03327d975aba004d9e7720`.
- Adapter: `crates/thegn-proxy/src/upstream.rs`; configuration: `crates/thegn-core/src/config_model_proxy.rs` and `crates/thegn-proxy/src/config.rs`.
- Pinned fixture: `crates/thegn-proxy/tests/fixtures/azure-openai-chat-2024-10-21.json`.
- Static formatting (`rustfmt --edition 2024`) and `git diff --check` pass.
- Mac bridge attempts for core/proxy clippy and targeted nextest all failed before Cargo because `the Mac build host` did not resolve. Compilation, clippy and tests remain unverified.
- Review fix: Azure buffered and streaming dispatch now refuse an unresolved or whitespace-only API key before building a request (`azure_openai_refuses_an_unresolved_api_key_before_building_a_request` in `crates/thegn-proxy/src/upstream.rs`). The core/proxy clippy and focused core/proxy nextest commands were retried; all again failed before Cargo because `the Mac build host` did not resolve.

## Decisions and follow-ups

- This slice implements Azure OpenAI deployment-based Chat Completions only: API key auth, pinned API version, native endpoint path, and OpenAI-compatible request/response/SSE handling.
- It does not qualify account identity, region, retention, managed identity/token renewal, quota, provider errors, pricing, or receipts. Add policy evidence and prove region/retention exclusions happen before transmission.
- Add authorized-identity denial and token-renewal evidence; connect API secrets through the host broker.
- Qualify AI Studio, Vertex, and Bedrock separately, including Vertex workload identity and Bedrock request signing.
- No cloud smoke test was run; no cloud credentials were used.

The `just agent-context THE-2291` handoff path printed under `~/.local/state/thegn/worktrees/...` could not be created because that filesystem is read-only in this session. This file is the worktree fallback.
