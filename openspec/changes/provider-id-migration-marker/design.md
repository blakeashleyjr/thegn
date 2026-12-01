# Provider identity migration marker

Generated and token-expanded IDs for built-in API-backed providers are resolved
through a durable host marker before provider construction. The marker key
contains the derivation version, exact worktree path, provider kind,
credential-free account fingerprint, and configured identity template. The
selected canonical ID is reserved for that key in the same serialized update.

The marker is rooted beneath the private VPS state directory and uses the
existing no-follow directory handle plus owner-only atomic publication helper.
An existing marker is authoritative and is returned byte-for-byte. A malformed
or conflicting marker, unavailable local ownership evidence, or a duplicate
canonical reservation fails before any provider request. Explicit static IDs
retain their shared semantics; warm-pool bindings are accepted only when they
are already typed canonical components.

Generated IDs now use a 12-character base36 digest. On first resolution after
the upgrade, a v1 marker remains authoritative and is upgraded atomically. If
there is no marker, the old six-character candidate is adopted only when its
local lifecycle record proves the same provider, owner, and account. Otherwise
the widened candidate is reserved. This preserves known sandbox names without
trusting an unowned legacy collision. Unix/Windows race proof remains a
separate follow-up.
