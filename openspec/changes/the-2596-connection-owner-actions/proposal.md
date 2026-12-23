# THE-2596: value-free Connections owner actions

Add a core contract for Connections actions that keeps the selected provider,
account, client, and permission scope in the confirmation payload. Dispatch
revalidates that exact target and invokes only its configured provider or
authoritative policy owner. Credential replacement carries no credential value.

The contract is independent of UI and provider SDKs; adapters use it without
putting secrets in inventory, URLs, logs, or process arguments.

The daemon lists the targets on `bindings.list` (`connections`) and applies one
confirmed action with the admin-scoped `connections.act`. Three owners are
configured: coding-agent credential homes (disconnect a managed account),
issue-tracker accounts (reconnect by an owner-side credential check) and the
account-binding policy (grant and revoke which account a workspace's agents
launch with). Every other action is listed as unsupported with its reason, and
the native client shows those reasons, the selected identity and the permission
scope before a second Enter confirms.

## Not in this change

- An interactive sign-in or credential replacement started from Connections.
  Both need a terminal or a credential value; they are listed as unsupported.
- Disconnecting an issue-tracker account, which is a config edit.
- macOS runtime evidence and live provider fixtures.
