# THE-3573 reviewer fix-pass handoff

Reviewed the prior implementation at commit `4df0cf30bc7e94278c97560dcecf571bfe3272ac`. This uncommitted fix pass addresses both review findings.

- `crates/thegn-host/src/voice_worker.rs`: newline-terminate the disabled-request fixture; malformed startup requests now emit a fixed, bounded, credential-free diagnostic. The regression includes a schema type mismatch and `secret-canary` token.
- `crates/thegn-svc/src/fly/mod.rs`: preserve non-ready create intents during IP lookup and compare the locked ledger row with the pre-GraphQL snapshot before writing. Replaced or retired rows are left untouched. Tests cover a pending intent and a ledger replacement during lookup.
- `openspec/specs/control-plane/spec.md`: document the voice worker startup failure protocol and the parent's session failure behavior.

Static source review only; no Rust tests/builds ran, as required by the lane. The batch gate should run `voice_worker_startup_failures_emit_failed_events`, `graphql_ip_lookup_preserves_a_pending_create_intent`, and `graphql_ip_cache_write_skips_a_ledger_row_replaced_during_lookup`, plus existing relevant tests. `git diff --check` passed. The lane ratchet command completed but reported existing ignored-result violations in `crates/thegn-core/src/git_memo.rs` and `crates/thegn-metrics/src/cpu_freq.rs`; neither file is changed here.

The designated handoff directory `/home/blake/.local/state/thegn/worktrees/f32d942db3119d53f725f68301850ea8c2eaa990ac3711a0f8f91a9eddb97ff4/pipeline/THE-3573/` could not be created because the parent is read-only. This repository handoff is the fallback. AgentMemory could not be updated because no AgentMemory service or write tool is exposed in this session.

Reviewed commit `4df0cf30bc7e94278c97560dcecf571bfe3272ac`; source citation paths: `crates/thegn-host/src/voice_worker.rs`, `crates/thegn-svc/src/fly/mod.rs`, and `openspec/specs/control-plane/spec.md`.
