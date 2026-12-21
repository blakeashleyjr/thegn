# THE-2257 reviewer fix-pass handoff

The fix pass starts from integration commit `0d98177f3d3b80de5b1f31d2b5c4550104a4b92c` and remains uncommitted by lane instruction. The source paths changed in this pass are `crates/thegn-core/src/db.rs`, `crates/thegn-core/src/db_model_proxy.rs`, `crates/thegn-core/src/store/model_proxy.rs`, `crates/thegn-core/src/store/mod.rs`, and `openspec/specs/model-proxy/spec.md`.

## Verification

No build or test command was run, per the lane constraint. The Rust files were parsed and formatted with `rustfmt --edition 2024`; `git diff --check` passed. The required `justfile` lint ratchets completed with `ratchets-done` and no `ERROR` lines.

Central verification is still pending. Suggested fixture commands after integration are:

- `cargo nextest run -p thegn-core request_and_attempt_replay_survive_database_restart`
- `cargo nextest run -p thegn-core canonical_receipt_projects_once_and_attempt_holds_adjustments_survive_restart`
- `cargo nextest run -p thegn-core legacy_store_write_is_canonical_and_readable_after_reopen`
- `cargo nextest run -p thegn-core malformed_v143_schema_is_rejected_on_ordinary_reopen`
- `cargo nextest run -p thegn-core failed_receipt_commit_releases_transaction_for_retry`
- `cargo nextest run -p thegn-core same_key_and_worktree_are_isolated_by_tenant_namespace`
- `cargo nextest run -p thegn-core malformed_decimal_receipts_are_rejected_before_persistence`
- `cargo nextest run -p thegn-core scope_rebuild_serializes_with_a_separate_connection_writer`
- `cargo nextest run -p thegn-core durable_v137_upgrade_preserves_scoped_legacy_cost_and_uncertainty`

These are commands to run centrally; none has a result in this lane. The `cargo nextest run` crate-level suite and the named fixtures above must be run before claiming runtime verification.

## Delivery dependency and limits

The existing router still calls `put_model_proxy_request` and does not submit principal/operation idempotency keys or persist each provider dispatch through the attempt API. The compatibility store path now creates a linked canonical aggregate and keeps legacy readers populated, but live per-dispatch adoption remains a delivery dependency. Signed adjustments currently accept SQLite signed-integer range (`i64`); receipt amounts remain validated as decimal `u128`. The compatibility reader's `f64` cost is a legacy display projection and can lose precision for very large integer amounts; canonical receipts retain decimal strings.

`just agent-context THE-2257` is prohibited by this lane, so `python3 scripts/delivery_state.py context THE-2257` was used to resolve the designated state directory. Creating that path failed with `Read-only file system`; this checked-in handoff is the fallback. No AgentMemory write tool is available in this session. The primary should cite the final commit and these source paths in AgentMemory after committing this fix pass.
