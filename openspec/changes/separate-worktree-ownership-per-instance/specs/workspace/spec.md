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

Config load SHALL refuse a dev instance whose `worktrees_dir` resolves to the
stable instance's store, and any other instance whose `worktrees_dir` resolves
to the dev instance's default store. `worktrees_dir` SHALL default to
`THEGN_DIR/worktrees`. With `THEGN_CHANNEL=dev`, `branch_prefix` SHALL default
to `tgd/`.

#### Scenario: Dev config names stable's store

- **WHEN** the dev instance loads a config whose `worktrees_dir` resolves to the
  store in stable's `config.toml`, or to stable's default when that is unset
- **THEN** the load fails and names `worktrees_dir` and stable's store
