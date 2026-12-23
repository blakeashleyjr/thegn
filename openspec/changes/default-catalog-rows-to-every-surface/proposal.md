# Default catalog rows to every surface

## Why

THE-3965 (SR-03): most capability catalog rows hand-picked a narrower
`SurfaceSet` with no stated reason, and plugin reachability was a per-row
`Surface::Plugin` tag. As a result 95 of 133 HTTP capabilities, including
read-only ones such as `views.get`, `actions.list`, `ci.runs` and `git.diff`,
were not plugin-callable, and nothing showed why.

## What Changes

- A catalog row reaches every surface by default. A row that claims fewer of
  the declarable doors (HTTP, gRPC, CLI, MCP) carries a typed
  `restricted_because` reason, pinned by test.
- Plugin reachability is derived, not tagged: every row with a generic HTTP
  route is plugin-callable, gated by the plugin's scopes, unless it is
  admin-scoped, streaming (the event feed stays bridged as `on_event`; other
  streams wait on SR-39), or named in a reasoned exclusion list (`merge.add`,
  `daemon.shutdown`, `pairings.*`, `auth.ws_ticket`, and the existing policy
  exclusions `sessions.record`, `sessions.search`, `workers.approve`,
  `approvals.redeem`, `mcp_proxy.profile_env`).
- `views.get`, `actions.list`, `actions.invoke` and `hello` become MCP tools
  and plugin host calls, gated by scopes. Because both doors forward over the
  daemon's local-admin socket, each enforces the caller's own authority
  first: `actions.invoke` needs `write` plus the mapped capability's scope and
  honours the door's exclusions (and the MCP terminal-input opt-in),
  `views.get` refuses user-level topics and is confined to the serving
  worktree over MCP, and `hello` reports the caller's scopes. `info.get`,
  `sessions.layout` and `sessions.layout_update` are plugin exclusions until
  the daemon can bind a plugin identity.
- `thegn api coverage` (text and `--json`) lists every row that does not reach
  every surface with its reason(s).
- The plugin schema snapshot `docs/api/plugin-api-0.6.json` is regenerated.

## Out of scope

- New gRPC messages for the narrowed rows.
- Plugin streams (SR-39).
