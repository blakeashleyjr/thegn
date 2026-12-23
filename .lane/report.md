Verdict: implementation-ready

## Fix pass changes

- `crates/thegn-proto/src/action_authz.rs`: `invoke_resource` is now action-aware. `merge-drain` prefers `args.worktree`, then outer worktree/path/session. `zone-assign` prefers `args.repo`, then outer path, worktree, session. All other actions are unchanged. This matches the dispatch arms in `native_actions.rs`.
- Test added: `merge_drain_and_zone_assign_audit_the_target_dispatch_acts_on` covers args-only, conflicting (args vs outer) and fallback targets for both verbs. The existing resource-order test still covers other ids.
- `openspec/changes/add-native-client/action-routes.md:481`: restored the full `git.sync` row (backing with Push, Pull and Fetch, and the `git-push`, `git-pull`, `git-fetch` unblocks). The alternatives are written as prose so no `\|` remains in the table cell.
- `crates/thegn-host/src/daemon/native_actions.rs` (nit): collect directly into `missing_sorted` and sort in place. `missing` had no other users.

## Unsure / not checked

- Could not run the ratchet script or any build (sandbox refused compound commands). Please run it.
- `invoke_resource` uses `req.args.get(key).and_then(|v| v.as_str())`. `args` is a `serde_json::Value`, so `get` on a non-object returns `None`. The closure borrows `req`, and the returned `&str` lives as long as `req`; I believe lifetime elision is fine.
- The restored markdown row is not column-padded; the formatter may re-pad it.
