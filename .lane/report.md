Verdict: implementation-ready

Fix pass for THE-3965 review. Nothing was compiled, run or validated (no cargo/just/python allowed here); the ratchet script and `scripts/delivery_state.py validate` could not be run (the sandbox required approval). Please run both.

## Changes by finding

1. **Action scope at both doors.** `crates/thegn-proto/src/action_authz.rs`: new `agent_invoke_refusal(id, held, door_admits)` reusing `action_requirements`; refuses when the door vetoes the mapped capability or the caller lacks any required scope.
   - Plugins: `handlers/plugins.rs` `host_call_args_check` (called from `authorize_host_call`, so the denial is audited); the veto is `plugin_exclusion()`.
   - MCP: `cmd/mcp.rs` `McpGate { scopes, allowed }` threaded into `fetch_state`; `mcp_action_refusal` vetoes any mapped capability not in the server's final allowed tool set.
2. **Terminal-input interlock.** Same MCP veto: `sessions.input` is absent from `allowed` without `--allow-session-input`, so `paste-register` is refused before any daemon call.
3. **Principal-specific rows.**
   - `views.get`: new `agent_topic_refusal` (known, non-user-level topics only) at both doors.
   - `info.get`, `sessions.layout`, `sessions.layout_update`: added to `PLUGIN_EXCLUSIONS` with reasons (reasoned exclusion rather than mediation). `open-info` reaches `info.get` through the action veto as well.
   - Edited `docs/api/plugin-api-0.6.json` (3 ids removed) and three `plugin` cells in `docs/superpowers/specs/control-api.md` by hand.
4. **MCP worktree confinement.** `views_get_refusal`: only `sessions`, `worktrees`, `status`, and the serving worktree's own `panel:<path>`; `retain_serving_sessions` filters `body.sessions`; `action_target_refusal` requires an explicit `worktree`/`session` target to belong to the serving worktree.
5. **Topic format.** `thegn-core/src/mcp/state.rs`: replaced the slash/percent rejection with `TopicId::parse` not `Unknown`. `docs/help/ai-usage.md` updated.
6. **hello and error classes.** `clamp_hello_scopes` (proto) intersects the daemon's scopes with the caller's grant; plugins via a private `HELLO_HELD_SCOPES_KEY` param the handler overwrites (a plugin cannot set it), MCP directly. The MCP arm now maps daemon errors with `state_control_error_message` and build_call errors to -32602.
7. **OpenSpec/delivery.** Delta spec gains the "Agent doors authorise native actions and views as the caller" requirement and MODIFIED versions of the SURFACE_GAPS and CI requirements; scenario heading fixed. New entries in `delivery/index.json` (active, THE-3965) and `delivery/issues.json` (also reordered the existing THE-3721/THE-3895 pair, which was out of numeric order). `tasks.md` ticks the new work and keeps one unchecked task for daemon-side identity binding. `proposal.md` and `docs/help/plugin-sandboxing.md` updated.

## Tests added
- proto `action_authz`: `an_agent_door_enforces_every_mapped_scope_on_the_real_caller` (Write-only denied for Git/Admin, door veto beats all scopes, permitted passes), `an_agent_door_reads_only_non_user_level_view_topics` (incl. `panel:` spellings), `a_hello_reply_reports_the_callers_grant_not_the_sockets`.
- plugins.rs: `actions_invoke_enforces_the_mapped_scope_and_exclusions_for_the_plugin` (through `host_call_check` + `authorize_host_call`, audit Denied/Granted), `views_get_refuses_user_level_topics_and_the_unsafe_rows_stay_excluded`.
- mcp.rs: `native_actions_are_authorised_against_the_servers_own_grant`, `refused_actions_and_topics_never_reach_the_daemon` (through `fetch_state`, typed -32001), `view_topics_are_confined_to_the_serving_worktree` (two worktrees' sessions and panels).
- routes.rs: `build_call_sends_a_panel_view_topic_as_one_path_segment`.
- state.rs: greeting test now uses the real action id `fork-session` and checks `panel:` topics and `..` traversal.

## Unsure points
- `agent_invoke_refusal` closures take `&'static HostCapability`; the proto tests reuse an `open` non-capturing closure by copy (should be `Copy`).
- `fork-session` maps to `sessions.fork` (assumed in `MCP_STATE_CAPS` and write-scoped; verified in the list, not compiled).
- Test paths rely on `TopicId::parse` canonicalising `panel:/repo/current/../other` to `Unknown`.
- Hand formatting of new code may differ from rustfmt output.
- `fetch_state` now takes a `&McpGate`; the only other caller (a test) was updated.

## Not done
- Nit on `events.subscribe` audit (the bridge is deliberate; not changed).
- Daemon-side principal binding (the unchecked task); `actions.invoke` Session-route actions with no `worktree`/`session` argument are not further confined over MCP, and `path` targets are not checked.
- Plugin `session`/`worktree` targets for `actions.invoke` are not confined (plugins have no serving worktree).
