# Profiles

## MODIFIED Requirements

### Requirement: A session move transfers the selected worktree state cold

Thegn SHALL provide the admin-only CLI operation
thegn session move <worktree> --to-profile <name> [--kill] [--dry-run] [--json]
(sessions.migrate, Verb::MigrateSession, CLI surface only). The selector MUST
be the exact stored worktree path in the active source session. It SHALL select
every tab_groups row for that session and path, including multiple groups, and
all of their group_tabs rows. The target profile MUST already exist and the
operation MUST NOT reroot the process, load target config, or copy credentials,
identities, tokens, accounts, pairings, secrets, layouts, global caches, queue
state, or other profile-global data.

The transferable set SHALL additionally include the source worktree
registration when present, the sidebar pins and collapse marks under the exact `<group>` segments and
their children, taken from each profile's client-preferences document or, for
a profile whose document has not imported them yet, from the `ui_state` rows
`collapse:<group>`, `pin:<group>` and `pin_ordinal:<group>`. It SHALL also include every `agent_dispatches` row for the path, its
`agent_dispatch_notes`, and only the active session's `session_state.pin_state`.
It MUST preserve cwd data without printing its contents. By default, it MUST drop pane commands, scrollback,
dispatch reports, free-form dispatch notes, and dispatch note rows. With
`--include-history`, it MUST preserve those content-history fields without
printing their contents. Artifact and chunk paths are dropped. It MUST exclude
session_attention, whole-session active-tab state, and all unrelated rows.
Worktree paths, branches, group ordinals, and tab ordinals remain unchanged.

The move is cold by definition. Live source daemon sessions are the union of
sessions owning the exact worktree, daemon ids referenced by selected pane
state, and dispatch session ids. Without --kill, any confirmed live id MUST be
listed and block the move. With --kill, each live id MUST be stopped through
the source daemon control client and a subsequent listing MUST confirm that no
survivor remains. A registered but unreachable source daemon MUST fail closed
when referenced sessions cannot be disproved. Imported pane_sessions and
dispatch session_id values MUST be cleared; target resurrection creates fresh
target-profile daemon sessions.

#### Scenario: A cold move carries all selected state

- **WHEN** a worktree has no live source daemon sessions and is moved to an
  existing target profile
- **THEN** all selected groups/tabs, worktree registration, sidebar state
  (pins and collapse marks),
  dispatches/notes, and the active session's running-pin state are available in
  the target, while target-owned worktree metadata and active-tab focus are
  preserved

#### Scenario: Live sessions block without explicit kill

- **WHEN** a selected worktree has live daemon sessions and --kill is absent
- **THEN** the move reports the exact live ids and both stores are unchanged

#### Scenario: Kill is explicit and source-scoped

- **WHEN** the user repeats the move with --kill
- **THEN** the source control seam kills and re-lists the sessions before any
  target write, and imported rows contain no source daemon ids

#### Scenario: A source compositor cannot race cleanup

- **WHEN** another interactive instance owns the source profile
- **THEN** the move refuses before opening either migration store

#### Scenario: Credentials remain within each process profile

- **WHEN** state is imported and later resurrected by the target profile
- **THEN** the panes use only the target profile's config, identity, and
  clear-then-allowlist environment; no source credential-bearing data crosses

#### Scenario: Sidebar pins and collapse marks follow the worktree

- **WHEN** a worktree whose group is pinned and collapsed in the source
  profile's client preferences is moved to a target profile with no running
  interactive instance
- **THEN** the target's preferences contain the same pin (after its existing
  pins, in source order) and collapse marks, the source's preferences lose
  exactly those entries, and every other preference in both documents is
  unchanged

#### Scenario: Preferences are merged before the source is cleaned up

- **WHEN** merging into the target's preferences fails after the target
  database commit is confirmed
- **THEN** the source database rows and preferences are intact and the command
  returns its retryable outcome; a rerun merges idempotently

#### Scenario: A running target keeps its own preferences

- **WHEN** the target profile has a running interactive instance
- **THEN** its preferences document is not written, the source entries are not
  removed, and the audit reports the leg as skipped with the reason

#### Scenario: Stale database rows are ignored once preferences own the state

- **WHEN** a profile's preferences have already imported the legacy sidebar
  rows
- **THEN** its `ui_state` sidebar rows are neither carried nor able to
  conflict with the move
