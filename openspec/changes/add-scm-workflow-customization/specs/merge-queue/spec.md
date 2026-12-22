# Merge Queue

## ADDED Requirements

### Requirement: The land strategy is configurable

thegn SHALL support `[merge_queue] land_strategy` = `merge` (default, today's
2-parent fold commit), `squash` (one single-parent commit carrying the merged
tree), or `rebase` (the branch's commits replayed one at a time in the object
database), overridable per workspace. Every strategy MUST preserve the
existing land guarantees: the target ref advances only by object-DB fold +
gate + CAS, never a working-tree merge; a branch already an ancestor of the
target is a no-op; a conflict at any step defers the whole branch (no partial
replays land). The land commit message SHALL be rendered from a configurable
`land_message` template using the shared prompt-template engine.

#### Scenario: Squash lands one commit

- **WHEN** a three-commit branch drains with `land_strategy = "squash"` and
  gates green
- **THEN** the target advances by exactly one commit whose tree equals the
  merge result and whose sole parent is the previous target tip

#### Scenario: Rebase replay stops on conflict

- **WHEN** a branch drains with `land_strategy = "rebase"` and its second
  commit conflicts with the target
- **THEN** no replayed commit lands, and the branch defers with the conflict
  recorded exactly as a conflicting merge fold would

#### Scenario: Default is unchanged behaviour

- **WHEN** `land_strategy` is unset
- **THEN** the fold produces the same 2-parent merge commits as before this
  change

### Requirement: thegn-created commits can be signed, and never prompt

When `[merge_queue] sign_commits = true`, fold/land commits SHALL be created
with `-S` (deferring key and format — GPG or SSH — to the user's git config
under the active identity). Signing MUST be non-interactive: the invocation
runs with terminal/askpass/display prompts disabled, explicitly closes its
commit-message pipe before waiting, and has a dedicated bounded deadline. On
timeout its Unix process group (or direct child on other platforms) SHALL be
killed and the child reaped. Output capture MUST be bounded and MUST NOT wait
for inherited pipe handles retained by a signer/hook descendant after Git
exits. A signing failure SHALL be classified as an infrastructure error that
stops the drain with a clear reason — it MUST NOT mark the branch `needs_human`
and MUST NOT dispatch the fixing agent.
Independent of that key, the `snapshot_dirty` snapshot commit
SHALL honor `[git] override_gpg` like every other background history
operation, so an ambient `commit.gpgSign = true` can never hang a background
snapshot on a passphrase prompt.

#### Scenario: Signed fold commit

- **WHEN** a branch lands with `sign_commits = true` and a non-interactive
  signing setup
- **THEN** the created land commit carries a signature verifiable by
  `git verify-commit`

#### Scenario: Signing failure never blames the branch

- **WHEN** signing fails (agent locked, key missing, would-prompt)
- **THEN** the drain stops with a signing-infrastructure reason, the branch
  keeps its status, and no agent is dispatched

#### Scenario: A would-prompt signer reaches the commit deadline

- **WHEN** an automated fold signer or hook does not exit before the dedicated
  background-commit deadline
- **THEN** thegn terminates and reaps the commit process, reports an actionable
  infrastructure timeout, leaves target and branch refs unchanged, and does
  not dispatch an agent

#### Scenario: A failed hook leaves an output-holding descendant

- **WHEN** a commit hook exits but a forked descendant retains its stdout or
  stderr handle
- **THEN** thegn returns Git's failure without waiting for that descendant,
  and leaves refs unchanged

#### Scenario: Snapshot commit cannot hang

- **WHEN** `snapshot_dirty` snapshots a worktree in a repo whose git config
  sets `commit.gpgSign = true` and `[git] override_gpg = true`
- **THEN** the snapshot commit completes unsigned instead of waiting on a
  pinentry

### Requirement: Custom merge drivers defer and rerere uses a private cache

Driver-governed work that requires execution SHALL defer under the 17 October
2026 decision recorded on THE-133; isolated execution belongs to THE-226.
When a conflicted path is governed by a configured custom `.gitattributes`
`merge=<driver>`, thegn SHALL identify it with `git check-attr` and defer the
branch without executing the driver. When `[merge_queue] rerere = true`, the
fold SHALL use a queue-private rerere cache and may import recorded shared
repository `rr-cache` entries read-only. It MUST NOT modify the shared cache.
A rerere-resolved merge MUST still pass the gate before landing. Queue-private
rerere cache maintenance SHALL prune only cache directories, and a malformed
or unremovable entry MUST NOT prevent pruning other entries. Clean folds MUST
NOT pay any worktree or attribute-check cost.

#### Scenario: Driver-governed conflict defers without execution

- **WHEN** a fold conflicts on a path whose merge is governed by a configured
  custom driver
- **THEN** the branch is deferred with the driver and path identified, the
  driver is not executed, that branch does not land, and unrelated clean
  candidates may still land

#### Scenario: A shared rerere resolution is imported read-only

- **WHEN** `rerere = true` and a conflicted path has a previously recorded
  shared rerere resolution
- **THEN** the resolution may be imported into the private cache and used by
  the fold, while the shared cache remains unchanged and the branch still
  runs the gate before landing

#### Scenario: A private trained resolution is replayed on a later drain

- **WHEN** `rerere = true` and a previous drain trained a resolution in the
  queue-private cache for the same conflict
- **THEN** a later drain may replay that private resolution without writing to
  or depending on the shared repository cache, and the resolved fold still
  runs the gate before landing

#### Scenario: A stray rerere cache file does not stop cache pruning

- **WHEN** queue-private rerere maintenance prunes a cache containing more than
  1024 directories and a stray file
- **THEN** it leaves the file alone and prunes eligible cache directories

#### Scenario: A failed oldest rerere removal does not consume the pruning budget

- **WHEN** queue-private rerere maintenance must remove an old directory but
  that entry cannot be removed
- **THEN** it continues through later candidates until it has removed the
  required number of directories or has exhausted the candidates
