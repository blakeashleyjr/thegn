# Scope persistent provider Nix store reuse

THE-427-S3 requires provider Nix store reuse to follow authenticated cache and
launch trust identity. Existing stores and checkpoints without that identity
must not be reused across trust scopes.

This change records the missing restart, cross-worktree, and checkpoint-restore
contract. Current code can conservatively refuse manual and warm-spare restore
when host-cache substitution is configured, but does not yet carry a complete
trust identity through host-volume selection or restart. Those cases remain
open until the implementation and regression coverage land.
