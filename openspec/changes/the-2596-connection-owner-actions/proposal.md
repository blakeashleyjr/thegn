# THE-2596: value-free Connections owner actions

Add a core contract for Connections actions that keeps the selected provider,
account, client, and permission scope in the confirmation payload. Dispatch
revalidates that exact target and invokes only its configured provider or
authoritative policy owner. Credential replacement carries no credential value.

This slice is intentionally independent of UI and provider SDKs; adapters can
use it without putting secrets in inventory, URLs, logs, or process arguments.
