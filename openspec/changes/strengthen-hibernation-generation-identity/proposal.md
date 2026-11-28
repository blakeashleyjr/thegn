# Strengthen hibernation generation identity

Hibernation snapshot generations currently use a 64-bit random suffix. Increase
the cryptographic generation space to 128 bits so captures with the same
repository state and timestamp retain collision-resistant immutable identities.

## Scope

This change addresses generation identity only. Repository/worktree authority
keys, filesystem publication races, encryption policy, sensitivity admission,
and restore cleanup remain separate work under THE-442.
