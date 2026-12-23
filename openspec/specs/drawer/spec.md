# drawer Specification

## Purpose

TBD - created by archiving change add-drawer-tool-registry. Update Purpose after archive.

## Requirements

### Requirement: The drawer hosts the effective tools registry

The bottom drawer SHALL host the built-in files occupant followed by each
eligible `[[tools]]` entry in config order. A tool is eligible only when it
has valid `drawer_scope = "worktree"` or `drawer_scope = "global"`; its
existing `name`, `command`, and `env` remain authoritative, and `drawer_cwd`
is optional. For worktree scope, a provided `drawer_cwd` SHALL be relative to
the worktree and SHALL not escape it; on Windows, rooted and drive-relative
paths are invalid. Tools without drawer metadata remain picker-only. Strict
config validation SHALL report malformed drawer metadata, while normal loading
SHALL omit only the invalid occupant and warn.

#### Scenario: A configured ATAC tool is listed

- **WHEN** `[[tools]] name = "atac"`, `command = "atac"`, and
  `drawer_scope = "worktree"` are configured
- **THEN** the drawer picker lists `tool:atac` after `files`

#### Scenario: A global tool is reachable from worktree chrome

- **WHEN** a tool has `drawer_scope = "global"` and the active scope is a
  worktree
- **THEN** cycle and picker include that tool and selection persists it under
  the fixed global state key

#### Scenario: Windows worktree drawer paths stay rooted in the worktree

- **WHEN** a worktree-scoped tool uses a rooted path such as `\escape` or a
  drive-relative path such as `C:escape` for `drawer_cwd`
- **THEN** strict validation reports the invalid path and normal loading omits
  that tool from the eligible drawer registry with a warning

#### Scenario: Global home-relative drawer paths stay under home

- **WHEN** a global-scoped tool sets `drawer_cwd` to `~//tools` or, on
  Windows, a mixed-separator spelling such as `~/\tools`
- **THEN** it resolves under the user's home directory, and a home-relative
  suffix carrying a root or drive prefix such as `~//D:/tools` is rejected

### Requirement: One visible occupant uses one runtime boundary

The drawer SHALL show one occupant at a time. `files-drawer`, `drawer-cycle`,
and `drawer-pick` SHALL share one runtime for selection, switching, pooling,
persistence, async results, process exit, and geometry. Switching SHALL stash
the outgoing pane under its worktree instance, lifecycle epoch, scope, and
occupant rather than creating a second lifecycle. A process exit SHALL remove
the pane and clear its matching state only while that same instance and epoch
still own the desired occupant.

#### Scenario: A visible drawer survives a worktree switch

- **WHEN** a drawer occupant is visible and the active worktree changes
- **THEN** the runtime stashes or restores the correct scoped pane, with an
  open destination worktree occupant taking precedence over a global one

#### Scenario: Prewarm does not create a second drawer lifecycle

- **WHEN** `[drawer].prewarm = true` and a configured occupant is selected
- **THEN** only the runtime's files-only prewarm path may request a files pane;
  no legacy drawer request or pool is used

#### Scenario: Failed files prewarm preserves the selected worktree occupant

- **WHEN** a files prewarm fails while a different worktree occupant is
  selected
- **THEN** the selected occupant remains selected in the worktree state slot

### Requirement: Scope and persistence are explicit

Worktree occupants SHALL use one pane and state slot per worktree. Global
occupants SHALL use one process-local local PTY and the fixed global state slot
across in-process worktree switches. Global panes SHALL not be daemon-owned or
restored after restart. Legacy `true` state SHALL decode as `files`, and
`false` SHALL decode as closed. New closes of a worktree slot, including the
close that removing its worktree performs, SHALL remove that slot's state file
rather than write `false`, so new closes leave only open slots on disk and
startup warm-up no longer accumulates one file per worktree ever closed.
Pre-existing `false` or empty state files SHALL remain readable as closed until
a cleanup removes them. Startup warm-up SHALL
skip any persisted state file larger than 4096 bytes instead of reading it
whole; this budget SHALL accommodate valid configured tool IDs with long names. Toggling a closed drawer
SHALL reopen the most recently closed occupant when it remains available under
the current drawer policy, falling back to another valid remembered occupant
or the built-in files occupant.

#### Scenario: Global pane follows an in-process worktree switch

- **WHEN** a global occupant is open and the user switches worktrees
- **THEN** the same local pane is reused, while a destination worktree
  occupant takes precedence when its state is open

#### Scenario: Legacy drawer state remains readable

- **WHEN** a persisted worktree drawer file contains `true`
- **THEN** the runtime treats it as the built-in `files` occupant

#### Scenario: Closed worktree slots leave no state file

- **WHEN** a worktree's drawer is closed, or the worktree is removed
- **THEN** its persisted state file is removed, and the next startup reads the
  slot as closed

#### Scenario: Toggle reopens a just-closed global occupant

- **WHEN** the user opens `files` in a worktree, selects a global occupant,
  and toggles the drawer closed and then open again
- **THEN** the global occupant reopens, not the older worktree choice

#### Scenario: Toggle remembers a worktree occupant restored by reconciliation

- **WHEN** a worktree's open `files` occupant is restored after a global
  occupant was selected and closed in another worktree, and the user toggles
  the restored drawer closed and open
- **THEN** `files` reopens for that worktree

#### Scenario: Removed remembered occupants fall back after config reload

- **WHEN** the most recently remembered global occupant is removed from the
  drawer policy and a valid worktree occupant remains remembered
- **THEN** toggling opens the valid worktree occupant

### Requirement: Occupants are contained and resolved off-loop

Every occupant SHALL use the existing drawer argv conversion, containment,
and local-spawn seams. Cold resolution, environment expansion, and PATH or
filesystem checks SHALL happen off the event loop through a channel and waker,
deduplicated by `(worktree-instance, lifecycle-epoch, occupant-id)` for
worktree occupants; stale results SHALL be dropped. Pending work and pooled
panes SHALL remain within their configured bounds across repeated switches.
A panic during cold resolution SHALL be reported as an error result so the
deduplication entry is always cleared.

#### Scenario: Rapid selection deduplicates a cold spawn

- **WHEN** the user selects the same cold occupant repeatedly before its
  result arrives
- **THEN** one `(scope-key, occupant-id)` request is in flight and stale
  results cannot open a different selection

#### Scenario: A result from a replaced worktree cannot mutate its replacement

- **WHEN** a drawer result was requested for a captured worktree registration
  and that checkout is replaced at the same path before the result is drained
- **THEN** the result is discarded unless its captured registration exactly
  matches the active worktree instance, and it cannot change the replacement's
  desired drawer state

### Requirement: Worktree launches require a captured Git registration

Registration or hydration SHALL capture the exact local Git worktree identity
off-loop and retain it with the worktree group, including repository authority
and instance generation. A worktree-scoped drawer request SHALL carry the
selected group's captured snapshot before resolving an occupant. The worker
SHALL recheck that snapshot without replacing it with a later lookup; an
unregistered, remote, or unverifiable group SHALL not launch.

Canonical aliases of one Git registration SHALL share its identity. If a Git
worktree is removed and recreated at the same path, the replacement SHALL have
a new instance generation and SHALL not satisfy a request carrying the old
snapshot.

#### Scenario: An unregistered path cannot launch a worktree drawer

- **WHEN** a worktree-scoped drawer request has no verified Git registration
- **THEN** resolution fails before starting the occupant

#### Scenario: Aliases share a registered identity

- **WHEN** a worktree is registered through a relative or symlink alias
- **THEN** the captured identity resolves to the same exact Git registration

#### Scenario: A replacement checkout cannot satisfy an older request

- **WHEN** a checkout is deleted and recreated at the same path after a drawer
  request captures its identity
- **THEN** the worker rejects the request because the instance generation changed

### Requirement: The drawer indicator is discoverable and removable

The `drawer` bars widget SHALL be present in the default `bottom_left` order,
use existing glyph/theme chokepoints, show closed/open occupant state and the
configured occupant count, and toggle the same files-drawer action when
clicked. Removing it from `[bars]` SHALL remove both its paint and hit target.

#### Scenario: The indicator reflects the active occupant

- **WHEN** the drawer is closed or a configured occupant is open
- **THEN** the widget shows the dim closed state or the accented occupant
  label and configured count, and clicking it invokes files-drawer

### Requirement: Clicking drawer content owns drawer focus

A click inside the visible drawer pane SHALL move keyboard focus to the Drawer
zone without changing the active tab's focused center pane. Clicks inside
center-tab panes SHALL continue to focus the Center zone and that pane.

#### Scenario: Click focuses the drawer

- **WHEN** the user clicks a pane in the bottom drawer
- **THEN** subsequent pane-directed keys go to the drawer while the center
  tab's focused pane remains unchanged

### Requirement: Forwarded pane mouse gestures retain their press target

A drag or release forwarded to a mouse-reporting pane SHALL stay with the pane
that received the press until the button is released, even when the pointer
crosses another pane or chrome.

#### Scenario: Drag crosses into another mouse-reporting pane

- **WHEN** the user presses in one mouse-reporting pane and drags over another
- **THEN** only the pane that received the press receives its drag and release
