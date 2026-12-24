## ADDED Requirements

### Requirement: Worktrees belong to the instance that created them

Creating a local worktree SHALL record the creating instance, identified by its
state directory, in the worktree's Git admin directory. An instance SHALL NOT
remove, prune the registration of, or automatically adopt a worktree recorded
for another instance, SHALL NOT delete that worktree's branch, and SHALL report
the owner. An unreadable owner record SHALL be treated as another instance's. A
worktree without a record SHALL behave as unowned.

#### Scenario: Prune meets another instance's worktree

- **WHEN** two instances with separate databases use one repository and
  `thegn wt prune --merged --apply --delete-branch` runs in one of them
- **THEN** the other instance's worktree and branch remain and the report says
  `owned by <instance>`

#### Scenario: Another instance's folder is temporarily missing

- **WHEN** stale Git registrations are pruned while a worktree of another
  instance has no folder
- **THEN** that worktree's registration remains

#### Scenario: Legacy worktrees are claimed

- **WHEN** `thegn wt claim` runs without a path
- **THEN** every unowned local worktree in the instance's database is recorded
  as its own, and worktrees of other instances are left alone and reported

#### Scenario: A worktree is handed over

- **WHEN** `thegn wt claim <path>` names a worktree of another instance
- **THEN** the calling instance becomes its owner

### Requirement: Instances do not share a worktree store

Config load SHALL resolve both installed instances' effective worktree stores
through their supported routes, config layers and environment overrides. It
SHALL compare canonical paths and refuse either instance when the effective
stores resolve to the same location, including custom stores and path aliases.
The refusal SHALL identify the conflicting store and provide a deterministic
recovery path for configurations that already share it. `worktrees_dir` SHALL
default to `THEGN_DIR/worktrees`. The dev instance SHALL default
`branch_prefix` to `tgd/` when no explicit channel or config value overrides
that default, including tolerant config recovery.

#### Scenario: Dev config names stable's store

- **WHEN** the dev instance loads a config whose `worktrees_dir` resolves to the
  store in stable's `config.toml`, or to stable's default when that is unset
- **THEN** the load fails and names `worktrees_dir` and stable's store

#### Scenario: Either instance resolves to the peer's custom store

- **WHEN** stable or dev has an effective custom `worktrees_dir` that
  canonicalizes to the other instance's effective store
- **THEN** config admission refuses the shared store, including when the paths
  use aliases or were routed by environment overrides

#### Scenario: Dev route has no channel override

- **WHEN** the dev installation loads config without `THEGN_CHANNEL` and
  without an explicit `branch_prefix`
- **THEN** both normal admission and default recovery use `tgd/`
