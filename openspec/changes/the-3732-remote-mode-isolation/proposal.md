# THE-3732 RT-7 remote mode: isolation, gating, placeholder ratchet

## Why

`thegn --connect` sends the panes and the view stream to a remote server, but
every other part of the terminal UI still runs against the local machine: it
opens the local state database, runs git, polls pull requests and CI, and heals
local checkouts. The screen then mixes two machines, and connecting to a server
writes to a local state directory nobody asked to use.

## What Changes

- Remote mode is decided once, before the configuration is admitted, and makes
  the whole process a client. It starts no local model build, refresh ticker,
  database writer, glyph scan, pull request or CI poller, or startup heal.
- A tripwire counts local database opens and git and forge launches in remote
  mode. It panics in development builds and warns once per kind in release
  builds.
- The client keeps its preferences per server, in
  `$XDG_STATE_HOME/thegn/clients/<daemon_id>/`.
- Every zone declares its source on a remote server. A zone that the server
  cannot stream yet shows a placeholder, and a shrink-only list pins those
  zones.
- Actions that need a local session are refused with a status message.
- `thegn pair new --preset tui` mints the scopes and user-level topics the
  terminal UI needs, never admin.

## Impact

- Affected spec capability: `remote-client` (new).
- Adds one CLI flag, `pair new --preset`. `pair new --scope` still defaults to
  `read`. No configuration key changes.
- Until the panel and the center stream from the server, a remote terminal UI
  shows the server's sidebar and bars only.
