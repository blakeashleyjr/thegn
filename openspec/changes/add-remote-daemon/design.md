# Design

The remote daemon is a long-lived remote process reached through a connector.
It keeps state under an isolated path derived from the remote home identity:
`XDG_STATE_HOME=<remote>/.../thegn/remote/<home-digest12>`. It exits after the
configured idle period when no session or explicit keepalive hold requires it.
The daemon is transport-independent and accepts only the connector's
binary-safe stream contract.

The client compares exact `version + git_sha` values from `remote-info` before
opening work. A mismatch fails closed. An `OpenSpec.shell` request is
authoritative only when the open reply echoes `honoured`; when `shell` is set,
`argv` MUST be empty. Open is optimistic and the reply is the confirmation.
Keepalive is held only through the connector's explicit `hold` lease.

Install delivery is compressed and content-addressed. The install decision
defaults to `ask`, and the documented default target includes
`aarch64-unknown-linux-musl`. Delivery and state paths are isolated from the
interactive user's ordinary state. This is owner decision E11 (THE-2163,
option 1): `ask` rather than `auto`, an isolated state directory rather than a
shared one, and an exact match rather than a version range. `auto` may be added
later as a config value. Git bundle sync is branch-scoped to
`refs/heads/<worktree-branch>` and is unavailable when the connector is not
binary-safe.

Remote control connections are token-only even when tunneled through a local
transport. A tunnel proves reachability, not same-UID identity or authority.
The generic observer gains a `connector` source kind. Recovery budgets are
bounded separately by source class so a connector outage does not inherit a
different transport's retry assumptions.

Dial-home is only permitted as a generic AI-free worker on the dev channel; its
implementation belongs to `add-dial-home-worker` (WS09-P8-01). Remote CLI and
catalog rows describe transport and daemon state without presenting a
connector as a sandbox boundary.

## Spike results

WS09-P0-05 records the selected artifact and measured compressed delivery size
here.
