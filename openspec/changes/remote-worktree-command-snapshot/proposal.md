# Remote worktree command snapshots

Linear: THE-2966, THE-2967-S2-S1

## Why

Remote builder jobs need a reproducible representation of a worktree's
uncommitted state. The capture boundary must preserve content and executable
modes while refusing paths or inputs that cannot safely be replayed elsewhere.

## Contract

- A snapshot is identified for transport by `(base_sha, patch_hash)` and carries
  sorted changed file entries, including additions, modifications, and
  deletions.
- Entry names are UTF-8 repository-relative paths. Absolute paths, parent
  traversal, protected credential paths, and symlinks that cannot be replayed
  within the reconstructed tree are refused. Credential matching for
  `.cargo/credentials*` and `.config/gh` is ASCII case-insensitive.
- Regular file bytes are captured through a no-follow filesystem handle rooted
  at the opened worktree. File and aggregate byte budgets bound memory use.
- Symlink target bytes are preserved exactly when supported; unsupported target
  encodings are refused instead of rewritten.
- The source tree pin must equal the Git tree object ID produced by replaying the
  manifest onto the base. It is distinct from the transport identity.
- An internal exact-commit source resolves a claimed full commit id and
  captures only that commit's files, independent of branch, index, or working
  tree state. Unknown ids and ids that do not resolve exactly are refused
  before runner admission.
- Exact-commit capture includes the reviewed project workflow files
  `.claude/settings.json` and `.envrc`; all other protected credential and
  agent-state paths remain excluded.

## Slice status

Slice 1 is in progress: the core manifest capture and initial safety checks are
implemented. Independent tracked-content discovery, complete file/directory
transition replay, and an independently verified Git tree OID remain required
before this slice is complete. Remote execution, slot leases, CLI, control API,
MCP, and doctor integration remain later deliverables.
