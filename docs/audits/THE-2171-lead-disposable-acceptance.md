# THE-2171 Lead native acceptance

The manual disposable-profile runbook is replaced by the process integration
test [`lead_native_acceptance_process.rs`](../../crates/thegn-host/tests/lead_native_acceptance_process.rs).
It starts the real isolated daemon and the real newline-delimited MCP server,
with private state/config/cache/runtime roots. It does not start an agent or
configure a provider.

Run it with:

```sh
cargo nextest run -p thegn-host lead_native_acceptance_is_isolated_and_operator_boundaries_hold
```

The test observes `overview.get` and the fixture-only notification list through
MCP, then performs one `notifications.ack` on the seeded local fixture row.
Separately, it stores a Lead `pipeline.start` rule asking for merge autonomy.
The daemon creates the precise approval scope from the stored normalized rule:
`rule:lead:the2171-fixture / arm / <body digest>`. The operator resolves only
that returned triple through `thegn api call approvals.resolve`. The approval
does not authorize or cause the unrelated notification acknowledgement.
The rule is never given an event, so it cannot open a worker session.

The `read,write` MCP catalog must omit `approvals.resolve` and
`automations.halt`, and direct MCP calls for those unknown operator tools must
fail. `automations.pause` is a separate write-scoped route; it is not the
operator halt route. The test uses the operator CLI `thegn lead pause`, checks
the durable paused status and empty killed-session report, then confirms the
daemon has no live sessions.

The HTTP/CLI operator routes for exact approval resolution and halt are
available. No API gap requires a reduced subset. This source test is not
execution evidence by itself: the coordinator should run the focused nextest
command on the target host and attach the result to THE-2171. No provider,
credential, actual agent, live tracker item, or non-fixture workspace is used.
