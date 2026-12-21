# THE-2821 host identity and split-host attach

Complete the host-relation helper with a backward-compatible authenticated
daemon greeting, shared local host identity, and relation state derived from
the active control connection. Add named-host attach by resolving a dedicated
control endpoint and credentials associated with the alias; placement-host
configuration alone is not a control endpoint registry.

The current implementation only provides the pure relation helper. Wire
identity, connection-state integration, named-host attach, reconnect and
endpoint-switch updates, and production-path coverage remain pending.

With no attach argument, `thegn attach` lists local daemon sessions. With a
session identifier, it attaches to that local session. With a named host, it
resolves the host's paired control endpoint and credentials, then uses the same
host-relation and scope-resolution path as local attach. Unknown aliases point
to both `thegn host add` and `thegn pair` for recovery.
