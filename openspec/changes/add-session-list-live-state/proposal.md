## Why

Clients that render a session roster currently need one `sessions.wait` call
per pane to learn whether a live agent is blocked. The phone home list needs
that state and the agent identity in the `sessions.list` response.

## What Changes

- Add optional `state` and `agent` fields to `SessionInfo`.
- Populate live rows from actor-published state and mark agent programs.
- Keep finished rows on `final_state` and omit the live `state` field.
- Preserve old clients by defaulting missing fields and omitting empty values.

Out of scope: changing the gRPC proto, wait behavior, or the session database.
