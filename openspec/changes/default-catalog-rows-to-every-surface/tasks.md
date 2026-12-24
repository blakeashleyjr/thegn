# Tasks

- [x] Default `cap()` rows to every surface; add `restricted(..)` with a typed
      reason and a test that every narrowed row has one.
- [x] Derive plugin reachability from the HTTP route, scope and a reasoned
      exclusion list; regenerate the plugin schema snapshot.
- [x] Expose `views.get`, `actions.list`, `actions.invoke` and `hello` as MCP
      tools.
- [x] Show restricted rows and reasons in `thegn api coverage`.
- [x] Authorise `actions.invoke` at both agent doors against the caller's own
      scopes: `write` plus the mapped capability's scope, the door's exclusion
      list, and the MCP terminal-input opt-in.
- [x] Refuse user-level `views.get` topics at both doors; confine MCP view
      reads (sessions rows, panel topics) and action targets to the serving
      worktree; accept `panel:<path>` topics.
- [x] Report the caller's own scopes from `hello`; keep typed MCP error codes.
- [x] Exclude `info.get`, `sessions.layout` and `sessions.layout_update` from
      plugins until the daemon can bind a plugin identity.
- [ ] Bind a plugin or MCP identity in the daemon (topic entitlement, Info
      redaction, session-owner admission) so the three excluded rows can be
      re-exposed, and so the door checks can move behind the daemon.
