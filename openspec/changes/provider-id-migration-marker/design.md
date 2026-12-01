# Provider identity migration marker

Generated and token-expanded provider IDs are resolved through a durable host
marker before provider construction. The marker key contains the derivation
version, exact worktree path, provider kind, credential-free account
fingerprint, and configured identity template. The selected canonical ID is
reserved for that key in the same serialized update.

The marker is rooted beneath the private VPS state directory and uses the
existing no-follow directory handle plus owner-only atomic publication helper.
An existing marker is authoritative and is returned byte-for-byte. A malformed
or conflicting marker, unavailable local ownership evidence, or a duplicate
canonical reservation fails before any provider request. Explicit static IDs
and warm-pool bindings retain their existing shared/bound semantics.

This slice deliberately keeps the six-character generated suffix unchanged.
Digest widening, legacy adoption of old IDs after widening, and Unix/Windows
race proof remain separate follow-ups.
